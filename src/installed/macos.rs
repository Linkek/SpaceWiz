use super::{ActionKind, InstalledApp, Inventory, Outcome};
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::NSRunningApplication;
use objc2_foundation::{
    NSCocoaErrorDomain, NSData, NSDictionary, NSFileManager, NSHomeDirectory,
    NSPropertyListReadOptions, NSPropertyListSerialization, NSString, NSURL, NSUserCancelledError,
};
use std::collections::HashSet;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::macos::fs::MetadataExt as MacMetadataExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};

mod homebrew;
mod icons;
mod vendor;

pub(crate) use icons::{IconSource, load_icon};

const SOURCE: &str = "macOS application";
const SELF_BUNDLE: &str = "org.spacewiz.SpaceWiz";
const MAX_PLIST_BYTES: u64 = 4 * 1024 * 1024;
// Darwin's immutable, append-only, restricted, and no-unlink flags from <sys/stat.h>.
const PROTECTED_FLAGS: u32 = 0x001e_0006;

struct AppRoot {
    path: PathBuf,
    scope: &'static str,
    metadata: Metadata,
}

struct Bundle {
    root: PathBuf,
    path: PathBuf,
    metadata: Metadata,
    root_metadata: Metadata,
    parent_metadata: Metadata,
    identifier: String,
    row: InstalledApp,
    removal: Removal,
}

type FileIdentity = (u64, u64, i64, i64);
type AppIdentity = (
    PathBuf,
    FileIdentity,
    FileIdentity,
    PathBuf,
    String,
    String,
    String,
    String,
);

enum Removal {
    Trash,
    Vendor(vendor::Uninstaller),
    Homebrew(homebrew::Cask),
    Unavailable(&'static str),
}

impl Removal {
    fn stamp(&self) -> String {
        match self {
            Self::Trash => "trash".into(),
            Self::Vendor(uninstaller) => format!("vendor|{}", uninstaller.stamp()),
            Self::Homebrew(cask) => format!("homebrew|{}", cask.stamp()),
            Self::Unavailable(reason) => format!("unavailable|{reason}"),
        }
    }

    fn review(&self, path: &Path) -> (ActionKind, String) {
        match self {
            Self::Trash => (
                ActionKind::Uninstall,
                format!(
                    "Move {} to the Trash. This moves the app bundle only.",
                    path.display()
                ),
            ),
            Self::Vendor(uninstaller) => (ActionKind::Uninstall, uninstaller.review(path)),
            Self::Homebrew(cask) => (ActionKind::Uninstall, cask.review(path)),
            Self::Unavailable(reason) => (ActionKind::Unavailable, (*reason).into()),
        }
    }
}

pub(super) fn inventory() -> Result<Inventory, String> {
    autoreleasepool(|_| {
        let mut inventory = Inventory::default();
        visit_apps(&mut inventory.warnings, |mut bundle| {
            bundle.row.size_bytes = bundle_size(&bundle.path, &bundle.metadata).ok();
            inventory
                .icons
                .insert(bundle.row.id.clone(), IconSource::new(bundle.path));
            inventory.apps.push(bundle.row);
            true
        });
        Ok(inventory)
    })
}

pub(super) fn uninstall(app: &InstalledApp) -> Result<Outcome, String> {
    if app.source != SOURCE || app.action != ActionKind::Uninstall {
        return Err("This app has no supported removal action.".into());
    }

    autoreleasepool(|_| {
        let changed = "The app bundle changed. Refresh Apps and review it again.";
        let ((root, _, _, path, _, _, _, _), scope) = reviewed_identity(app).ok_or(changed)?;
        let root = app_root(root, scope).map_err(|_| changed)?;
        let selected = read_bundle(&root, path, &homebrew::CaskIndex::discover()).ok_or(changed)?;
        if selected.row.id != app.id {
            return Err(changed.into());
        }
        if selected.row.action != app.action
            || selected.row.review != app.review
            || selected.row.scope != app.scope
        {
            return Err(
                "The app's removal options changed. Refresh Apps and review it again.".into(),
            );
        }
        verify_bundle(&selected)?;
        match &selected.removal {
            Removal::Trash => trash_bundle(&selected),
            Removal::Vendor(uninstaller) => {
                uninstaller.run(selected.metadata.dev(), &selected.row.name)
            }
            Removal::Homebrew(cask) => {
                let home = PathBuf::from(NSHomeDirectory().to_string());
                cask.run(&home, &selected.row.name, || {
                    removal_confirmed(app).unwrap_or(false)
                })
            }
            Removal::Unavailable(reason) => Err((*reason).into()),
        }
    })
}

pub(super) fn removal_confirmed(app: &InstalledApp) -> Result<bool, String> {
    if app.source != SOURCE || app.action != ActionKind::Uninstall {
        return Ok(false);
    }
    autoreleasepool(|_| {
        let Some(((root, root_id, parent_id, path, _, _, _, removal), _)) = reviewed_identity(app)
        else {
            return Ok(false);
        };
        if !(removal.starts_with("vendor|") || removal.starts_with("homebrew|")) {
            return Ok(false);
        }
        removal_confirmed_at(&root, root_id, parent_id, &path)
    })
}

fn reviewed_identity(app: &InstalledApp) -> Option<(AppIdentity, &'static str)> {
    let identity: AppIdentity = serde_json::from_str(&app.id).ok()?;
    let (root, _, _, path, _, _, _, _) = &identity;
    let (_, scope) = application_roots()
        .into_iter()
        .find(|(expected, scope)| expected == root && *scope == app.scope)?;
    let parent = path.parent()?;
    if !is_app(path) || (parent != root && parent.parent() != Some(root)) {
        return None;
    }
    Some((identity, scope))
}

fn removal_confirmed_at(
    root: &Path,
    root_id: FileIdentity,
    parent_id: FileIdentity,
    path: &Path,
) -> Result<bool, String> {
    let Some(parent) = path
        .parent()
        .filter(|parent| *parent == root || parent.parent() == Some(root))
    else {
        return Ok(false);
    };
    let Ok(parent_metadata) = bundle_metadata(parent, root_id.0) else {
        return Ok(false);
    };
    let Ok(root_metadata) = bundle_metadata(root, root_id.0) else {
        return Ok(false);
    };
    if file_identity(&root_metadata) != root_id || file_identity(&parent_metadata) != parent_id {
        return Ok(false);
    }
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(format!(
            "Could not check the reviewed location {}: {error}",
            path.display()
        )),
    }
}

fn application_roots() -> Vec<(PathBuf, &'static str)> {
    let home = PathBuf::from(NSHomeDirectory().to_string());
    let mut roots = vec![(PathBuf::from("/Applications"), "System")];
    if home.is_absolute() && home.parent().is_some() {
        roots.push((home.join("Applications"), "Current user"));
    }
    roots
}

fn visit_apps(warnings: &mut Vec<String>, mut visit: impl FnMut(Bundle) -> bool) {
    let casks = homebrew::CaskIndex::discover();
    let mut seen = HashSet::new();
    for (path, scope) in application_roots() {
        let root = match app_root(path, scope) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                warnings.push(format!(
                    "Could not read the {scope} Applications folder: {error}"
                ));
                continue;
            }
        };
        if seen.insert(file_identity(&root.metadata))
            && !visit_folder(&root, &root.path, &casks, &mut visit, warnings)
        {
            return;
        }
    }
}

fn app_root(path: PathBuf, scope: &'static str) -> io::Result<AppRoot> {
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_dir() || fs::canonicalize(&path)? != path {
        return Err(io::Error::other(
            "the Applications directory is linked or redirected",
        ));
    }
    Ok(AppRoot {
        path,
        scope,
        metadata,
    })
}

fn visit_folder(
    root: &AppRoot,
    directory: &Path,
    casks: &homebrew::CaskIndex,
    visit: &mut impl FnMut(Bundle) -> bool,
    warnings: &mut Vec<String>,
) -> bool {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            warnings.push(format!("Could not list {}: {error}", directory.display()));
            return true;
        }
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let path = entry.path();
        if is_app(&path) {
            if let Some(bundle) = autoreleasepool(|_| read_bundle(root, path, casks))
                && !visit(bundle)
            {
                return false;
            }
        } else if directory == root.path
            && path.extension().is_none()
            && !entry.file_name().to_string_lossy().starts_with('.')
            && fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata.is_dir() && metadata.dev() == root.metadata.dev())
            && !visit_folder(root, &path, casks, visit, warnings)
        {
            return false;
        }
    }
    true
}

fn is_app(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
}

fn read_bundle(root: &AppRoot, path: PathBuf, casks: &homebrew::CaskIndex) -> Option<Bundle> {
    let metadata = bundle_metadata(&path, root.metadata.dev()).ok()?;
    let parent_metadata = bundle_metadata(path.parent()?, root.metadata.dev()).ok()?;
    let info = read_info(&path)?;
    app_executable(&path, &info)?;
    let identifier = plist_string(&info, "CFBundleIdentifier")?;
    let name = plist_string(&info, "CFBundleDisplayName")
        .or_else(|| plist_string(&info, "CFBundleName"))
        .unwrap_or_else(|| {
            path.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
    let version = plist_string(&info, "CFBundleShortVersionString")
        .or_else(|| plist_string(&info, "CFBundleVersion"))
        .unwrap_or_default();
    let removal = bundle_removal(
        root,
        &path,
        &metadata,
        &parent_metadata,
        &identifier,
        &name,
        casks,
    );
    let (action, review) = removal.review(&path);
    let id = serde_json::to_string(&(
        &root.path,
        file_identity(&root.metadata),
        file_identity(&parent_metadata),
        &path,
        review_stamp(&metadata),
        &identifier,
        &version,
        removal.stamp(),
    ))
    .ok()?;
    Some(Bundle {
        root: root.path.clone(),
        path,
        metadata,
        root_metadata: root.metadata.clone(),
        parent_metadata,
        identifier,
        row: InstalledApp {
            id,
            name,
            version,
            publisher: String::new(),
            source: SOURCE.into(),
            scope: root.scope.into(),
            size_bytes: None,
            action,
            review,
        },
        removal,
    })
}

fn app_executable(bundle: &Path, info: &NSDictionary) -> Option<PathBuf> {
    if plist_string(info, "CFBundlePackageType").as_deref() != Some("APPL") {
        return None;
    }
    let executable = plist_string(info, "CFBundleExecutable")?;
    let mut components = Path::new(&executable).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return None;
    }
    let path = bundle.join("Contents/MacOS").join(executable);
    path.is_file().then_some(path)
}

fn read_info(bundle: &Path) -> Option<Retained<NSDictionary>> {
    let contents = bundle.join("Contents");
    if !fs::symlink_metadata(&contents).ok()?.is_dir() {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(contents.join("Info.plist"))
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_PLIST_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_PLIST_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_PLIST_BYTES {
        return None;
    }
    let data = NSData::with_bytes(&bytes);
    // Foundation accepts XML and binary property lists. The optional out pointer is null.
    unsafe {
        NSPropertyListSerialization::propertyListWithData_options_format_error(
            &data,
            NSPropertyListReadOptions::empty(),
            std::ptr::null_mut(),
        )
    }
    .ok()?
    .downcast::<NSDictionary>()
    .ok()
}

fn plist_string(info: &NSDictionary, key: &str) -> Option<String> {
    let key = NSString::from_str(key);
    let value = info
        .objectForKey(&key)?
        .downcast::<NSString>()
        .ok()?
        .to_string();
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn bundle_metadata(path: &Path, device: u64) -> io::Result<Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.dev() != device || fs::canonicalize(path)? != path {
        return Err(io::Error::other(
            "the app bundle is linked or on a different volume",
        ));
    }
    Ok(metadata)
}

fn file_identity(metadata: &Metadata) -> FileIdentity {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.st_birthtime(),
        metadata.st_birthtime_nsec(),
    )
}

fn review_stamp(metadata: &Metadata) -> String {
    format!(
        "{:?}:{}:{}",
        file_identity(metadata),
        metadata.ctime(),
        metadata.ctime_nsec()
    )
}

fn bundle_removal(
    root: &AppRoot,
    path: &Path,
    metadata: &Metadata,
    parent_metadata: &Metadata,
    identifier: &str,
    name: &str,
    casks: &homebrew::CaskIndex,
) -> Removal {
    if identifier.eq_ignore_ascii_case(SELF_BUNDLE)
        || std::env::current_exe()
            .ok()
            .and_then(|exe| exe.canonicalize().ok())
            .is_some_and(|exe| exe.starts_with(path))
    {
        return Removal::Unavailable("SpaceWiz cannot uninstall itself while it is running.");
    }
    // SAFETY: geteuid has no arguments.
    if unsafe { libc::geteuid() } == 0
        || [metadata, parent_metadata, &root.metadata]
            .iter()
            .any(|stats| stats.st_flags() & PROTECTED_FLAGS != 0)
    {
        return Removal::Unavailable("macOS protects this app or its Applications folder.");
    }
    match casks.lookup(path) {
        homebrew::Match::Installed(cask) => return Removal::Homebrew(cask),
        homebrew::Match::Unverified => {
            return Removal::Unavailable(
                "SpaceWiz could not verify which Homebrew installation owns this app.",
            );
        }
        homebrew::Match::None => {}
    }
    let in_suite = path.parent() != Some(&root.path);
    match vendor::find(path, name, metadata.dev(), in_suite) {
        vendor::Match::Verified(uninstaller) => return Removal::Vendor(uninstaller),
        vendor::Match::Unverified => {
            return Removal::Unavailable(
                "SpaceWiz could not verify a unique vendor uninstaller for this app.",
            );
        }
        vendor::Match::None => {}
    }
    if in_suite {
        return Removal::Unavailable(
            "This app is part of an Applications subfolder with no verified uninstaller.",
        );
    }
    if !root.path.to_str().is_some_and(|root| {
        NSFileManager::defaultManager().isWritableFileAtPath(&NSString::from_str(root))
    }) {
        return Removal::Unavailable("The Applications folder is read-only for this user.");
    }
    match package_receipt(path) {
        Some(false) => Removal::Trash,
        Some(true) => Removal::Unavailable(
            "A macOS installer package owns this app, and SpaceWiz found no verified uninstaller.",
        ),
        None => Removal::Unavailable(
            "SpaceWiz could not check the macOS installer records for this app.",
        ),
    }
}

fn package_receipt(bundle: &Path) -> Option<bool> {
    let output = package_file_info(bundle).ok()?;
    package_receipt_from_output(&output)
}

fn package_file_info(bundle: &Path) -> io::Result<Output> {
    Command::new("/usr/sbin/pkgutil")
        .arg("--file-info")
        .arg(bundle.join("Contents/Info.plist"))
        .env("LC_ALL", "C")
        .output()
}

fn package_receipt_from_output(output: &Output) -> Option<bool> {
    if !output.status.success() {
        return None;
    }
    let info = String::from_utf8_lossy(&output.stdout);
    if !info.lines().any(|line| line.starts_with("path: ")) {
        return None;
    }
    Some(info.lines().any(|line| line.starts_with("pkgid: ")))
}

fn trash_bundle(bundle: &Bundle) -> Result<Outcome, String> {
    let identifier = NSString::from_str(&bundle.identifier);
    if !NSRunningApplication::runningApplicationsWithBundleIdentifier(&identifier).is_empty() {
        return Err(format!(
            "Quit {} before moving it to the Trash.",
            bundle.row.name
        ));
    }
    let url = NSURL::fileURLWithPath_isDirectory(
        &NSString::from_str(bundle.path.to_str().ok_or("Invalid app path.")?),
        true,
    );
    // FileManager uses a path. Run the identity checks immediately before invoking it.
    verify_bundle(bundle)?;
    let mut trashed = None;
    if let Err(error) = NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, Some(&mut trashed))
    {
        // SAFETY: Foundation always initializes its immutable error-domain constant.
        if error.code() == NSUserCancelledError
            && error
                .domain()
                .isEqualToString(unsafe { NSCocoaErrorDomain })
        {
            return Ok(Outcome::Cancelled(format!(
                "Cancelled moving {} to the Trash.",
                bundle.row.name
            )));
        }
        return Err(format!(
            "Could not move {} to the Trash: {}",
            bundle.row.name,
            error.localizedDescription()
        ));
    }
    let trashed_path = trashed
        .and_then(|url| url.path())
        .map(|path| PathBuf::from(path.to_string()));
    confirm_trash_move(bundle, trashed_path.as_deref())?;
    Ok(Outcome::Removed(format!(
        "Moved {} to the Trash.",
        bundle.row.name
    )))
}

fn confirm_trash_move(bundle: &Bundle, destination: Option<&Path>) -> Result<(), String> {
    if !removal_confirmed_at(
        &bundle.root,
        file_identity(&bundle.root_metadata),
        file_identity(&bundle.parent_metadata),
        &bundle.path,
    )? {
        return Err("macOS reported a move to the Trash. SpaceWiz could not confirm that the original location is empty. Check Applications and the Trash.".into());
    }
    if let Some(path) = destination {
        match fs::symlink_metadata(path) {
            Ok(metadata) if file_identity(&metadata) == file_identity(&bundle.metadata) => {}
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                // macOS may allow FileManager to trash an app while protecting the Trash from reads.
            }
            _ => return Err("macOS reported a move to the Trash. SpaceWiz could not match the item there. Check the Trash.".into()),
        }
    }
    Ok(())
}

fn verify_bundle(bundle: &Bundle) -> Result<(), String> {
    let changed = "The app or its Applications folder changed. Refresh Apps and review it again.";
    let device = bundle.root_metadata.dev();
    let parent = bundle.path.parent().ok_or(changed)?;
    let root = bundle_metadata(&bundle.root, device).map_err(|_| changed)?;
    let parent = bundle_metadata(parent, device).map_err(|_| changed)?;
    let current = bundle_metadata(&bundle.path, device).map_err(|_| changed)?;
    if file_identity(&root) != file_identity(&bundle.root_metadata)
        || file_identity(&parent) != file_identity(&bundle.parent_metadata)
        || review_stamp(&current) != review_stamp(&bundle.metadata)
        || [&root, &parent, &current]
            .iter()
            .any(|stats| stats.st_flags() & PROTECTED_FLAGS != 0)
    {
        return Err(changed.into());
    }
    Ok(())
}

fn bundle_size(bundle: &Path, root: &Metadata) -> io::Result<u64> {
    let mut pending = vec![bundle.to_path_buf()];
    let mut hard_links = HashSet::new();
    let mut size = 0_u64;
    let device = root.dev();
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.dev() != device {
            continue;
        }
        if !metadata.is_dir() && metadata.nlink() > 1 && !hard_links.insert(metadata.ino()) {
            continue;
        }
        size = size.saturating_add(metadata.blocks().saturating_mul(512));
        if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{SystemTime, UNIX_EPOCH};

    pub(super) struct TestRoot(pub(super) PathBuf);

    impl TestRoot {
        pub(super) fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "spacewiz-app-identities-{}-{nonce}",
                std::process::id()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(super) fn write_app(app: &Path, id: &str) {
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        let executable = app.join("Contents/MacOS/fixture");
        fs::write(&executable, "fixture").unwrap();
        fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            app.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleExecutable</key><string>fixture</string>
<key>CFBundleIdentifier</key><string>{id}</string>
</dict></plist>"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn bundle_fixture_rejects_symlink_and_distinguishes_replacements() {
        let temp = TestRoot::new();
        let applications = temp.0.join("Applications");
        fs::create_dir(&applications).unwrap();
        let root = app_root(applications.clone(), "Fixture").unwrap();
        let bundle = applications.join("Sample.app");
        fs::create_dir(&bundle).unwrap();
        let original = bundle_metadata(&bundle, root.metadata.dev()).unwrap();

        fs::rename(&bundle, applications.join("Original.app")).unwrap();
        fs::create_dir(&bundle).unwrap();
        let replaced = bundle_metadata(&bundle, root.metadata.dev()).unwrap();
        assert_ne!(file_identity(&original), file_identity(&replaced));
        let linked_bundle = applications.join("Linked.app");
        symlink(&bundle, &linked_bundle).unwrap();
        assert!(bundle_metadata(&linked_bundle, root.metadata.dev()).is_err());
        let linked_root = temp.0.join("LinkedApplications");
        symlink(&applications, &linked_root).unwrap();
        assert!(app_root(linked_root, "Fixture").is_err());
    }

    #[test]
    fn external_confirmation_checks_the_reviewed_directory_and_rejects_replacements() {
        let temp = TestRoot::new();
        let applications = temp.0.join("Applications");
        let suite = applications.join("Suite");
        let app = suite.join("Sample.app");
        fs::create_dir_all(&app).unwrap();
        let root_id = file_identity(&fs::symlink_metadata(&applications).unwrap());
        let parent_id = file_identity(&fs::symlink_metadata(&suite).unwrap());
        let check = || removal_confirmed_at(&applications, root_id, parent_id, &app).unwrap();

        assert!(!check());
        fs::rename(&app, suite.join("Original.app")).unwrap();
        assert!(check());
        fs::create_dir(&app).unwrap();
        assert!(!check());
        fs::rename(&suite, applications.join("Old Suite")).unwrap();
        fs::create_dir(&suite).unwrap();
        assert!(!check());
    }

    #[test]
    fn a_standalone_bundle_with_no_installer_receipt_is_eligible_for_trash() {
        let temp = TestRoot::new();
        let applications = temp.0.join("Applications");
        let app = applications.join("Standalone.app");
        write_app(&app, "org.fixture.Standalone");
        let output =
            package_file_info(&app).expect("pkgutil should query the fixture's Info.plist");
        assert_eq!(
            package_receipt_from_output(&output),
            Some(false),
            "pkgutil status: {}; stdout: {:?}; stderr: {:?}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let root = app_root(applications, "Fixture").unwrap();
        let bundle = autoreleasepool(|_| read_bundle(&root, app, &homebrew::CaskIndex::default()))
            .expect("fixture should appear in the app inventory");
        // SAFETY: geteuid has no arguments.
        let expected = unsafe { libc::geteuid() } != 0;
        assert_eq!(
            matches!(bundle.removal, Removal::Trash),
            expected,
            "{}",
            bundle.row.review
        );
        assert!(bundle.path.is_dir());
        assert!(confirm_trash_move(&bundle, None).is_err());
        let destination = temp.0.join("Moved.app");
        fs::rename(&bundle.path, &destination).unwrap();
        assert!(confirm_trash_move(&bundle, None).is_ok());
        assert!(confirm_trash_move(&bundle, Some(&destination)).is_ok());
        assert!(confirm_trash_move(&bundle, Some(&bundle.root)).is_err());
        fs::create_dir(&bundle.path).unwrap();
        assert!(confirm_trash_move(&bundle, Some(&destination)).is_err());
    }
}
