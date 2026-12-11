use super::elevation::{launch_with_uac, machine_launch_is_protected};
use super::{
    REGISTRY_VIEWS, RegistryKey, Scope, absolute_drive_path, normalized_local, path_under,
    uninstaller_filename, valid_product_code, wide, windows_directory,
};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::ptr::null_mut;
use windows::core::PCWSTR;
use windows_sys::Win32::Foundation::{ERROR_ELEVATION_REQUIRED, LocalFree, WAIT_OBJECT_0};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_EXECUTE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, GetBinaryTypeW, GetFileInformationByHandle,
};
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::SystemInformation::{
    GetSystemDirectoryW, GetSystemWindowsDirectoryW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken, WaitForSingleObject,
};
use windows_sys::Win32::System::WindowsProgramming::{SCS_32BIT_BINARY, SCS_64BIT_BINARY};
use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

const STEAM_KEY: &str = "Steam App ";
const STEAM_REGISTRATION: &str = r"Software\Valve\Steam";

pub(super) struct RegisteredCommand<'a> {
    path: PathBuf,
    tail: &'a str,
}

impl<'a> RegisteredCommand<'a> {
    pub(super) fn parse(command: &'a str) -> Option<Self> {
        let (executable, tail) = split_command(command)?;
        let path = PathBuf::from(expand(executable)?.as_ref());
        if !absolute_drive_path(&path) || !is_executable_name(&path) {
            return None;
        }
        Some(Self { path, tail })
    }

    pub(super) fn vendor(self, name: &str, location: &str, scope: Scope) -> Option<NativeCommand> {
        let executable = Executable::resolve(&self.path)?;
        let path = &executable.path;
        if is_command_host(path) {
            return None;
        }

        let location = location.trim().trim_matches('"');
        let in_install_location = if location.is_empty() {
            false
        } else {
            let location = normalized_local(Path::new(expand(location)?.as_ref()))?;
            if location.parent().is_none() || !location.is_dir() || !path_under(path, &location) {
                return None;
            }
            true
        };

        let args = arguments(self.tail)?;
        if args
            .iter()
            .any(|arg| matches!(arg.as_str(), "&" | "&&" | "|" | "||" | ">" | ">>" | "<"))
        {
            return None;
        }
        if args.iter().any(|arg| {
            (scope == Scope::Machine && arg.eq_ignore_ascii_case("/currentuser"))
                || (scope == Scope::User && arg.eq_ignore_ascii_case("/allusers"))
        }) {
            return None;
        }

        let filename = path.file_name()?.to_str()?;
        let dedicated = uninstaller_filename(path);
        if filename.eq_ignore_ascii_case("Update.exe") && !dedicated && !in_install_location {
            // Squirrel registers Update.exe beside the application, using this exact verb.
            if args.len() != 1 || !args[0].eq_ignore_ascii_case("--uninstall") {
                return None;
            }
        } else if !dedicated {
            let stem = compact(path.file_stem()?.to_str()?);
            let identifies_app = !stem.is_empty() && stem == compact(name);
            if (!in_install_location && !identifies_app)
                || !args.iter().any(|arg| removal_switch(arg))
            {
                return None;
            }
        }

        // NSIS consumes everything after `_?=` as an unquoted installation path.
        // If present, require that path to identify this uninstaller's directory.
        if let Some((_, target)) = self.tail.split_once("_?=")
            && (!dedicated || normalized_local(Path::new(target)).as_deref() != path.parent())
        {
            return None;
        }

        Some(NativeCommand {
            executable,
            tail: self.tail.to_owned(),
        })
    }

    pub(super) fn steam(self, key: &str) -> Option<NativeCommand> {
        let target = steam_target(key, &self.path, self.tail)?;
        let executable = Executable::resolve(&self.path)?;
        if !executable
            .path
            .file_name()?
            .eq_ignore_ascii_case("steam.exe")
            || !steam_client_matches(&executable)
        {
            return None;
        }
        Some(NativeCommand {
            executable,
            tail: target,
        })
    }

    pub(super) fn bundle(self, key: &str, cache_path: &str) -> Option<NativeCommand> {
        let executable = Executable::resolve(&self.path)?;
        let cached = normalized_local(Path::new(expand(cache_path)?.as_ref()))?;
        let bundle_id = executable.path.parent()?.file_name()?.to_str()?;
        let args = arguments(self.tail)?;
        if executable.path != cached
            || !valid_product_code(key)
            || !bundle_id.eq_ignore_ascii_case(key)
            || is_command_host(&executable.path)
            || args.len() != 1
            || !removal_switch(&args[0])
        {
            return None;
        }
        Some(NativeCommand {
            executable,
            tail: self.tail.to_owned(),
        })
    }
}

fn split_command(command: &str) -> Option<(&str, &str)> {
    if command.chars().any(|ch| ch.is_control() && ch != '\t') {
        return None;
    }
    let command = command.trim_start_matches([' ', '\t']);
    let (path, tail) = if let Some(quoted) = command.strip_prefix('"') {
        quoted.split_once('"')?
    } else {
        let lower = command.to_ascii_lowercase();
        let end = lower.match_indices(".exe").find_map(|(start, suffix)| {
            let end = start + suffix.len();
            let (path, tail) = command.split_at(end);
            let trimmed = tail.trim_start_matches([' ', '\t']);
            let boundary = tail.is_empty() || trimmed.len() < tail.len();
            // A legacy unquoted path with spaces is usable when the argument tail has a
            // clear boundary. We give Windows the resolved executable explicitly.
            (boundary
                && (trimmed.is_empty()
                    || !path.contains([' ', '\t'])
                    || trimmed.starts_with(['/', '-', '_'])
                    || trimmed.starts_with("steam://")))
            .then_some(end)
        })?;
        command.split_at(end)
    };
    if path.is_empty() || (!tail.is_empty() && !tail.starts_with([' ', '\t'])) {
        return None;
    }
    Some((path, tail.trim_start_matches([' ', '\t'])))
}

fn arguments(tail: &str) -> Option<Vec<String>> {
    let line = wide(&format!("uninstaller.exe {tail}"));
    let mut count = 0;
    // SAFETY: line is terminated and the output count is writable for this call.
    let argv = unsafe { CommandLineToArgvW(line.as_ptr(), &mut count) };
    if argv.is_null() {
        return None;
    }
    // SAFETY: the returned pointer array and its terminated strings live until LocalFree.
    unsafe {
        let values = std::slice::from_raw_parts(argv, count as usize)
            .iter()
            .skip(1)
            .map(|&value| PCWSTR::from_raw(value).to_string().ok())
            .collect();
        LocalFree(argv.cast());
        values
    }
}

pub(super) fn expand(value: &str) -> Option<std::borrow::Cow<'_, str>> {
    if !value.contains('%') {
        return Some(value.into());
    }
    if value.contains('\0') {
        return None;
    }
    let value = wide(value);
    // SAFETY: value is terminated and the first call requests the required capacity.
    let count = unsafe { ExpandEnvironmentStringsW(value.as_ptr(), null_mut(), 0) };
    if count == 0 || count > 32767 {
        return None;
    }
    let mut buffer = vec![0u16; count as usize];
    // SAFETY: the output buffer has room for count UTF-16 units.
    let written = unsafe { ExpandEnvironmentStringsW(value.as_ptr(), buffer.as_mut_ptr(), count) };
    if written == 0 || written > count {
        return None;
    }
    String::from_utf16(&buffer[..written as usize - 1])
        .ok()
        .map(Into::into)
}

fn compact(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn removal_switch(arg: &str) -> bool {
    matches!(
        arg.to_ascii_lowercase().as_str(),
        "/uninstall"
            | "-uninstall"
            | "--uninstall"
            | "/remove"
            | "-remove"
            | "--remove"
            | "/mode=uninstall"
            | "--mode=uninstall"
    )
}

fn is_executable_name(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

fn is_command_host(path: &Path) -> bool {
    let Some(name) = path.file_stem().and_then(|part| part.to_str()) else {
        return true;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "cmd"
            | "powershell"
            | "powershell_ise"
            | "pwsh"
            | "mshta"
            | "wscript"
            | "cscript"
            | "rundll32"
            | "regsvr32"
            | "msiexec"
            | "msbuild"
            | "installutil"
            | "bash"
            | "sh"
            | "wsl"
            | "python"
            | "pythonw"
            | "py"
            | "node"
            | "deno"
    )
}

pub(super) fn registered_msi(command: &str, key: &str) -> bool {
    if !valid_product_code(key) {
        return false;
    }
    let Some((path, tail)) = split_command(command) else {
        return false;
    };
    if !path.eq_ignore_ascii_case("msiexec.exe") {
        let path = expand(path).and_then(|path| normalized_local(Path::new(path.as_ref())));
        let system_msi = windows_directory(GetSystemDirectoryW)
            .and_then(|system| normalized_local(&system.join("msiexec.exe")));
        if path.is_none() || path != system_msi {
            return false;
        }
    }
    let Some(args) = arguments(tail) else {
        return false;
    };
    let (verb, code) = match args.as_slice() {
        [attached] if attached.is_char_boundary(2) => attached.split_at(2),
        [verb, code] => (verb.as_str(), code.as_str()),
        _ => return false,
    };
    matches!(
        verb.to_ascii_lowercase().as_str(),
        "/i" | "/x" | "/uninstall"
    ) && code.eq_ignore_ascii_case(key)
}

pub(super) fn is_steam_key(key: &str) -> bool {
    key.get(..STEAM_KEY.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(STEAM_KEY))
}

fn steam_target(key: &str, path: &Path, tail: &str) -> Option<String> {
    if !is_steam_key(key) || !path.file_name()?.eq_ignore_ascii_case("steam.exe") {
        return None;
    }
    let id = &key[STEAM_KEY.len()..];
    let numeric: u32 = id.parse().ok()?;
    if numeric == 0 || numeric.to_string() != id {
        return None;
    }
    let target = format!("steam://uninstall/{id}");
    (arguments(tail)?.as_slice() == [target.as_str()]).then_some(target)
}

fn steam_client_matches(executable: &Executable) -> bool {
    REGISTRY_VIEWS.iter().any(|&(view, _)| {
        [Scope::User, Scope::Machine].into_iter().any(|scope| {
            let Ok(key) = RegistryKey::open(scope.key(), STEAM_REGISTRATION, view) else {
                return false;
            };
            let path = match scope {
                Scope::User => PathBuf::from(key.string("SteamExe")),
                Scope::Machine => PathBuf::from(key.string("InstallPath")).join("steam.exe"),
            };
            normalized_local(&path).is_some_and(|registered| registered == executable.path)
        })
    })
}

#[derive(Hash)]
pub(super) struct NativeCommand {
    executable: Executable,
    tail: String,
}

pub(super) enum StartedProcess {
    Direct(Child),
    Elevated(Option<OwnedHandle>),
}

impl StartedProcess {
    pub(super) fn wait(self) -> io::Result<Option<u32>> {
        match self {
            Self::Direct(mut child) => child
                .wait()
                .map(|status| status.code().map(|code| code as u32)),
            Self::Elevated(None) => Ok(None),
            Self::Elevated(Some(process)) => {
                // SAFETY: the owned process handle is live and the exit code storage is writable.
                unsafe {
                    if WaitForSingleObject(process.as_raw_handle(), INFINITE) != WAIT_OBJECT_0 {
                        return Err(io::Error::last_os_error());
                    }
                    let mut code = 0;
                    if GetExitCodeProcess(process.as_raw_handle(), &mut code) == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(Some(code))
                }
            }
        }
    }
}

impl NativeCommand {
    pub(super) fn spawn(self, machine_key: Option<&RegistryKey>) -> io::Result<StartedProcess> {
        let path = &self.executable.path;
        let trusted = || machine_key.is_some_and(|key| machine_launch_is_protected(key, path));
        if elevated()? && !trusted() {
            return Err(io::Error::other(
                "Run SpaceWiz without administrator privileges to start a registered uninstaller.",
            ));
        }
        // Disallow write and delete sharing until the reviewed image has been started.
        let file = open_for_launch(path)?;
        if file_stamp(&file)? != self.executable.stamp {
            return Err(io::Error::other(super::STALE));
        }
        let directory = path
            .parent()
            .ok_or_else(|| io::Error::other(super::STALE))?;
        let mut command = Command::new(path);
        command.current_dir(directory);
        if !self.tail.is_empty() {
            // The executable path is bound separately. Keep the vendor's exact argument
            // quoting for installers that read GetCommandLineW directly.
            command.raw_arg(&self.tail);
        }
        match command.spawn() {
            Ok(child) => Ok(StartedProcess::Direct(child)),
            Err(error)
                if error.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED as i32) && trusted() =>
            {
                launch_with_uac(path, directory, &self.tail).map(StartedProcess::Elevated)
            }
            Err(error) => Err(error),
        }
    }
}

#[derive(Hash)]
struct Executable {
    path: PathBuf,
    stamp: FileStamp,
}

impl Executable {
    fn resolve(path: &Path) -> Option<Self> {
        let path = normalized_local(path)?;
        let system = normalized_local(&windows_directory(GetSystemWindowsDirectoryW)?)?;
        if !is_executable_name(&path)
            || path_under(&path, &system)
            || path.parent()?.parent().is_none()
        {
            return None;
        }
        let path_wide = wide(path.to_str()?);
        let mut binary_type = 0;
        // SAFETY: path_wide is terminated and binary_type is valid output storage.
        if unsafe { GetBinaryTypeW(path_wide.as_ptr(), &mut binary_type) } == 0
            || !matches!(binary_type, SCS_32BIT_BINARY | SCS_64BIT_BINARY)
        {
            return None;
        }
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&path)
            .ok()?;
        Some(Self {
            path,
            stamp: file_stamp(&file).ok()?,
        })
    }
}

#[derive(Hash, PartialEq, Eq)]
struct FileStamp {
    volume: u32,
    id: (u32, u32),
    size: (u32, u32),
    created: (u32, u32),
    modified: (u32, u32),
}

fn open_for_launch(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_EXECUTE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .open(path)
}

fn file_stamp(file: &File) -> io::Result<FileStamp> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the live handle and info is writable for the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FileStamp {
        volume: info.dwVolumeSerialNumber,
        id: (info.nFileIndexHigh, info.nFileIndexLow),
        size: (info.nFileSizeHigh, info.nFileSizeLow),
        created: (
            info.ftCreationTime.dwHighDateTime,
            info.ftCreationTime.dwLowDateTime,
        ),
        modified: (
            info.ftLastWriteTime.dwHighDateTime,
            info.ftLastWriteTime.dwLowDateTime,
        ),
    })
}

fn elevated() -> io::Result<bool> {
    let mut token = null_mut();
    // SAFETY: the process handle is the current process and token is writable output storage.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful OpenProcessToken returns an owned handle.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut information = TOKEN_ELEVATION::default();
    let mut size = 0;
    // SAFETY: the buffer matches TokenElevation and size is valid output storage.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&mut information as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(information.TokenIsElevated != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_and_legacy_unquoted_paths_without_rewriting_arguments() {
        let exe = r"C:\Program Files\Sample\Uninstall Sample.exe";
        let tail = r#"/currentuser --label "A & B" --directory "C:\My Files\\""#;
        for command in [format!("\"{exe}\" {tail}"), format!("{exe}\t{tail}")] {
            let parsed = RegisteredCommand::parse(&command).unwrap();
            assert_eq!(parsed.path, Path::new(exe));
            assert_eq!(parsed.tail, tail);
            assert_eq!(
                arguments(parsed.tail).unwrap(),
                [
                    "/currentuser",
                    "--label",
                    "A & B",
                    "--directory",
                    r"C:\My Files\"
                ]
            );
        }
        for command in [
            r"uninstall.exe",
            r"C:uninstall.exe",
            r"\\server\share\uninstall.exe",
            r"C:\apps\..\uninstall.exe",
            r"C:\apps\uninstall.exe:other",
            r"C:\apps\uninstall.bat",
            r#""C:\apps\uninstall.exe"/uninstall"#,
        ] {
            assert!(RegisteredCommand::parse(command).is_none(), "{command}");
        }
    }

    #[test]
    fn steam_uri_must_match_the_selected_game_and_have_no_other_arguments() {
        let exe = Path::new(r"D:\Games\Steam\steam.exe");
        let key = "Steam App 123456";
        let target = "steam://uninstall/123456";
        assert_eq!(steam_target(key, exe, target).as_deref(), Some(target));
        assert_eq!(
            steam_target(key, exe, &format!("\"{target}\"")).as_deref(),
            Some(target)
        );
        for tail in [
            "steam://uninstall/543210",
            "steam://uninstall/123456 -silent",
            "steam://run/123456",
            "steam://uninstall/123456?ignored",
            "steam://uninstall/123456/",
        ] {
            assert_eq!(steam_target(key, exe, tail), None);
        }
        assert_eq!(steam_target("Other App 123456", exe, target), None);
        assert_eq!(steam_target(key, Path::new("Other.exe"), target), None);
    }

    #[test]
    fn validates_native_electron_inno_squirrel_and_custom_commands() {
        let directory = std::env::temp_dir().join(format!(
            "SpaceWiz uninstall fixture {}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        struct TestDirectory(PathBuf);
        impl Drop for TestDirectory {
            fn drop(&mut self) {
                for entry in std::fs::read_dir(&self.0).unwrap().flatten() {
                    let _ = std::fs::remove_file(entry.path());
                }
                let _ = std::fs::remove_dir(&self.0);
            }
        }
        let directory = TestDirectory(directory);
        let probe = windows_directory(GetSystemDirectoryW)
            .unwrap()
            .join("whoami.exe");
        for (file, args, register_directory) in [
            ("Uninstall Sample App.exe", "/currentuser", false),
            ("unins000.exe", r#"/LOG="some path.log""#, true),
            ("Update.exe", "--uninstall", false),
            (
                "Maintenance.exe",
                r#"--uninstall --installation "Unicode ü""#,
                true,
            ),
        ] {
            let file = directory.0.join(file);
            std::fs::copy(&probe, &file).unwrap();
            let command = format!("\"{}\" {args}", file.display());
            let location = if register_directory {
                directory.0.to_str().unwrap()
            } else {
                ""
            };
            let native = RegisteredCommand::parse(&command)
                .unwrap()
                .vendor("Sample App", location, Scope::User)
                .unwrap();
            assert_eq!(native.tail, args);
        }
        let executable = directory.0.join("Uninstall Sample App.exe");
        let open_for_change = |access| OpenOptions::new().access_mode(access).open(&executable);
        let change_access = [
            windows_sys::Win32::Storage::FileSystem::FILE_WRITE_DATA,
            windows_sys::Win32::Storage::FileSystem::DELETE,
        ];
        let pin = open_for_launch(&executable).unwrap();
        assert!(File::open(&executable).is_ok());
        for access in change_access {
            assert_eq!(
                open_for_change(access).unwrap_err().raw_os_error(),
                Some(windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32)
            );
        }
        drop(pin);
        assert!(
            change_access
                .into_iter()
                .all(|access| open_for_change(access).is_ok())
        );

        let junction = directory.0.join("alias");
        let output = Command::new("cmd")
            .current_dir(&directory.0)
            .args(["/D", "/C", "mklink", "/J", "alias", "."])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let through_junction = junction.join(executable.file_name().unwrap());
        let resolved = Executable::resolve(&through_junction);
        std::fs::remove_dir(&junction).unwrap();
        assert!(resolved.is_none());
        let command = format!("\"{}\" /allusers", executable.display());
        assert!(
            RegisteredCommand::parse(&command)
                .unwrap()
                .vendor("Sample App", "", Scope::User)
                .is_none()
        );
        let command = format!("\"{}\" _?={}", executable.display(), directory.0.display());
        assert!(
            RegisteredCommand::parse(&command)
                .unwrap()
                .vendor("Sample App", "", Scope::User)
                .is_some()
        );
        let command = format!(
            "\"{}\" _?={}\\unrelated",
            executable.display(),
            directory.0.display()
        );
        assert!(
            RegisteredCommand::parse(&command)
                .unwrap()
                .vendor("Sample App", "", Scope::User)
                .is_none()
        );
    }
}
