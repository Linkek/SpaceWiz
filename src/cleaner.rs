//! Conservative cleanup of old, direct children of trusted temporary folders.
//! Selections retain their root handle and file identity through preview and removal.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

pub const MINIMUM_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_CANDIDATES: usize = 20_000;
const MAX_INSPECTED: usize = 100_000;
const MAX_ISSUES: usize = 100;

#[derive(Clone, Debug)]
pub struct CleanupTarget {
    pub name: String,
    pub path: PathBuf,
    root: Arc<Root>,
}

#[derive(Debug)]
struct Root {
    directory: File,
    path: PathBuf,
    #[cfg(windows)]
    owner_sid: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct CleanupEntry {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: SystemTime,
    root: Arc<Root>,
    name: OsString,
    identity: Identity,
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
    platform::known_paths()
        .into_iter()
        .filter_map(|path| open_target(path).ok())
        .collect()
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
        root: Arc::new(root),
    })
}

/// Safe to run on a worker thread. Links, directories, hardlinks, zero-length
/// files, recent files, and extensions outside tmp/temp/dmp are excluded.
pub fn preview(targets: &[CleanupTarget], cancelled: &AtomicBool) -> CleanupPreview {
    let mut result = CleanupPreview::default();
    'targets: for target in targets {
        if cancelled.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        let (names, truncated) = match platform::names(&target.root, cancelled) {
            Ok(names) => names,
            Err(error) => {
                push_issue(&mut result.issues, &target.root.path, error);
                continue;
            }
        };
        result.truncated |= truncated;
        for name in names {
            if cancelled.load(Ordering::Relaxed) {
                result.cancelled = true;
                break;
            }
            if !allowed_name(&name) {
                continue;
            }
            let identity = match platform::inspect(&target.root, &name, false) {
                Ok(Some(identity)) if old_enough(identity.modified) && identity.bytes > 0 => {
                    identity
                }
                Ok(_) => continue,
                Err(error) => {
                    push_issue(&mut result.issues, &target.root.path.join(&name), error);
                    continue;
                }
            };
            result.entries.push(CleanupEntry {
                path: target.root.path.join(&name),
                bytes: identity.bytes,
                modified: identity.modified,
                root: Arc::clone(&target.root),
                name,
                identity,
            });
            if result.entries.len() >= MAX_CANDIDATES {
                result.truncated = true;
                break 'targets;
            }
        }
    }
    result.cancelled |= cancelled.load(Ordering::Relaxed);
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
        let key = (entry.root.path.clone(), entry.name.clone());
        if !seen.insert(key) {
            report.skipped_files += 1;
            continue;
        }
        let result = if allowed_name(&entry.name) && old_enough(entry.identity.modified) {
            platform::remove(entry, &mut report.retained_files)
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
                push_issue(
                    &mut report.issues,
                    &entry.root.path.join(&entry.name),
                    error,
                );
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
        root: target.root,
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
        EqualSid, GetLengthSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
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
        let directory = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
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
        if !owned_by(&directory, &owner_sid)? {
            return Err(io::Error::other(
                "Temporary folder belongs to a different user",
            ));
        }
        Ok(Root {
            directory,
            path,
            owner_sid,
        })
    }

    pub fn names(root: &Root, cancelled: &AtomicBool) -> io::Result<(Vec<OsString>, bool)> {
        // Resolve the held directory rather than the original potentially renamed
        // path. Candidate handles are checked against this same directory.
        let mut names = Vec::new();
        for entry in fs::read_dir(final_path(&root.directory)?)? {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            names.push(entry?.file_name());
            if names.len() >= MAX_INSPECTED {
                return Ok((names, true));
            }
        }
        Ok((names, false))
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
        let matches = !owner.is_null()
            && unsafe { EqualSid(owner, expected.as_ptr().cast_mut().cast()) } != 0;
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

    pub fn open_root(path: PathBuf) -> io::Result<Root> {
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)?;
        let metadata = directory.metadata()?;
        let current_user = unsafe { libc::geteuid() };
        let shared_without_sticky = metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0;
        if !metadata.is_dir()
            || (metadata.uid() != current_user && metadata.uid() != 0)
            || shared_without_sticky
        {
            return Err(io::Error::other(
                "Temporary folder has an unsafe owner or permissions",
            ));
        }
        Ok(Root { directory, path })
    }

    pub fn names(root: &Root, cancelled: &AtomicBool) -> io::Result<(Vec<OsString>, bool)> {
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
        let mut names = Vec::new();
        loop {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            let entry = unsafe { libc::readdir(directory.0) };
            if entry.is_null() {
                break;
            }
            let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(OsString::from_vec(bytes.to_vec()));
            if names.len() >= MAX_INSPECTED {
                return Ok((names, true));
            }
        }
        Ok((names, false))
    }

    fn name_bytes(name: &std::ffi::OsStr) -> io::Result<CString> {
        if Path::new(name).components().count() != 1 || name.as_bytes().contains(&b'/') {
            return Err(io::Error::other("Cleanup requires a direct filename"));
        }
        CString::new(name.as_bytes()).map_err(|_| io::Error::other("Invalid filename"))
    }

    fn open_candidate(root: &Root, name: &std::ffi::OsStr) -> io::Result<Option<File>> {
        let name = name_bytes(name)?;
        open_regular_at(root.directory.as_raw_fd(), &name)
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
        let matches = open_regular_at(quarantine.directory.as_raw_fd(), moved_name)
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
        let original = root.directory.metadata()?;
        let current = std::fs::symlink_metadata(&root.path)?;
        Ok(current.is_dir() && current.dev() == original.dev() && current.ino() == original.ino())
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
