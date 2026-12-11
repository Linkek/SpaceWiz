use std::env;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) fn config_directory() -> Option<PathBuf> {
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

pub(crate) fn local_file_options() -> OpenOptions {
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

pub(crate) fn require_regular_file(file: &File) -> io::Result<()> {
    if file.metadata()?.is_file() {
        Ok(())
    } else {
        Err(io::Error::other("the settings store needs a regular file"))
    }
}

pub(crate) fn replace_file(
    state_path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let (temporary_path, mut temporary) = (0..16)
        .find_map(|_| {
            let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
            let path = state_path.with_file_name(format!(
                ".spacewiz-settings-{}-{serial}.tmp",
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
    let result = write(&mut temporary).and_then(|()| temporary.sync_all());
    drop(temporary);
    let result = result.and_then(|()| fs::rename(&temporary_path, state_path));
    if result.is_err() {
        let _ = fs::remove_file(temporary_path);
    }
    result
}
