//! Locally saved shortcuts. Validation and comparison never inspect a share.

use std::env;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const STATE_NAME: &str = "network-locations-v1.txt";
const LOCK_NAME: &str = "network-locations.lock";
const MAX_LOCATIONS: usize = 128;
const MAX_PATH_BYTES: usize = 4_096;
const MAX_STATE_BYTES: usize = MAX_LOCATIONS * (MAX_PATH_BYTES + 2);

pub(crate) struct NetworkLocations {
    directory: Option<PathBuf>,
    locations: Vec<PathBuf>,
    warning: Option<String>,
}

impl NetworkLocations {
    pub(crate) fn load() -> Self {
        Self::load_from(config_directory())
    }

    #[cfg(test)]
    pub(crate) fn from_settings_directory(directory: PathBuf) -> Self {
        Self::load_from(Some(directory))
    }

    fn load_from(directory: Option<PathBuf>) -> Self {
        let state = match directory.as_deref() {
            Some(directory) => read_locations(&directory.join(STATE_NAME))
                .map_err(|error| format!("Could not load saved locations: {error}")),
            None => Err("The user configuration folder could not be found.".into()),
        };
        let (locations, warning) = match state {
            Ok(state) => (state.locations, state.warning),
            Err(error) => (Vec::new(), Some(error)),
        };
        Self {
            directory,
            locations,
            warning,
        }
    }

    pub(crate) fn locations(&self) -> &[PathBuf] {
        &self.locations
    }

    pub(crate) fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    pub(crate) fn add(&mut self, input: &str) -> Result<(), String> {
        let path = validate_location(input)?;
        self.edit(|locations| {
            if locations.iter().any(|entry| same_location(entry, &path)) {
                return Ok(false);
            }
            if locations.len() >= MAX_LOCATIONS {
                return Err(
                    "The saved list is full. Forget a location before adding another.".into(),
                );
            }
            locations.push(path);
            Ok(true)
        })
    }

    pub(crate) fn remove(&mut self, path: &Path) -> Result<(), String> {
        self.edit(|locations| {
            let before = locations.len();
            locations.retain(|entry| !same_location(entry, path));
            Ok(before != locations.len())
        })
    }

    fn edit(
        &mut self,
        change: impl FnOnce(&mut Vec<PathBuf>) -> Result<bool, String>,
    ) -> Result<(), String> {
        let directory = self
            .directory
            .as_deref()
            .ok_or("The user configuration folder could not be found.")?;
        fs::create_dir_all(directory).map_err(save_error)?;
        let lock = local_file_options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join(LOCK_NAME))
            .map_err(save_error)?;
        require_regular_file(&lock).map_err(save_error)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(
                    "Another SpaceWiz window is saving locations. Try again shortly.".into(),
                );
            }
            Err(TryLockError::Error(error)) => return Err(save_error(error)),
        }

        // Another instance may have updated the list since this window opened.
        let state_path = directory.join(STATE_NAME);
        let mut state = read_locations(&state_path).map_err(save_error)?;
        if change(&mut state.locations)? {
            write_locations(directory, &state_path, &state.locations).map_err(save_error)?;
            state.warning = None;
        }
        self.locations = state.locations;
        self.warning = state.warning;
        Ok(())
    }
}

fn save_error(error: io::Error) -> String {
    format!("Could not save network locations: {error}")
}

fn config_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    let path = absolute_env("LOCALAPPDATA")?.join("SpaceWiz");
    #[cfg(target_os = "macos")]
    let path = home_directory()?.join("Library/Application Support/SpaceWiz");
    #[cfg(all(unix, not(target_os = "macos")))]
    let path = absolute_env("XDG_CONFIG_HOME")
        .or_else(|| home_directory().map(|home| home.join(".config")))?
        .join("spacewiz");
    Some(path)
}

#[cfg(not(target_os = "macos"))]
fn absolute_env(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

#[cfg(unix)]
fn home_directory() -> Option<PathBuf> {
    env::home_dir().filter(|path| path.is_absolute())
}

pub(crate) fn validate_location(input: &str) -> Result<PathBuf, String> {
    if input.trim().is_empty() {
        return Err("Enter a network location.".into());
    }
    if input.len() > MAX_PATH_BYTES {
        return Err("This network path is too long.".into());
    }
    if input.chars().any(char::is_control) {
        return Err("Enter a single path without line breaks or control characters.".into());
    }
    validate_platform_path(input)
}

#[cfg(windows)]
fn validate_platform_path(input: &str) -> Result<PathBuf, String> {
    const EXAMPLE: &str = "Enter a Windows share path such as \\\\server\\share.";
    if input.contains("://") {
        return Err(format!("Use the share path in File Explorer. {EXAMPLE}"));
    }
    let normalized = input.replace('/', "\\");
    let rest = normalized
        .strip_prefix("\\\\")
        .ok_or(EXAMPLE)?
        .trim_end_matches('\\');
    let mut parts = rest.split('\\');
    let server = parts.next().ok_or(EXAMPLE)?;
    let share = parts.next().ok_or(EXAMPLE)?;

    if server.len() > 255
        || !server.split('.').all(|label| {
            !label.is_empty()
                && label
                    .chars()
                    .all(|character| character.is_alphanumeric() || matches!(character, '-' | '_'))
        })
    {
        return Err("Use a server name or IP address without credentials or a port.".into());
    }
    if ["IPC$", "PIPE", "MAILSLOT"]
        .into_iter()
        .any(|reserved| share.eq_ignore_ascii_case(reserved))
        || !std::iter::once(share).chain(parts).all(valid_windows_name)
    {
        return Err("Enter a file share and folder names without device names, '..', or reserved characters.".into());
    }
    Ok(PathBuf::from(format!("\\\\{rest}")))
}

#[cfg(windows)]
fn valid_windows_name(name: &str) -> bool {
    if name.is_empty()
        || name.encode_utf16().count() > 255
        || name.ends_with(['.', ' '])
        || name.contains(['<', '>', ':', '"', '|', '?', '*'])
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

#[cfg(unix)]
fn validate_platform_path(input: &str) -> Result<PathBuf, String> {
    use std::path::Component;

    if !input.starts_with('/') || input.starts_with("//") {
        return Err("Mount the share first, then enter its absolute path, such as /mnt/NAS or /Volumes/NAS.".into());
    }
    let path = Path::new(input);
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err("Enter the mounted folder's path without '..'.".into());
    }
    let path: PathBuf = path.components().collect();
    if path == Path::new("/") {
        return Err("Enter the mounted folder's path below the filesystem root.".into());
    }
    Ok(path)
}

#[cfg(unix)]
pub(crate) fn same_location(first: &Path, second: &Path) -> bool {
    first == second
}

#[cfg(windows)]
pub(crate) fn same_location(first: &Path, second: &Path) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

    let wide = |part: &OsStr| -> Vec<u16> {
        part.encode_wide()
            .map(|code| {
                if code == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    code
                }
            })
            .collect()
    };
    let mut first = first.components();
    let mut second = second.components();
    loop {
        match (first.next(), second.next()) {
            (None, None) => return true,
            (Some(first), Some(second)) => {
                let first = wide(first.as_os_str());
                let second = wide(second.as_os_str());
                let (Ok(first_len), Ok(second_len)) =
                    (i32::try_from(first.len()), i32::try_from(second.len()))
                else {
                    return false;
                };
                // SAFETY: Both UTF-16 buffers are alive and have the specified lengths.
                if unsafe {
                    CompareStringOrdinal(first.as_ptr(), first_len, second.as_ptr(), second_len, 1)
                } != CSTR_EQUAL
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

#[derive(Default)]
struct SavedLocations {
    locations: Vec<PathBuf>,
    warning: Option<String>,
}

fn local_file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options
}

fn require_regular_file(file: &File) -> io::Result<()> {
    if file.metadata()?.is_file() {
        Ok(())
    } else {
        Err(io::Error::other(
            "the saved location store needs a regular file",
        ))
    }
}

fn read_locations(path: &Path) -> io::Result<SavedLocations> {
    let file = match local_file_options().open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(SavedLocations::default());
        }
        Err(error) => return Err(error),
    };
    require_regular_file(&file)?;
    let mut bytes = Vec::new();
    file.take((MAX_STATE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(io::Error::other("the saved location file is too large"));
    }

    let mut state = SavedLocations::default();
    for line in bytes.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let path = std::str::from_utf8(line)
            .ok()
            .and_then(|line| validate_location(line).ok());
        match path {
            Some(path)
                if state
                    .locations
                    .iter()
                    .any(|entry| same_location(entry, &path)) => {}
            Some(path) if state.locations.len() < MAX_LOCATIONS => state.locations.push(path),
            _ => {
                state.warning =
                    Some("SpaceWiz skipped invalid entries in the saved network locations.".into());
            }
        }
    }
    Ok(state)
}

fn write_locations(directory: &Path, state_path: &Path, locations: &[PathBuf]) -> io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let (temporary_path, mut temporary) = (0..16)
        .find_map(|_| {
            let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
            let path = directory.join(format!(
                ".network-locations-{}-{serial}.tmp",
                std::process::id()
            ));
            match local_file_options()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => Some(Ok((path, file))),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
                Err(error) => Some(Err(error)),
            }
        })
        .unwrap_or_else(|| {
            Err(io::Error::other(
                "could not create a temporary settings file",
            ))
        })?;
    let write = (|| {
        for location in locations {
            let location = location
                .to_str()
                .ok_or_else(|| io::Error::other("invalid path encoding"))?;
            writeln!(temporary, "{location}")?;
        }
        temporary.sync_all()
    })();
    drop(temporary);
    let result = write.and_then(|()| fs::rename(&temporary_path, state_path));
    if result.is_err() {
        let _ = fs::remove_file(temporary_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    const FIRST: &str = r"\\spacewiz-offline.invalid\Media";
    #[cfg(windows)]
    const FIRST_AGAIN: &str = "//SPACEWIZ-OFFLINE.INVALID/media/";
    #[cfg(windows)]
    const SECOND: &str = r"\\spacewiz-offline.invalid\Backups\Photos";

    #[cfg(unix)]
    const FIRST: &str = "/mnt/spacewiz-offline/Media";
    #[cfg(unix)]
    const FIRST_AGAIN: &str = "/mnt//spacewiz-offline/./Media/";
    #[cfg(unix)]
    const SECOND: &str = "/mnt/spacewiz-offline/Backups/Photos";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let counter = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = env::temp_dir().join(format!(
                    "spacewiz-network-test-{}-{counter}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => panic!("could not create fixture directory: {error}"),
                }
            }
        }

        fn load(&self) -> NetworkLocations {
            NetworkLocations::from_settings_directory(self.0.clone())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn saves_offline_paths_and_merges_changes_across_instances() {
        let fixture = Fixture::new();
        let mut first = fixture.load();
        let mut second = fixture.load();
        assert!(first.locations().is_empty());
        assert!(first.warning().is_none());
        first.add(FIRST).unwrap();
        second.add(SECOND).unwrap();
        first.add(FIRST_AGAIN).unwrap();
        assert_eq!(
            first.locations(),
            &[PathBuf::from(FIRST), PathBuf::from(SECOND)]
        );
        assert_eq!(fixture.load().locations(), first.locations());
        second
            .remove(&validate_location(FIRST_AGAIN).unwrap())
            .unwrap();
        assert_eq!(fixture.load().locations(), &[PathBuf::from(SECOND)]);
    }

    #[test]
    fn skips_corrupt_records_and_keeps_good_ones() {
        let fixture = Fixture::new();
        let path = fixture.0.join(STATE_NAME);
        let mut contents = format!("{FIRST}\nrelative-path\n").into_bytes();
        contents.extend_from_slice(b"\xff\n");
        fs::write(&path, contents).unwrap();
        let mut saved = fixture.load();
        assert_eq!(saved.locations(), &[PathBuf::from(FIRST)]);
        assert!(saved.warning().is_some());
        saved.add(SECOND).unwrap();
        assert!(fixture.load().warning().is_none());
    }

    #[test]
    fn lock_contention_leaves_existing_locations_intact() {
        let fixture = Fixture::new();
        let mut saved = fixture.load();
        saved.add(FIRST).unwrap();
        let lock = local_file_options()
            .write(true)
            .open(fixture.0.join(LOCK_NAME))
            .unwrap();
        lock.try_lock().unwrap();
        assert!(saved.add(SECOND).unwrap_err().contains("Try again"));
        assert_eq!(saved.locations(), &[PathBuf::from(FIRST)]);
        assert_eq!(fixture.load().locations(), saved.locations());
        drop(lock);
        saved.add(SECOND).unwrap();
        assert_eq!(saved.locations().len(), 2);
    }

    #[test]
    fn failed_replacement_does_not_leave_a_temporary_file() {
        let fixture = Fixture::new();
        let state_path = fixture.0.join(STATE_NAME);
        fs::create_dir(&state_path).unwrap();
        let locations = [PathBuf::from(FIRST)];
        assert!(write_locations(&fixture.0, &state_path, &locations).is_err());
        assert!(state_path.is_dir());
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows_unc_rejects_urls_credentials_and_device_paths() {
        for invalid in [
            "smb://user:password@server/share",
            r"\\user@server\share",
            r"\\server@443\DavWWWRoot",
            r"\\?\UNC\server\share",
            r"\\.\pipe\server",
            r"\\server\IPC$",
            r"\\server\share\..\elsewhere",
            r"\\server\share\notes.txt:alternate",
            r"\\server\share\aux.txt",
            r"\\server\share\lpt²",
            r"\\server\share\name. ",
            r"Q:\",
        ] {
            assert!(validate_location(invalid).is_err(), "{invalid}");
        }
        let mixed = validate_location("//NAS.local/Fotos/Été/").unwrap();
        assert_eq!(mixed, PathBuf::from(r"\\NAS.local\Fotos\Été"));
        assert!(same_location(&mixed, Path::new(r"\\nas.local\fotos\été\")));
        assert!(same_location(
            Path::new(r"\\NAS\Media"),
            Path::new(r"\\nas\media\")
        ));
        assert!(same_location(Path::new(r"Q:\"), Path::new("q:/")));
        assert!(!same_location(Path::new(r"Q:\"), Path::new("q:")));
    }

    #[cfg(unix)]
    #[test]
    fn unix_requires_a_mounted_absolute_path_and_preserves_case() {
        for invalid in [
            "smb://server/share",
            "//server/share",
            "/mnt/../share",
            "/",
            "/mnt/a\nnext",
            "mnt/share",
        ] {
            assert!(validate_location(invalid).is_err(), "{invalid}");
        }
        let path = validate_location("/Volumes//Media Library/./Photos/").unwrap();
        assert_eq!(path.to_str(), Some("/Volumes/Media Library/Photos"));
        assert!(!same_location(
            &path,
            Path::new("/Volumes/Media Library/photos")
        ));
    }
}
