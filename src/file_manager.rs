use std::io;
use std::path::Path;

#[cfg(windows)]
pub fn open_storage_settings() -> Result<(), String> {
    show_settings("ms-settings:storagesense")
}

#[cfg(windows)]
pub(crate) fn show_settings(uri: &str) -> Result<(), String> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    let uri: Vec<u16> = uri.encode_utf16().chain(Some(0)).collect();
    // SAFETY: the worker owns this COM initialization, the URI is terminated,
    // and ShellExecuteW opens the fixed Settings protocol on the same thread.
    let status = unsafe {
        let initial = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        if initial < 0 {
            return Err(format!(
                "Could not initialize Windows Settings — {}",
                io::Error::from_raw_os_error(initial)
            ));
        }
        let result = ShellExecuteW(
            null_mut(),
            windows_sys::w!("open"),
            uri.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        );
        CoUninitialize();
        result as isize
    };
    if status <= 32 {
        return Err(format!(
            "Could not open Windows Settings (shell error {status})."
        ));
    }
    Ok(())
}

pub fn reveal(path: &Path, directory: bool) -> Result<(), String> {
    show(path, directory).map_err(|error| {
        format!(
            "Could not show {} in the file manager — {error}",
            path.display()
        )
    })
}

#[cfg(windows)]
fn show(path: &Path, directory: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName};

    if directory {
        if !path.is_dir() {
            return Err(io::Error::other("the folder is no longer available"));
        }
        std::process::Command::new(explorer_path()?)
            .arg(path)
            .spawn()?;
        return Ok(());
    }

    // The shell accepts the native UTF-16 path, including commas and spaces.
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: this worker owns its COM initialization; the shell-allocated PIDL
    // lives through the selection call and is released on the allocating thread.
    unsafe {
        let init = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        if init < 0 {
            return Err(io::Error::from_raw_os_error(init));
        }
        let mut item = ptr::null_mut();
        let mut status = SHParseDisplayName(
            wide.as_ptr(),
            ptr::null_mut(),
            &mut item,
            0,
            ptr::null_mut(),
        );
        if status >= 0 {
            status = SHOpenFolderAndSelectItems(item, 0, ptr::null(), 0);
        }
        CoTaskMemFree(item.cast());
        CoUninitialize();
        if status < 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn explorer_path() -> io::Result<std::path::PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

    // Explorer lives directly in the system Windows directory. Resolve that
    // location through the OS before passing it to CreateProcess.
    let mut buffer = vec![0u16; 260];
    loop {
        let length = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) }
            as usize;
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        if length < buffer.len() {
            let windows = std::path::PathBuf::from(OsString::from_wide(&buffer[..length]));
            return Ok(windows.join("explorer.exe"));
        }
        buffer.resize(length + 1, 0);
    }
}

#[cfg(all(test, windows))]
#[test]
fn explorer_is_resolved_inside_the_system_windows_directory() {
    let path = explorer_path().unwrap();
    assert!(path.is_absolute());
    assert_eq!(path.file_name().unwrap(), "explorer.exe");
}

#[cfg(target_os = "macos")]
fn show(path: &Path, directory: bool) -> io::Result<()> {
    let mut command = std::process::Command::new("/usr/bin/open");
    if directory {
        command.args(["-a", "Finder"]);
    } else {
        command.arg("-R");
    }
    if command.arg(path).status()?.success() {
        Ok(())
    } else {
        Err(io::Error::other("Finder could not show this item"))
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn file_uri(path: &Path) -> String {
    use std::fmt::Write as _;
    use std::os::unix::ffi::OsStrExt;

    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            write!(uri, "%{byte:02X}").expect("writing to a String");
        }
    }
    uri
}

#[cfg(all(unix, not(target_os = "macos")))]
fn show(path: &Path, directory: bool) -> io::Result<()> {
    use std::process::{Command, Stdio};

    let method = if directory {
        "ShowFolders"
    } else {
        "ShowItems"
    };
    if Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--timeout",
            "3",
            "--dest",
            "org.freedesktop.FileManager1",
            "--object-path",
            "/org/freedesktop/FileManager1",
            "--method",
        ])
        .arg(format!("org.freedesktop.FileManager1.{method}"))
        .arg(format!("['{}']", file_uri(path)))
        .arg("''")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
    {
        return Ok(());
    }
    let folder = if directory {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    if !folder.is_dir() {
        return Err(io::Error::other("the folder is no longer available"));
    }
    if Command::new("xdg-open").arg(folder).status()?.success() {
        Ok(())
    } else {
        Err(io::Error::other("the desktop could not open this folder"))
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn file_manager_uri_preserves_raw_filename_and_escapes_argument_syntax() {
        let path = Path::new(OsStr::from_bytes(b"/tmp/a b,'#%\xff"));
        assert_eq!(file_uri(path), "file:///tmp/a%20b%2C%27%23%25%FF");
    }
}
