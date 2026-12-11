//! Conservative cleanup of old temporary files and exact allowlisted cache roots.
//! Selections retain their root handle and file identity through preview and removal.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use crate::cache_catalog::{TargetFilter, TargetKind};

pub const MINIMUM_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_CANDIDATES: usize = 20_000;
const MAX_INSPECTED: usize = 100_000;
const MAX_ISSUES: usize = 100;
const MAX_TARGETS: usize = 512;
const MAX_DEPTH: usize = 32;
const MAX_QUEUED_DIRECTORIES: usize = 4096;

#[derive(Clone, Debug)]
pub struct CleanupTarget {
    pub name: String,
    pub path: PathBuf,
    pub kind: TargetKind,
    pub recursive: bool,
    pub default_selected: bool,
    pub discovery_limited: bool,
    root: Arc<Root>,
}

#[derive(Debug)]
struct Root {
    directory: File,
    #[cfg(target_os = "linux")]
    mount_id: u64,
    path: PathBuf,
    name: String,
    kind: TargetKind,
    filter: TargetFilter,
    recursive: bool,
    anchor: Option<Arc<Root>>,
    ancestors: Vec<DirectoryStamp>,
    #[cfg(windows)]
    owner_sid: Vec<u8>,
    #[cfg(windows)]
    allow_system_owner: bool,
}

#[derive(Clone, Debug)]
pub struct CleanupEntry {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: SystemTime,
    pub target_name: String,
    pub kind: TargetKind,
    root: Arc<Root>,
    name: OsString,
    identity: Identity,
    parents: Arc<Vec<DirectoryStamp>>,
}

impl CleanupEntry {
    pub(crate) fn source_path(&self) -> &Path {
        &self.root.path
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirectoryIdentity {
    device: u64,
    file: u64,
}

#[derive(Clone, Debug)]
struct DirectoryStamp {
    name: OsString,
    identity: DirectoryIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    device: u64,
    file: u64,
    bytes: u64,
    modified: SystemTime,
}

#[derive(Clone, Debug, Default)]
pub struct CleanupPreview {
    pub entries: Vec<CleanupEntry>,
    pub issues: Vec<String>,
    pub truncated: bool,
    pub cancelled: bool,
    /// Roots whose totals are partial because of a limit, error, or cancellation.
    pub incomplete_targets: Vec<PathBuf>,
}

#[derive(Debug, Default)]
pub struct CleanupReport {
    pub deleted_files: usize,
    /// Apparent bytes removed. Allocated space can differ for compressed files.
    pub freed_bytes: u64,
    pub skipped_files: usize,
    pub issues: Vec<String>,
    pub cancelled: bool,
    /// Cleanup stops when a changed file must be preserved in quarantine.
    pub retained_files: Vec<PathBuf>,
}

/// Uses platform locations rather than the process's TMP/TEMP environment.
pub fn discover_targets() -> Vec<CleanupTarget> {
    let mut targets: Vec<_> = platform::known_paths()
        .into_iter()
        .filter_map(|path| open_target(path).ok())
        .collect();
    let mut seen: HashSet<_> = targets.iter().map(|target| target.path.clone()).collect();
    let mut anchors = HashMap::new();
    let (mut specs, mut limited) = crate::cache_catalog::discover_cache_roots();
    specs.sort_by_key(|spec| usize::from(spec.kind == TargetKind::BrowserCache));
    for spec in specs {
        if targets.len() >= MAX_TARGETS {
            limited = true;
            break;
        }
        if seen.insert(spec.path.clone())
            && let Ok(target) = open_cache_target_with_anchors(spec, &mut anchors)
        {
            targets.push(target);
        }
    }
    if limited {
        for target in &mut targets {
            target.discovery_limited = true;
        }
    }
    targets
}

fn open_target(path: PathBuf) -> io::Result<CleanupTarget> {
    let path: PathBuf = path.components().collect();
    if !path.is_absolute() || path.parent().is_none() {
        return Err(io::Error::other("A filesystem root cannot be cleaned"));
    }
    let root = platform::open_root(path.clone())?;
    Ok(CleanupTarget {
        name: path.to_string_lossy().into_owned(),
        path,
        kind: TargetKind::Temporary,
        recursive: false,
        default_selected: true,
        discovery_limited: false,
        root: Arc::new(root),
    })
}

#[cfg(test)]
fn open_cache_target(spec: crate::cache_catalog::TargetSpec) -> io::Result<CleanupTarget> {
    open_cache_target_with_anchors(spec, &mut HashMap::new())
}

fn open_cache_target_with_anchors(
    spec: crate::cache_catalog::TargetSpec,
    anchors: &mut HashMap<PathBuf, Arc<Root>>,
) -> io::Result<CleanupTarget> {
    let path: PathBuf = spec.path.components().collect();
    let anchor_path: PathBuf = spec.anchor.components().collect();
    if !path.is_absolute()
        || !anchor_path.is_absolute()
        || anchor_path.parent().is_none()
        || spec.kind == TargetKind::Temporary
    {
        return Err(changed());
    }
    let relative = path.strip_prefix(&anchor_path).map_err(|_| changed())?;
    let names = direct_components(relative)?;
    if names.is_empty() || names.len() > MAX_DEPTH {
        return Err(changed());
    }
    let anchor = if let Some(anchor) = anchors.get(&anchor_path) {
        Arc::clone(anchor)
    } else {
        let anchor = Arc::new(platform::open_anchor(anchor_path.clone())?);
        anchors.insert(anchor_path, Arc::clone(&anchor));
        anchor
    };
    let mut view = clone_view(&anchor)?;
    let mut ancestors = Vec::new();
    for name in names {
        let directory = platform::open_child_directory(&view, &name)?;
        ancestors.push(DirectoryStamp {
            name: name.clone(),
            identity: platform::directory_identity(&directory)?,
        });
        view = child_view(&view, name, directory);
    }
    view.path = path.clone();
    view.name = spec.label.clone();
    view.kind = spec.kind;
    view.filter = spec.filter;
    view.recursive = spec.recursive;
    view.anchor = Some(anchor);
    view.ancestors = ancestors;
    // Discovery keeps identity handles without preventing another application
    // from renaming or removing its cache directories while Cleaner is idle.
    #[cfg(windows)]
    {
        view.directory = platform::observation_handle(&view)?;
    }
    Ok(CleanupTarget {
        name: spec.label,
        path,
        kind: spec.kind,
        recursive: spec.recursive,
        default_selected: spec.default_selected,
        discovery_limited: false,
        root: Arc::new(view),
    })
}

fn direct_components(path: &Path) -> io::Result<Vec<OsString>> {
    path.components()
        .map(|component| match component {
            std::path::Component::Normal(name) => Ok(name.to_os_string()),
            _ => Err(changed()),
        })
        .collect()
}

fn clone_view(root: &Root) -> io::Result<Root> {
    Ok(Root {
        directory: platform::protected_directory(root)?,
        #[cfg(target_os = "linux")]
        mount_id: root.mount_id,
        path: root.path.clone(),
        name: root.name.clone(),
        kind: root.kind,
        filter: root.filter,
        recursive: root.recursive,
        anchor: None,
        ancestors: Vec::new(),
        #[cfg(windows)]
        owner_sid: root.owner_sid.clone(),
        #[cfg(windows)]
        allow_system_owner: root.allow_system_owner,
    })
}

fn child_view(parent: &Root, name: OsString, directory: File) -> Root {
    Root {
        directory,
        #[cfg(target_os = "linux")]
        mount_id: parent.mount_id,
        path: parent.path.join(name),
        name: parent.name.clone(),
        kind: parent.kind,
        filter: parent.filter,
        recursive: parent.recursive,
        anchor: None,
        ancestors: Vec::new(),
        #[cfg(windows)]
        owner_sid: parent.owner_sid.clone(),
        #[cfg(windows)]
        allow_system_owner: false,
    }
}

fn open_view(root: &Root, parents: &[DirectoryStamp]) -> io::Result<Root> {
    platform::verify_root(root)?;
    if let Some(anchor) = &root.anchor {
        let verified = open_view(anchor, &root.ancestors)?;
        if platform::directory_identity(&verified.directory)?
            != platform::directory_identity(&root.directory)?
        {
            return Err(changed());
        }
    }
    let mut view = clone_view(root)?;
    for parent in parents {
        let directory = platform::open_child_directory(&view, &parent.name)?;
        if platform::directory_identity(&directory)? != parent.identity {
            return Err(changed());
        }
        view = child_view(&view, parent.name.clone(), directory);
    }
    Ok(view)
}

fn root_allows(root: &Root, name: &std::ffi::OsStr) -> bool {
    if name.to_string_lossy().starts_with(".spacewiz-clean-") {
        return false;
    }
    if root.kind == TargetKind::Temporary {
        allowed_name(name)
    } else {
        root.filter.allows(name)
    }
}

fn entry_path(entry: &CleanupEntry) -> PathBuf {
    let mut path = entry.root.path.clone();
    for parent in entry.parents.iter() {
        path.push(&parent.name);
    }
    path.push(&entry.name);
    path
}

/// Safe to run on a worker thread. Links, directories, hardlinks, zero-length
/// files and recent files are excluded. Temporary roots stay shallow and apply
/// a suffix allowlist. Cache roots use their catalog filter and recursion policy.
pub fn preview(targets: &[CleanupTarget], cancelled: &AtomicBool) -> CleanupPreview {
    preview_limited(targets, cancelled, MAX_INSPECTED)
}

#[derive(Default)]
struct DirectoryListing {
    names: Vec<ListedName>,
    inspected: usize,
    truncated: bool,
    error: Option<io::Error>,
}

struct ListedName {
    name: OsString,
    may_be_directory: bool,
}

fn preview_limited(
    targets: &[CleanupTarget],
    cancelled: &AtomicBool,
    inspection_limit: usize,
) -> CleanupPreview {
    let mut result = CleanupPreview::default();
    let mut inspected = 0;
    let mut completed = HashSet::new();
    'targets: for target in targets.iter().take(MAX_TARGETS) {
        if cancelled.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        let mut pending = VecDeque::from([Arc::new(Vec::new())]);
        let mut incomplete = false;
        while let Some(parents) = pending.pop_front() {
            if cancelled.load(Ordering::Relaxed) {
                result.cancelled = true;
                break 'targets;
            }
            let view = match open_view(&target.root, &parents) {
                Ok(view) => view,
                Err(error) => {
                    push_issue(&mut result.issues, &target.root.path, error);
                    incomplete = true;
                    continue;
                }
            };
            let remaining = inspection_limit - inspected;
            if remaining == 0 {
                result.truncated = true;
                break 'targets;
            }
            let listing = match platform::names(&view, cancelled, remaining) {
                Ok(names) => names,
                Err(error) => {
                    push_issue(&mut result.issues, &target.root.path, error);
                    incomplete = true;
                    continue;
                }
            };
            result.truncated |= listing.truncated;
            incomplete |= listing.truncated;
            if let Some(error) = listing.error {
                push_issue(&mut result.issues, &view.path, error);
                incomplete = true;
            }
            inspected += listing.inspected;
            for ListedName {
                name,
                may_be_directory,
            } in listing.names
            {
                if cancelled.load(Ordering::Relaxed) {
                    result.cancelled = true;
                    break;
                }
                if name.to_string_lossy().starts_with(".spacewiz-clean-") {
                    #[cfg(unix)]
                    if let Ok(Some(path)) = platform::interrupted_cleanup(&view, &name) {
                        push_issue(
                            &mut result.issues,
                            &path,
                            "Possible interrupted cleanup. Inspect this preserved item for recovery.",
                        );
                        incomplete = true;
                    }
                    continue;
                }
                if target.root.recursive && may_be_directory {
                    match platform::candidate_directory(&view, &name) {
                        Ok(Some(identity)) => {
                            if parents.len() >= MAX_DEPTH || pending.len() >= MAX_QUEUED_DIRECTORIES
                            {
                                result.truncated = true;
                                incomplete = true;
                            } else {
                                let mut child_parents = (*parents).clone();
                                child_parents.push(DirectoryStamp { name, identity });
                                pending.push_back(Arc::new(child_parents));
                            }
                            continue;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            push_issue(&mut result.issues, &view.path.join(&name), error);
                            incomplete = true;
                            continue;
                        }
                    }
                }
                if !root_allows(&target.root, &name) {
                    continue;
                }
                let identity = match platform::inspect(&view, &name, false) {
                    Ok(Some(identity)) if old_enough(identity.modified) && identity.bytes > 0 => {
                        identity
                    }
                    Ok(_) => continue,
                    Err(error) => {
                        push_issue(&mut result.issues, &view.path.join(&name), error);
                        incomplete = true;
                        continue;
                    }
                };
                if result.entries.len() == MAX_CANDIDATES {
                    result.truncated = true;
                    break 'targets;
                }
                result.entries.push(CleanupEntry {
                    path: view.path.join(&name),
                    bytes: identity.bytes,
                    modified: identity.modified,
                    target_name: target.name.clone(),
                    kind: target.kind,
                    root: Arc::clone(&target.root),
                    name,
                    identity,
                    parents: Arc::clone(&parents),
                });
            }
        }
        if !incomplete && !cancelled.load(Ordering::Relaxed) {
            completed.insert(target.root.path.clone());
        }
    }
    result.truncated |= targets.len() > MAX_TARGETS;
    result.cancelled |= cancelled.load(Ordering::Relaxed);
    result.incomplete_targets = targets
        .iter()
        .filter(|target| !completed.contains(&target.root.path))
        .map(|target| target.path.clone())
        .collect();
    result
        .entries
        .sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then(a.path.cmp(&b.path)));
    result
}

/// Permanently removes only the explicitly supplied preview entries after
/// checking ownership, age, links, type, identity, size, and modification time.
/// On Unix, each file is first moved into a private directory on the same
/// filesystem and checked again. A changed file is retained there and reported.
pub fn clean(selected: &[CleanupEntry], cancelled: &AtomicBool) -> CleanupReport {
    let mut report = CleanupReport::default();
    let mut seen = HashSet::new();
    for (index, entry) in selected.iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            report.cancelled = true;
            report.skipped_files += selected.len() - index;
            break;
        }
        let key = (
            entry.root.path.clone(),
            entry
                .parents
                .iter()
                .map(|parent| &parent.name)
                .collect::<PathBuf>(),
            entry.name.clone(),
        );
        if !seen.insert(key) {
            report.skipped_files += 1;
            continue;
        }
        let result = if root_allows(&entry.root, &entry.name) && old_enough(entry.identity.modified)
        {
            open_view(&entry.root, &entry.parents).and_then(|view| {
                let mut selected = entry.clone();
                selected.root = Arc::new(view);
                selected.parents = Arc::new(Vec::new());
                platform::remove(&selected, &mut report.retained_files)
            })
        } else {
            Err(io::Error::other("File is outside the cleanup policy"))
        };
        match result {
            Ok(()) => {
                report.deleted_files += 1;
                report.freed_bytes = report.freed_bytes.saturating_add(entry.identity.bytes);
            }
            Err(error) => {
                report.skipped_files += 1;
                push_issue(&mut report.issues, &entry_path(entry), error);
            }
        }
        if !report.retained_files.is_empty() {
            report.skipped_files += selected.len() - index - 1;
            break;
        }
    }
    report
}

fn allowed_name(name: &std::ffi::OsStr) -> bool {
    Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["tmp", "temp", "dmp"]
                .iter()
                .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        })
}

fn old_enough(modified: SystemTime) -> bool {
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age >= MINIMUM_AGE)
}

fn push_issue(issues: &mut Vec<String>, path: &Path, error: impl std::fmt::Display) {
    if issues.len() < MAX_ISSUES {
        issues.push(format!("{} — {error}", path.display()));
    }
}

fn changed() -> io::Error {
    io::Error::other("File changed, is in use, or no longer satisfies the cleanup policy")
}

#[cfg(test)]
pub(crate) fn fixture_target(path: PathBuf) -> CleanupTarget {
    #[cfg(windows)]
    platform::set_fixture_owner(&path).expect("Set fixture folder owner to current user");
    open_target(path).expect("Fixture root")
}

#[cfg(test)]
pub(crate) fn fixture_entry(path: PathBuf, bytes: u64) -> CleanupEntry {
    let target = fixture_target(path.parent().expect("Fixture parent").to_path_buf());
    #[cfg(windows)]
    if path.exists() {
        platform::set_fixture_owner(&path).expect("Set fixture file owner to current user");
    }
    let modified = SystemTime::now() - MINIMUM_AGE - Duration::from_secs(60);
    CleanupEntry {
        name: path.file_name().expect("Fixture filename").to_os_string(),
        path,
        bytes,
        modified,
        target_name: target.name.clone(),
        kind: target.kind,
        root: target.root,
        parents: Arc::new(Vec::new()),
        identity: Identity {
            device: u64::MAX,
            file: u64::MAX,
            bytes,
            modified,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, FileTimes};
    use std::sync::atomic::AtomicU64;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "spacewiz-cleaner-fixture-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            #[cfg(windows)]
            platform::set_fixture_owner(&path).expect("Set fixture folder owner to current user");
            Self(path)
        }

        fn file(&self, name: &str, bytes: usize) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, vec![1u8; bytes]).unwrap();
            #[cfg(windows)]
            platform::set_fixture_owner(&path).expect("Set fixture file owner to current user");
            path
        }

        fn old_file(&self, name: &str, bytes: usize) -> PathBuf {
            let path = self.file(name, bytes);
            let file = File::options().write(true).open(&path).unwrap();
            let modified = SystemTime::now() - MINIMUM_AGE - Duration::from_secs(3600);
            file.set_times(FileTimes::new().set_modified(modified))
                .unwrap();
            path
        }

        fn target(&self) -> CleanupTarget {
            open_target(self.0.clone()).unwrap()
        }

        fn directory(&self, relative: &str) -> PathBuf {
            let mut path = self.0.clone();
            for name in Path::new(relative).components() {
                path.push(name);
                fs::create_dir_all(&path).unwrap();
                #[cfg(windows)]
                platform::set_fixture_owner(&path).unwrap();
            }
            path
        }

        fn cache_target(
            &self,
            relative: &str,
            recursive: bool,
            filter: TargetFilter,
        ) -> CleanupTarget {
            open_cache_target(crate::cache_catalog::TargetSpec {
                label: "Fixture cache".into(),
                path: self.0.join(relative),
                anchor: self.0.clone(),
                kind: TargetKind::AppCache,
                recursive,
                default_selected: false,
                filter,
            })
            .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn preview_policy_and_explicit_selection() {
        let fixture = Fixture::new();
        let selected = fixture.old_file("selected.tmp", 19);
        let retained = fixture.old_file("retained.TEMP", 11);
        fixture.old_file("document.txt", 31);
        fixture.file("recent.tmp", 7);
        fs::create_dir(fixture.0.join("directory.tmp")).unwrap();
        #[cfg(windows)]
        platform::set_fixture_owner(&fixture.0.join("directory.tmp")).unwrap();
        fixture.old_file("zero.tmp", 0);
        let target = fixture.target();
        let cancelled = AtomicBool::new(false);
        let preview = preview(&[target], &cancelled);
        assert_eq!(preview.entries.len(), 2, "{:?}", preview.issues);
        assert_eq!(preview.entries[0].path, selected);
        let report = clean(&preview.entries[..1], &cancelled);
        assert_eq!(
            (
                report.deleted_files,
                report.freed_bytes,
                report.skipped_files
            ),
            (1, 19, 0),
            "{:?}",
            report.issues
        );
        assert!(!selected.exists());
        assert!(retained.exists());
        assert!(fixture.0.join("document.txt").exists());
        assert!(fixture.0.join("recent.tmp").exists());
    }

    #[test]
    fn modified_file_is_retained_and_public_path_is_ignored() {
        let fixture = Fixture::new();
        let changed_path = fixture.old_file("changed.tmp", 7);
        let original = fixture.old_file("original.tmp", 11);
        let target = fixture.target();
        let cancelled = AtomicBool::new(false);
        let mut preview = preview(&[target], &cancelled);
        fs::write(&changed_path, [1; 3]).unwrap();
        for entry in &mut preview.entries {
            entry.path = fixture.0.join("public-data-is-untrusted");
            entry.bytes = u64::MAX;
        }
        let report = clean(&preview.entries, &cancelled);
        assert_eq!(
            (
                report.deleted_files,
                report.freed_bytes,
                report.skipped_files
            ),
            (1, 11, 1)
        );
        assert!(changed_path.exists());
        assert!(!original.exists());
    }

    #[test]
    fn hardlinks_and_cancelled_requests_are_retained() {
        let fixture = Fixture::new();
        let linked = fixture.old_file("linked.tmp", 7);
        fs::hard_link(&linked, fixture.0.join("alias.tmp")).unwrap();
        let ordinary = fixture.old_file("ordinary.tmp", 11);
        let target = fixture.target();
        let cancelled = AtomicBool::new(false);
        let preview = preview(&[target], &cancelled);
        assert_eq!(preview.entries.len(), 1);
        cancelled.store(true, Ordering::Relaxed);
        let report = clean(&preview.entries, &cancelled);
        assert!(report.cancelled);
        assert_eq!((report.deleted_files, report.skipped_files), (0, 1));
        assert!(linked.exists());
        assert!(ordinary.exists());
    }

    #[test]
    fn filesystem_roots_are_refused() {
        #[cfg(windows)]
        let root = PathBuf::from("C:\\");
        #[cfg(unix)]
        let root = PathBuf::from("/");
        assert!(open_target(root).is_err());
        assert!(open_target(PathBuf::from("relative")).is_err());
    }

    #[test]
    fn nested_caches_are_opt_in_and_temporary_roots_stay_shallow() {
        let fixture = Fixture::new();
        fixture.directory("cache/nested");
        let nested = fixture.old_file("cache/nested/old-cache.bin", 19);
        let direct = fixture.old_file("cache/direct.bin", 11);
        let document = fixture.old_file("document.txt", 31);
        fixture.file("cache/nested/recent.bin", 7);
        let cancelled = AtomicBool::new(false);
        let temporary = preview(&[fixture.target()], &cancelled);
        assert!(temporary.entries.is_empty());
        let target = fixture.cache_target("cache", true, TargetFilter::All);
        assert!(!target.default_selected);
        let cache = preview(&[target], &cancelled);
        assert_eq!(cache.entries.len(), 2, "{:?}", cache.issues);
        assert!(cache.incomplete_targets.is_empty());
        let report = clean(&cache.entries, &cancelled);
        assert_eq!(
            (report.deleted_files, report.freed_bytes),
            (2, 30),
            "{:?}",
            report.issues
        );
        assert!(!nested.exists());
        assert!(!direct.exists());
        assert!(document.exists());
        assert!(fixture.0.join("cache/nested").is_dir());
        assert!(fixture.0.join("cache/nested/recent.bin").exists());
    }

    #[test]
    fn changed_nested_parent_invalidates_selection() {
        let fixture = Fixture::new();
        fixture.directory("cache/nested");
        fixture.old_file("cache/nested/selected.bin", 19);
        let target = fixture.cache_target("cache", true, TargetFilter::All);
        let cancelled = AtomicBool::new(false);
        let cache = preview(&[target], &cancelled);
        fs::rename(
            fixture.0.join("cache/nested"),
            fixture.0.join("cache/original"),
        )
        .unwrap();
        fixture.directory("cache/nested");
        let replacement = fixture.old_file("cache/nested/selected.bin", 19);
        let report = clean(&cache.entries, &cancelled);
        assert_eq!((report.deleted_files, report.skipped_files), (0, 1));
        assert!(replacement.exists());
        assert!(fixture.0.join("cache/original/selected.bin").exists());
    }

    #[test]
    fn exact_filename_filter_preserves_other_files_in_mixed_directory() {
        let fixture = Fixture::new();
        fixture.directory("mixed");
        let allowed = fixture.old_file("mixed/cache.db", 7);
        let user_data = fixture.old_file("mixed/documents.db", 31);
        let filter = TargetFilter::FileName(|name| name == "cache.db");
        let target = fixture.cache_target("mixed", false, filter);
        let cancelled = AtomicBool::new(false);
        let cache = preview(&[target], &cancelled);
        assert_eq!(cache.entries.len(), 1);
        let report = clean(&cache.entries, &cancelled);
        assert_eq!(report.deleted_files, 1);
        assert!(!allowed.exists());
        assert!(user_data.exists());
    }

    #[test]
    fn global_inspection_limit_marks_current_and_remaining_sources_partial() {
        let fixture = Fixture::new();
        fixture.directory("first");
        fixture.directory("second");
        for folder in ["first", "second"] {
            fixture.old_file(&format!("{folder}/a.bin"), 7);
            fixture.old_file(&format!("{folder}/b.bin"), 11);
        }
        let targets = vec![
            fixture.cache_target("first", true, TargetFilter::All),
            fixture.cache_target("second", true, TargetFilter::All),
        ];
        let cache = preview_limited(&targets, &AtomicBool::new(false), 3);
        assert!(cache.truncated);
        assert_eq!(cache.entries.len(), 3);
        assert_eq!(cache.incomplete_targets, vec![fixture.0.join("second")]);
    }

    #[test]
    fn fresh_and_empty_files_consume_the_limit_and_exact_completion_is_reported() {
        let fixture = Fixture::new();
        fixture.file("fresh.tmp", 12);
        fixture.old_file("empty.tmp", 0);
        fixture.old_file("eligible.tmp", 14);
        let targets = [fixture.target()];
        let stop = AtomicBool::new(false);
        let partial = preview_limited(&targets, &stop, 2);
        assert!(partial.truncated);
        assert_eq!(partial.incomplete_targets, std::slice::from_ref(&fixture.0));
        let complete = preview_limited(&targets, &stop, 3);
        assert!(!complete.truncated);
        assert!(complete.incomplete_targets.is_empty());
        assert_eq!(complete.entries.len(), 1);
        assert_eq!(complete.entries[0].name, "eligible.tmp");
        #[cfg(windows)]
        {
            let listing = platform::names(&targets[0].root, &stop, 3).unwrap();
            assert_eq!(listing.inspected, 3);
            assert_eq!(listing.names.len(), 1);
            assert_eq!(listing.names[0].name, "eligible.tmp");
            assert!(!listing.names[0].may_be_directory);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn same_device_entries_on_a_different_mount_are_excluded() {
        let fixture = Fixture::new();
        fixture.directory("cache");
        fixture.old_file("file.tmp", 12);
        let target = fixture.target();
        let mut view = clone_view(&target.root).unwrap();
        // Model the gate for a bind mount without requiring a mount namespace
        // in CI. The handles identify ordinary entries on the same st_dev.
        view.mount_id ^= 1;
        assert!(platform::open_child_directory(&view, "cache".as_ref()).is_err());
        assert_eq!(
            platform::inspect(&view, "file.tmp".as_ref(), false).unwrap(),
            None
        );
        assert!(platform::verify_root(&view).is_err());
        assert!(fixture.0.join("file.tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn newly_shared_root_invalidates_a_preview() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        let path = fixture.old_file("still-here.tmp", 12);
        let flag = AtomicBool::new(false);
        let preview = preview(&[fixture.target()], &flag);
        assert_eq!(preview.entries.len(), 1);
        fs::set_permissions(&fixture.0, fs::Permissions::from_mode(0o777)).unwrap();
        let report = clean(&preview.entries, &flag);
        assert_eq!((report.deleted_files, report.skipped_files), (0, 1));
        assert!(path.exists());
    }

    #[test]
    fn deep_cache_traversal_is_bounded() {
        let fixture = Fixture::new();
        let relative = format!("cache/{}", vec!["d"; MAX_DEPTH + 1].join("/"));
        fixture.directory(&relative);
        fixture.old_file(&format!("{relative}/preserved.bin"), 7);
        let target = fixture.cache_target("cache", true, TargetFilter::All);
        let cache = preview(&[target], &AtomicBool::new(false));
        assert!(cache.truncated);
        assert!(cache.entries.is_empty());
        assert_eq!(cache.incomplete_targets, vec![fixture.0.join("cache")]);
    }

    fn directory_link(path: &Path, destination: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(destination, path).unwrap();
        #[cfg(windows)]
        {
            let result = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(path.components().collect::<PathBuf>())
                .arg(destination.components().collect::<PathBuf>())
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
    }

    #[test]
    fn redirected_catalog_ancestor_is_refused() {
        let fixture = Fixture::new();
        fixture.directory("actual/Cache");
        let preserved = fixture.old_file("actual/Cache/preserved.bin", 19);
        directory_link(&fixture.0.join("redirect"), &fixture.0.join("actual"));
        let result = open_cache_target(crate::cache_catalog::TargetSpec {
            label: "Redirected cache".into(),
            path: fixture.0.join("redirect/Cache"),
            anchor: fixture.0.clone(),
            kind: TargetKind::AppCache,
            recursive: true,
            default_selected: false,
            filter: TargetFilter::All,
        });
        assert!(result.is_err());
        assert!(preserved.exists());
    }

    #[test]
    fn redirected_nested_parent_is_refused_even_when_pointing_to_same_file() {
        let fixture = Fixture::new();
        fixture.directory("cache/nested");
        fixture.old_file("cache/nested/selected.bin", 19);
        let target = fixture.cache_target("cache", true, TargetFilter::All);
        let cancelled = AtomicBool::new(false);
        let cache = preview(&[target], &cancelled);
        fs::rename(
            fixture.0.join("cache/nested"),
            fixture.0.join("cache/original"),
        )
        .unwrap();
        directory_link(
            &fixture.0.join("cache/nested"),
            &fixture.0.join("cache/original"),
        );
        let report = clean(&cache.entries, &cancelled);
        assert_eq!((report.deleted_files, report.skipped_files), (0, 1));
        assert!(fixture.0.join("cache/original/selected.bin").exists());
    }

    #[test]
    fn recovery_directories_and_hardlinks_are_excluded_from_cache_preview() {
        let fixture = Fixture::new();
        fixture.directory("cache/.spacewiz-clean-retained");
        let recovery = fixture.old_file("cache/.spacewiz-clean-retained/preserved.bin", 19);
        let linked = fixture.old_file("cache/linked.bin", 11);
        fs::hard_link(&linked, fixture.0.join("cache/alias.bin")).unwrap();
        let target = fixture.cache_target("cache", true, TargetFilter::All);
        let cache = preview(&[target], &AtomicBool::new(false));
        assert!(cache.entries.is_empty());
        assert!(recovery.exists());
        assert!(linked.exists());
    }

    #[cfg(unix)]
    #[test]
    fn preview_reports_preserved_items_from_interrupted_cleanups() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        let directory = fixture.directory(".spacewiz-clean-42-17");
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let preserved = fixture.old_file(".spacewiz-clean-42-17/selected", 12);
        fixture.directory(".spacewiz-clean-unrelated");
        fixture.old_file(".spacewiz-clean-unrelated/selected", 10);
        let preview = preview(&[fixture.target()], &AtomicBool::new(false));
        assert!(preview.entries.is_empty());
        assert_eq!(preview.incomplete_targets, std::slice::from_ref(&fixture.0));
        assert_eq!(preview.issues.len(), 1);
        assert!(preview.issues[0].contains(&*preserved.to_string_lossy()));
        assert!(preserved.exists());
    }

    #[test]
    fn cancelled_cache_preview_marks_sources_partial() {
        let fixture = Fixture::new();
        fixture.directory("cache");
        fixture.old_file("cache/selected.bin", 19);
        let target = fixture.cache_target("cache", true, TargetFilter::All);
        let cache = preview(&[target], &AtomicBool::new(true));
        assert!(cache.cancelled);
        assert!(cache.entries.is_empty());
        assert_eq!(cache.incomplete_targets, vec![fixture.0.join("cache")]);
    }

    #[cfg(unix)]
    #[test]
    fn redirected_catalog_ancestor_invalidates_existing_preview_and_refresh() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        fixture.directory("application/Cache");
        fixture.old_file("application/Cache/selected.bin", 19);
        let target = fixture.cache_target("application/Cache", true, TargetFilter::All);
        let cancelled = AtomicBool::new(false);
        let cache = preview(std::slice::from_ref(&target), &cancelled);
        fs::rename(fixture.0.join("application"), fixture.0.join("original")).unwrap();
        symlink(fixture.0.join("original"), fixture.0.join("application")).unwrap();
        let refreshed = preview(&[target], &cancelled);
        assert!(refreshed.entries.is_empty());
        assert_eq!(
            refreshed.incomplete_targets,
            vec![fixture.0.join("application/Cache")]
        );
        let report = clean(&cache.entries, &cancelled);
        assert_eq!((report.deleted_files, report.skipped_files), (0, 1));
        assert!(fixture.0.join("original/Cache/selected.bin").exists());
    }

    #[cfg(unix)]
    #[test]
    fn redirected_cache_root_invalidates_discovered_target() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        fixture.directory("cache");
        fixture.old_file("cache/selected.bin", 19);
        let target = fixture.cache_target("cache", true, TargetFilter::All);
        fs::rename(fixture.0.join("cache"), fixture.0.join("original")).unwrap();
        symlink(fixture.0.join("original"), fixture.0.join("cache")).unwrap();
        let cache = preview(&[target], &AtomicBool::new(false));
        assert!(cache.entries.is_empty());
        assert_eq!(cache.incomplete_targets, vec![fixture.0.join("cache")]);
        assert!(fixture.0.join("original/selected.bin").exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_roots_and_replaced_candidates_are_refused() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let outside = Fixture::new();
        let victim = outside.old_file("victim.tmp", 31);
        let original = fixture.old_file("selected.tmp", 7);
        let target = fixture.target();
        let cancelled = AtomicBool::new(false);
        let preview = preview(&[target], &cancelled);
        fs::remove_file(&original).unwrap();
        symlink(&victim, &original).unwrap();
        let report = clean(&preview.entries, &cancelled);
        assert_eq!((report.deleted_files, report.skipped_files), (0, 1));
        assert!(victim.exists());
        symlink(&outside.0, fixture.0.join("redirect")).unwrap();
        assert!(open_target(fixture.0.join("redirect")).is_err());
        assert!(open_target(fixture.0.join("redirect/.")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn replaced_root_path_aborts_cleanup() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let outside = Fixture::new();
        let original = fixture.old_file("selected.tmp", 7);
        let victim = outside.old_file("selected.tmp", 31);
        let target = fixture.target();
        let cancelled = AtomicBool::new(false);
        let preview = preview(&[target], &cancelled);
        let moved = fixture.0.with_extension("moved");
        fs::rename(&fixture.0, &moved).unwrap();
        symlink(&outside.0, &fixture.0).unwrap();
        let report = clean(&preview.entries, &cancelled);
        assert_eq!((report.deleted_files, report.skipped_files), (0, 1));
        assert!(victim.exists());
        assert!(moved.join(original.file_name().unwrap()).exists());
        fs::remove_file(&fixture.0).unwrap();
        fs::rename(moved, &fixture.0).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn file_with_an_active_writer_is_retained() {
        let fixture = Fixture::new();
        let path = fixture.old_file("in-use.tmp", 7);
        let target = fixture.target();
        let cancelled = AtomicBool::new(false);
        let preview = preview(&[target], &cancelled);
        let writer = File::options().write(true).open(&path).unwrap();
        let report = clean(&preview.entries, &cancelled);
        assert_eq!((report.deleted_files, report.skipped_files), (0, 1));
        assert!(path.exists());
        drop(writer);
    }

    #[cfg(windows)]
    #[test]
    fn system_owner_exception_is_limited_to_trusted_cache_anchors() {
        use windows_sys::Win32::Security::{
            CreateWellKnownSid, SECURITY_MAX_SID_SIZE, WinLocalSystemSid,
        };

        let mut system_sid = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut length = system_sid.len() as u32;
        assert_ne!(
            unsafe {
                CreateWellKnownSid(
                    WinLocalSystemSid,
                    std::ptr::null_mut(),
                    system_sid.as_mut_ptr().cast(),
                    &mut length,
                )
            },
            0
        );
        system_sid.truncate(length as usize);
        assert_eq!(system_sid, platform::LOCAL_SYSTEM_SID);
        let distinct_user = &[1, 1, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0];
        assert!(platform::owner_sid_allowed(
            &system_sid,
            distinct_user,
            true
        ));
        assert!(!platform::owner_sid_allowed(
            &system_sid,
            distinct_user,
            false
        ));
        assert!(platform::owner_sid_allowed(
            distinct_user,
            distinct_user,
            false
        ));
        let another_user = &[1, 1, 0, 0, 0, 0, 0, 5, 22, 0, 0, 0];
        assert!(!platform::owner_sid_allowed(
            another_user,
            distinct_user,
            true
        ));

        let fixture = Fixture::new();
        fixture.directory("cache");
        let anchor = platform::open_anchor(fixture.0.clone()).unwrap();
        assert!(anchor.allow_system_owner);
        platform::verify_root(&anchor).unwrap();
        let cloned = clone_view(&anchor).unwrap();
        platform::verify_root(&cloned).unwrap();
        let directory =
            platform::open_child_directory(&anchor, std::ffi::OsStr::new("cache")).unwrap();
        let child = child_view(&anchor, OsString::from("cache"), directory);
        assert!(!child.allow_system_owner);
        platform::verify_root(&child).unwrap();
        assert!(
            !platform::open_root(fixture.0.clone())
                .unwrap()
                .allow_system_owner
        );
    }

    #[cfg(windows)]
    #[test]
    fn idle_cache_observation_allows_rename_and_refuses_stale_preview() {
        let fixture = Fixture::new();
        fixture.directory("cache/nested");
        fixture.old_file("cache/nested/selected.bin", 19);
        let target = fixture.cache_target("cache", true, TargetFilter::All);
        let cancelled = AtomicBool::new(false);
        let cache = preview(std::slice::from_ref(&target), &cancelled);
        assert_eq!(cache.entries.len(), 1);
        let original = fixture.0.join("original");
        fs::rename(fixture.0.join("cache"), &original).unwrap();
        fixture.directory("cache/nested");
        let replacement = fixture.old_file("cache/nested/selected.bin", 19);
        let report = clean(&cache.entries, &cancelled);
        assert_eq!((report.deleted_files, report.skipped_files), (0, 1));
        assert!(original.join("nested/selected.bin").exists());
        assert!(replacement.exists());
        let refreshed = preview(&[target], &cancelled);
        assert!(refreshed.entries.is_empty());
        assert_eq!(refreshed.incomplete_targets, vec![fixture.0.join("cache")]);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_is_excluded_before_opening() {
        use std::os::unix::ffi::OsStrExt;
        let fixture = Fixture::new();
        let path =
            std::ffi::CString::new(fixture.0.join("pipe.tmp").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let result = preview(&[fixture.target()], &AtomicBool::new(false));
        assert!(result.entries.is_empty());
        assert!(result.issues.is_empty());
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        GetLengthSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::*;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath};

    pub fn known_paths() -> Vec<PathBuf> {
        let mut path = null_mut();
        // The shell allocates the result with CoTaskMemAlloc.
        let status =
            unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, null_mut(), &mut path) };
        if status < 0 || path.is_null() {
            return Vec::new();
        }
        let mut length = 0;
        unsafe {
            while *path.add(length) != 0 {
                length += 1;
            }
        }
        let result = PathBuf::from(OsString::from_wide(unsafe {
            std::slice::from_raw_parts(path, length)
        }))
        .join("Temp");
        unsafe { CoTaskMemFree(path.cast()) };
        vec![result]
    }

    fn handle(file: &File) -> HANDLE {
        file.as_raw_handle().cast()
    }

    pub fn open_root(path: PathBuf) -> io::Result<Root> {
        open_root_with_owner_policy(path, false)
    }

    pub fn open_anchor(path: PathBuf) -> io::Result<Root> {
        open_root_with_owner_policy(path, true)
    }

    fn open_root_with_owner_policy(path: PathBuf, allow_system_owner: bool) -> io::Result<Root> {
        let directory = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        let information = information(&directory)?;
        if information.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
            || information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(io::Error::other(
                "Temporary folder must be a regular directory",
            ));
        }
        let owner_sid = current_sid()?;
        if !has_allowed_owner(&directory, &owner_sid, allow_system_owner)? {
            return Err(io::Error::other(
                "Temporary folder belongs to a different user",
            ));
        }
        Ok(Root {
            directory,
            name: path.to_string_lossy().into_owned(),
            path,
            owner_sid,
            allow_system_owner,
            kind: TargetKind::Temporary,
            filter: TargetFilter::All,
            recursive: false,
            anchor: None,
            ancestors: Vec::new(),
        })
    }

    pub fn directory_identity(directory: &File) -> io::Result<DirectoryIdentity> {
        let info = information(directory)?;
        Ok(DirectoryIdentity {
            device: info.dwVolumeSerialNumber as u64,
            file: ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        })
    }

    pub fn verify_root(root: &Root) -> io::Result<()> {
        observation_handle(root).map(|_| ())
    }

    pub fn observation_handle(root: &Root) -> io::Result<File> {
        checked_directory(root, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
    }

    pub fn protected_directory(root: &Root) -> io::Result<File> {
        checked_directory(root, FILE_SHARE_READ | FILE_SHARE_WRITE)
    }

    fn checked_directory(root: &Root, sharing: u32) -> io::Result<File> {
        let current = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | READ_CONTROL)
            .share_mode(sharing)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&root.path)?;
        let info = information(&current)?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
            || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || directory_identity(&current)? != directory_identity(&root.directory)?
            || !has_allowed_owner(&current, &root.owner_sid, root.allow_system_owner)?
        {
            return Err(changed());
        }
        Ok(current)
    }

    pub fn open_child_directory(root: &Root, name: &std::ffi::OsStr) -> io::Result<File> {
        let root_path = final_path(&root.directory)?;
        let directory = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(root_path.join(name))?;
        let info = information(&directory)?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
            || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || !owned_by(&directory, &root.owner_sid)?
            || final_path(&directory)?.parent() != Some(final_path(&root.directory)?.as_path())
            || directory_identity(&directory)?.device != directory_identity(&root.directory)?.device
        {
            return Err(changed());
        }
        Ok(directory)
    }

    pub fn candidate_directory(
        root: &Root,
        name: &std::ffi::OsStr,
    ) -> io::Result<Option<DirectoryIdentity>> {
        use std::os::windows::fs::MetadataExt;
        let metadata = fs::symlink_metadata(final_path(&root.directory)?.join(name))?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(None);
        }
        Ok(Some(directory_identity(&open_child_directory(
            root, name,
        )?)?))
    }

    pub fn names(
        root: &Root,
        cancelled: &AtomicBool,
        limit: usize,
    ) -> io::Result<DirectoryListing> {
        // Resolve the held directory rather than the original potentially renamed
        // path. Candidate handles are checked against this same directory.
        let mut listing = DirectoryListing::default();
        for entry in fs::read_dir(final_path(&root.directory)?)? {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            if listing.inspected == limit {
                listing.truncated = true;
                break;
            }
            listing.inspected += 1;
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    listing.error = Some(error);
                    break;
                }
            };
            // Windows supplies metadata with directory enumeration. This only
            // rejects ineligible files; every admitted file is opened and
            // verified against the held directory before it enters the preview.
            let metadata = entry.metadata();
            if metadata.as_ref().is_ok_and(|metadata| {
                metadata.is_file()
                    && (metadata.len() == 0
                        || metadata.modified().is_ok_and(|time| !old_enough(time)))
            }) {
                continue;
            }
            listing.names.push(ListedName {
                name: entry.file_name(),
                may_be_directory: metadata.map_or(true, |metadata| metadata.is_dir()),
            });
        }
        Ok(listing)
    }

    fn open_candidate(root: &Root, name: &std::ffi::OsStr, deleting: bool) -> io::Result<File> {
        let root_path = final_path(&root.directory)?;
        let access = FILE_READ_ATTRIBUTES | READ_CONTROL | if deleting { DELETE } else { 0 };
        let sharing = if deleting {
            FILE_SHARE_READ
        } else {
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
        };
        let file = OpenOptions::new()
            .access_mode(access)
            .share_mode(sharing)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(root_path.join(name))?;
        if final_path(&file)?.parent() != Some(final_path(&root.directory)?.as_path()) {
            return Err(changed());
        }
        Ok(file)
    }

    fn identity(root: &Root, file: &File) -> io::Result<Option<Identity>> {
        let information = information(file)?;
        if information.dwFileAttributes
            & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_READONLY)
            != 0
            || information.nNumberOfLinks != 1
            || !owned_by(file, &root.owner_sid)?
        {
            return Ok(None);
        }
        Ok(Some(Identity {
            device: information.dwVolumeSerialNumber as u64,
            file: ((information.nFileIndexHigh as u64) << 32) | information.nFileIndexLow as u64,
            bytes: ((information.nFileSizeHigh as u64) << 32) | information.nFileSizeLow as u64,
            modified: file.metadata()?.modified()?,
        }))
    }

    pub fn inspect(
        root: &Root,
        name: &std::ffi::OsStr,
        deleting: bool,
    ) -> io::Result<Option<Identity>> {
        identity(root, &open_candidate(root, name, deleting)?)
    }

    pub fn remove(entry: &CleanupEntry, _: &mut Vec<PathBuf>) -> io::Result<()> {
        // Omitting FILE_SHARE_DELETE pins this file's name while its handle is
        // checked and marked for deletion. Existing incompatible opens cause a skip.
        let file = open_candidate(&entry.root, &entry.name, true)?;
        if identity(&entry.root, &file)? != Some(entry.identity) {
            return Err(changed());
        }
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        let success = unsafe {
            SetFileInformationByHandle(
                handle(&file),
                FileDispositionInfo,
                (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if success == 0 {
            return Err(io::Error::last_os_error());
        }
        drop(file);
        Ok(())
    }

    fn information(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        let mut information = unsafe { zeroed() };
        if unsafe { GetFileInformationByHandle(handle(file), &mut information) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(information)
    }

    fn final_path(file: &File) -> io::Result<PathBuf> {
        let length =
            unsafe { GetFinalPathNameByHandleW(handle(file), null_mut(), 0, FILE_NAME_NORMALIZED) };
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0u16; length as usize + 1];
        let written = unsafe {
            GetFinalPathNameByHandleW(
                handle(file),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                FILE_NAME_NORMALIZED,
            )
        };
        if written == 0 || written as usize >= buffer.len() {
            return Err(io::Error::last_os_error());
        }
        Ok(PathBuf::from(OsString::from_wide(
            &buffer[..written as usize],
        )))
    }

    fn current_sid() -> io::Result<Vec<u8>> {
        let mut token = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(token.cast()) };
        let mut length = 0;
        unsafe {
            GetTokenInformation(
                token.as_raw_handle().cast(),
                TokenUser,
                null_mut(),
                0,
                &mut length,
            )
        };
        let mut storage = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle().cast(),
                TokenUser,
                storage.as_mut_ptr().cast(),
                length,
                &mut length,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
        let length = unsafe { GetLengthSid(user.User.Sid) };
        Ok(
            unsafe { std::slice::from_raw_parts(user.User.Sid.cast::<u8>(), length as usize) }
                .to_vec(),
        )
    }

    /// Elevated Windows runners can assign new objects to the Administrators
    /// group. Fixture ownership must match the production per-user policy.
    #[cfg(test)]
    pub fn set_fixture_owner(path: &Path) -> io::Result<()> {
        use windows_sys::Win32::Security::Authorization::SetSecurityInfo;

        let file = OpenOptions::new()
            .access_mode(WRITE_OWNER | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let mut owner = current_sid()?;
        let status = unsafe {
            SetSecurityInfo(
                handle(&file),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                owner.as_mut_ptr().cast(),
                null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    }

    fn owned_by(file: &File, expected: &[u8]) -> io::Result<bool> {
        has_allowed_owner(file, expected, false)
    }

    // The binary SID for S-1-5-18 (LocalSystem). This exception is used only
    // while pinning and revalidating a catalog's trusted anchor directory.
    pub(super) const LOCAL_SYSTEM_SID: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];

    pub(super) fn owner_sid_allowed(
        owner: &[u8],
        expected: &[u8],
        allow_system_owner: bool,
    ) -> bool {
        owner == expected || (allow_system_owner && owner == LOCAL_SYSTEM_SID)
    }

    fn has_allowed_owner(
        file: &File,
        expected: &[u8],
        allow_system_owner: bool,
    ) -> io::Result<bool> {
        let mut owner = null_mut();
        let mut descriptor = null_mut();
        let status = unsafe {
            GetSecurityInfo(
                handle(file),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let matches = if owner.is_null() {
            false
        } else {
            let length = unsafe { GetLengthSid(owner) } as usize;
            let owner = unsafe { std::slice::from_raw_parts(owner.cast::<u8>(), length) };
            owner_sid_allowed(owner, expected, allow_system_owner)
        };
        unsafe { LocalFree(descriptor) };
        Ok(matches)
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::fs::OpenOptions;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::sync::atomic::AtomicU64;

    pub fn known_paths() -> Vec<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            let length =
                unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, std::ptr::null_mut(), 0) };
            let mut paths = vec![PathBuf::from("/private/tmp")];
            if length > 1 {
                let mut buffer = vec![0u8; length];
                let written = unsafe {
                    libc::confstr(
                        libc::_CS_DARWIN_USER_TEMP_DIR,
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                    )
                };
                if written == length {
                    buffer.pop();
                    paths.insert(0, PathBuf::from(OsString::from_vec(buffer)));
                }
            }
            paths
        }
        #[cfg(not(target_os = "macos"))]
        {
            vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")]
        }
    }

    fn open_directory(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
    }

    fn shared_without_sticky(metadata: &std::fs::Metadata) -> bool {
        metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0
    }

    #[cfg(target_os = "linux")]
    fn mount_id(file: &File) -> io::Result<u64> {
        // A bind mount shares the underlying device and inode. Ask for the
        // mount of the actual open file, which remains pinned for this check.
        let mut status: libc::statx = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::statx(
                file.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH,
                libc::STATX_MNT_ID,
                &mut status,
            )
        } == 0
            && status.stx_mask & libc::STATX_MNT_ID != 0
        {
            return Ok(status.stx_mnt_id);
        }
        // Kernels predating STATX_MNT_ID expose the same ID through fdinfo.
        std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?
            .lines()
            .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
            .ok_or_else(|| io::Error::other("Could not verify the cleanup mount"))
    }

    pub fn open_root(path: PathBuf) -> io::Result<Root> {
        let directory = open_directory(&path)?;
        let metadata = directory.metadata()?;
        let current_user = unsafe { libc::geteuid() };
        if !metadata.is_dir()
            || (metadata.uid() != current_user && metadata.uid() != 0)
            || shared_without_sticky(&metadata)
        {
            return Err(io::Error::other(
                "Temporary folder has an unsafe owner or permissions",
            ));
        }
        Ok(Root {
            #[cfg(target_os = "linux")]
            mount_id: mount_id(&directory)?,
            directory,
            name: path.to_string_lossy().into_owned(),
            path,
            kind: TargetKind::Temporary,
            filter: TargetFilter::All,
            recursive: false,
            anchor: None,
            ancestors: Vec::new(),
        })
    }

    pub fn open_anchor(path: PathBuf) -> io::Result<Root> {
        open_root(path)
    }

    pub fn directory_identity(directory: &File) -> io::Result<DirectoryIdentity> {
        let metadata = directory.metadata()?;
        Ok(DirectoryIdentity {
            device: metadata.dev(),
            file: metadata.ino(),
        })
    }

    pub fn verify_root(root: &Root) -> io::Result<()> {
        if !root_still_matches(root)? {
            return Err(changed());
        }
        Ok(())
    }

    pub fn protected_directory(root: &Root) -> io::Result<File> {
        root.directory.try_clone()
    }

    pub fn open_child_directory(root: &Root, name: &std::ffi::OsStr) -> io::Result<File> {
        let name = name_bytes(name)?;
        let descriptor = unsafe {
            libc::openat(
                root.directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        let directory = unsafe { File::from_raw_fd(descriptor) };
        let metadata = directory.metadata()?;
        #[cfg(target_os = "linux")]
        if mount_id(&directory)? != root.mount_id {
            return Err(io::Error::other("Skipping a mounted cleanup directory"));
        }
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || shared_without_sticky(&metadata)
            || metadata.dev() != root.directory.metadata()?.dev()
        {
            return Err(changed());
        }
        Ok(directory)
    }

    pub fn candidate_directory(
        root: &Root,
        name: &std::ffi::OsStr,
    ) -> io::Result<Option<DirectoryIdentity>> {
        let name_bytes = name_bytes(name)?;
        let mut status: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                root.directory.as_raw_fd(),
                name_bytes.as_ptr(),
                &mut status,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if status.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Ok(None);
        }
        Ok(Some(directory_identity(&open_child_directory(
            root, name,
        )?)?))
    }

    pub fn interrupted_cleanup(root: &Root, name: &std::ffi::OsStr) -> io::Result<Option<PathBuf>> {
        let recognized = name
            .to_str()
            .and_then(|name| name.strip_prefix(".spacewiz-clean-"))
            .and_then(|suffix| suffix.split_once('-'))
            .is_some_and(|(pid, serial)| {
                [pid, serial]
                    .iter()
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            });
        if !recognized {
            return Ok(None);
        }
        let directory = open_child_directory(root, name)?;
        if directory.metadata()?.mode() & 0o777 != 0o700 {
            return Ok(None);
        }
        let mut status: libc::stat = unsafe { std::mem::zeroed() };
        // Inspect only the directory entry. A recovered item may itself be a
        // link or another object that was substituted before a cleanup stopped.
        if unsafe {
            libc::fstatat(
                directory.as_raw_fd(),
                c"selected".as_ptr(),
                &mut status,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(root.path.join(name).join("selected")))
    }

    pub fn names(
        root: &Root,
        cancelled: &AtomicBool,
        limit: usize,
    ) -> io::Result<DirectoryListing> {
        // A fresh open file description gives concurrent previews independent
        // enumeration offsets while staying anchored to the retained directory.
        let duplicate = unsafe {
            libc::openat(
                root.directory.as_raw_fd(),
                c".".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if duplicate < 0 {
            return Err(io::Error::last_os_error());
        }
        let directory = unsafe { libc::fdopendir(duplicate) };
        if directory.is_null() {
            unsafe { libc::close(duplicate) };
            return Err(io::Error::last_os_error());
        }
        struct Directory(*mut libc::DIR);
        impl Drop for Directory {
            fn drop(&mut self) {
                unsafe { libc::closedir(self.0) };
            }
        }
        let directory = Directory(directory);
        let mut listing = DirectoryListing::default();
        loop {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            // readdir returns null both at EOF and on error. Only EOF has a
            // clear errno, so reset this thread's errno before each call.
            #[cfg(target_os = "linux")]
            let errno = unsafe { libc::__errno_location() };
            #[cfg(target_os = "macos")]
            let errno = unsafe { libc::__error() };
            unsafe { *errno = 0 };
            let entry = unsafe { libc::readdir(directory.0) };
            if entry.is_null() {
                let error = unsafe { *errno };
                if error != 0 {
                    listing.error = Some(io::Error::from_raw_os_error(error));
                }
                break;
            }
            let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            if listing.inspected == limit {
                listing.truncated = true;
                break;
            }
            listing.inspected += 1;
            let kind = unsafe { (*entry).d_type };
            listing.names.push(ListedName {
                name: OsString::from_vec(bytes.to_vec()),
                may_be_directory: matches!(kind, libc::DT_DIR | libc::DT_UNKNOWN),
            });
        }
        Ok(listing)
    }

    fn name_bytes(name: &std::ffi::OsStr) -> io::Result<CString> {
        if Path::new(name).components().count() != 1 || name.as_bytes().contains(&b'/') {
            return Err(io::Error::other("Cleanup requires a direct filename"));
        }
        CString::new(name.as_bytes()).map_err(|_| io::Error::other("Invalid filename"))
    }

    fn open_candidate(root: &Root, name: &std::ffi::OsStr) -> io::Result<Option<File>> {
        let name = name_bytes(name)?;
        let file = open_regular_at(root.directory.as_raw_fd(), &name)?;
        #[cfg(target_os = "linux")]
        if let Some(file) = &file
            && mount_id(file)? != root.mount_id
        {
            return Ok(None);
        }
        Ok(file)
    }

    fn open_regular_at(directory: std::os::fd::RawFd, name: &CStr) -> io::Result<Option<File>> {
        let mut status: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                directory,
                name.as_ptr(),
                &mut status,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // Classify before opening, so ordinary devices and FIFOs are never
        // opened during preview. fstat after open still checks for replacements.
        if status.st_mode & libc::S_IFMT != libc::S_IFREG
            || status.st_nlink != 1
            || status.st_uid != unsafe { libc::geteuid() }
        {
            return Ok(None);
        }
        // Linux O_PATH obtains an identity handle without opening the object
        // for I/O, even if a pathname is swapped after the metadata prefilter.
        #[cfg(target_os = "linux")]
        let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        let descriptor = unsafe { libc::openat(directory, name.as_ptr(), flags) };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(unsafe { File::from_raw_fd(descriptor) }))
    }

    fn identity(file: &File) -> io::Result<Option<Identity>> {
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Ok(None);
        }
        Ok(Some(Identity {
            device: metadata.dev(),
            file: metadata.ino(),
            bytes: metadata.len(),
            modified: metadata.modified()?,
        }))
    }

    pub fn inspect(root: &Root, name: &std::ffi::OsStr, _: bool) -> io::Result<Option<Identity>> {
        match open_candidate(root, name)? {
            Some(file) => identity(&file),
            None => Ok(None),
        }
    }

    pub fn remove(entry: &CleanupEntry, retained: &mut Vec<PathBuf>) -> io::Result<()> {
        if !root_still_matches(&entry.root)? {
            return Err(changed());
        }
        let file = open_candidate(&entry.root, &entry.name)?.ok_or_else(changed)?;
        if identity(&file)? != Some(entry.identity) {
            return Err(changed());
        }
        let quarantine = Quarantine::new(Arc::clone(&entry.root))?;
        let name = name_bytes(&entry.name)?;
        let moved_name = c"selected";
        let recovery_path = quarantine.path()?.join("selected");
        if !root_still_matches(&entry.root)? {
            return Err(changed());
        }
        if unsafe {
            libc::renameat(
                entry.root.directory.as_raw_fd(),
                name.as_ptr(),
                quarantine.directory.as_raw_fd(),
                moved_name.as_ptr(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let matches = root_still_matches(&entry.root).unwrap_or(false)
            && open_regular_at(quarantine.directory.as_raw_fd(), moved_name)
                .and_then(|file| file.map_or(Ok(None), |file| identity(&file)))
                .is_ok_and(|identity| identity == Some(entry.identity));
        if !matches {
            if restore(
                quarantine.directory.as_raw_fd(),
                moved_name,
                entry.root.directory.as_raw_fd(),
                &name,
            ) {
                return Err(changed());
            }
            let path = quarantine
                .path()
                .map(|p| p.join("selected"))
                .unwrap_or(recovery_path);
            let error = io::Error::other(format!(
                "File changed during cleanup and was kept at {}",
                path.display()
            ));
            retained.push(path);
            return Err(error);
        }
        if unsafe { libc::unlinkat(quarantine.directory.as_raw_fd(), moved_name.as_ptr(), 0) } != 0
        {
            let cause = io::Error::last_os_error();
            let path = quarantine
                .path()
                .map(|p| p.join("selected"))
                .unwrap_or(recovery_path);
            let error = io::Error::other(format!(
                "Removal failed. File kept at {} — {cause}",
                path.display()
            ));
            retained.push(path);
            return Err(error);
        }
        Ok(())
    }

    fn root_still_matches(root: &Root) -> io::Result<bool> {
        let current = open_directory(&root.path)?;
        #[cfg(target_os = "linux")]
        if mount_id(&current)? != root.mount_id {
            return Ok(false);
        }
        let metadata = current.metadata()?;
        let owner = metadata.uid();
        Ok(
            directory_identity(&current)? == directory_identity(&root.directory)?
                && (owner == unsafe { libc::geteuid() } || owner == 0)
                && !shared_without_sticky(&metadata),
        )
    }

    #[cfg(target_os = "linux")]
    fn restore(
        from: std::os::fd::RawFd,
        source: &CStr,
        to: std::os::fd::RawFd,
        destination: &CStr,
    ) -> bool {
        unsafe {
            libc::renameat2(
                from,
                source.as_ptr(),
                to,
                destination.as_ptr(),
                libc::RENAME_NOREPLACE,
            ) == 0
        }
    }

    #[cfg(target_os = "macos")]
    fn restore(
        from: std::os::fd::RawFd,
        source: &CStr,
        to: std::os::fd::RawFd,
        destination: &CStr,
    ) -> bool {
        unsafe {
            libc::renameatx_np(
                from,
                source.as_ptr(),
                to,
                destination.as_ptr(),
                libc::RENAME_EXCL,
            ) == 0
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn restore(_: std::os::fd::RawFd, _: &CStr, _: std::os::fd::RawFd, _: &CStr) -> bool {
        false
    }

    struct Quarantine {
        root: Arc<Root>,
        name: CString,
        directory: File,
    }

    impl Quarantine {
        fn new(root: Arc<Root>) -> io::Result<Self> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            for _ in 0..100 {
                let name = CString::new(format!(
                    ".spacewiz-clean-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ))
                .unwrap();
                if unsafe { libc::mkdirat(root.directory.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::AlreadyExists {
                        continue;
                    }
                    return Err(error);
                }
                let descriptor = unsafe {
                    libc::openat(
                        root.directory.as_raw_fd(),
                        name.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if descriptor < 0 {
                    return Err(io::Error::last_os_error());
                }
                let directory = unsafe { File::from_raw_fd(descriptor) };
                let metadata = directory.metadata()?;
                if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
                    return Err(io::Error::other("Cleanup quarantine permissions changed"));
                }
                return Ok(Self {
                    root,
                    name,
                    directory,
                });
            }
            Err(io::Error::other(
                "Could not create a private cleanup directory",
            ))
        }

        fn path(&self) -> io::Result<PathBuf> {
            #[cfg(target_os = "linux")]
            {
                std::fs::read_link(format!("/proc/self/fd/{}", self.directory.as_raw_fd()))
            }
            #[cfg(target_os = "macos")]
            {
                let mut path = vec![0u8; libc::PATH_MAX as usize];
                if unsafe {
                    libc::fcntl(
                        self.directory.as_raw_fd(),
                        libc::F_GETPATH,
                        path.as_mut_ptr(),
                    )
                } < 0
                {
                    return Err(io::Error::last_os_error());
                }
                let length = path
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(path.len());
                path.truncate(length);
                Ok(PathBuf::from(OsString::from_vec(path)))
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                Ok(self
                    .root
                    .path
                    .join(OsString::from_vec(self.name.as_bytes().to_vec())))
            }
        }
    }

    impl Drop for Quarantine {
        fn drop(&mut self) {
            // Only empty directories are removed. A retained changed file keeps
            // its quarantine and the report supplies its location.
            unsafe {
                libc::unlinkat(
                    self.root.directory.as_raw_fd(),
                    self.name.as_ptr(),
                    libc::AT_REMOVEDIR,
                )
            };
        }
    }
}
