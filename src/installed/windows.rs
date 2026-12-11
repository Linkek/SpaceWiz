use super::{ActionKind, InstalledApp, Inventory, Outcome};
use crate::file_manager::show_settings;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::Command;
use std::ptr::{null, null_mut};
use windows::ApplicationModel::{Package, PackageSignatureKind};
use windows::Management::Deployment::{PackageManager, PackageTypes};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::HSTRING;
use windows_sys::Win32::Foundation::{
    ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_INSTALL_USEREXIT, ERROR_NO_MORE_ITEMS,
    ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, ERROR_SUCCESS_REBOOT_REQUIRED, ERROR_UNKNOWN_PRODUCT,
};
use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLPROPERTY_INSTALLEDPRODUCTNAME, INSTALLPROPERTY_PRODUCTSTATE, MSIINSTALLCONTEXT,
    MSIINSTALLCONTEXT_MACHINE, MSIINSTALLCONTEXT_USERMANAGED, MSIINSTALLCONTEXT_USERUNMANAGED,
    MsiGetProductInfoExW,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    RRF_NOEXPAND, RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegCloseKey,
    RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
use windows_sys::Win32::System::SystemInformation::{
    GetSystemDirectoryW, GetSystemWindowsDirectoryW,
};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;

mod icons;
pub(crate) use icons::{IconSource, load_icon};

const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
const SETTINGS_URI: &str = "ms-settings:appsfeatures";
const STALE: &str =
    "This application registration changed or disappeared. Refresh the list and review it again.";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

struct RegistryKey(HKEY);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns the key opened with RegOpenKeyExW.
        unsafe { RegCloseKey(self.0) };
    }
}

impl RegistryKey {
    fn open(root: HKEY, path: &str, view: u32) -> io::Result<Self> {
        let path = wide(path);
        let mut key = null_mut();
        // SAFETY: path is terminated and key is valid storage for the returned handle.
        let status = unsafe { RegOpenKeyExW(root, path.as_ptr(), 0, KEY_READ | view, &mut key) };
        match status {
            ERROR_SUCCESS => Ok(Self(key)),
            _ => Err(io::Error::from_raw_os_error(status as i32)),
        }
    }

    fn string(&self, name: &str) -> String {
        let name = wide(name);
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
        let mut size = 0;
        // SAFETY: name is terminated and a null data pointer requests the byte count.
        let status = unsafe {
            RegGetValueW(
                self.0,
                null(),
                name.as_ptr(),
                flags,
                null_mut(),
                null_mut(),
                &mut size,
            )
        };
        if status != ERROR_SUCCESS || size > 65_536 {
            return String::new();
        }
        let mut buffer = vec![0u16; size.div_ceil(2) as usize];
        // SAFETY: the UTF-16 buffer has at least size bytes of writable capacity.
        let status = unsafe {
            RegGetValueW(
                self.0,
                null(),
                name.as_ptr(),
                flags,
                null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if status != ERROR_SUCCESS || size % 2 != 0 {
            return String::new();
        }
        let value = &buffer[..(size / 2) as usize];
        String::from_utf16(value.strip_suffix(&[0]).unwrap_or(value)).unwrap_or_default()
    }

    fn dword(&self, name: &str) -> Option<u32> {
        let name = wide(name);
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: name is terminated and RegGetValueW can write up to four bytes to value.
        let status = unsafe {
            RegGetValueW(
                self.0,
                null(),
                name.as_ptr(),
                RRF_RT_REG_DWORD,
                null_mut(),
                (&mut value as *mut u32).cast(),
                &mut size,
            )
        };
        (status == ERROR_SUCCESS).then_some(value)
    }

    fn entries(&self) -> impl Iterator<Item = io::Result<String>> + '_ {
        (0..).map_while(|index| {
            // Windows limits registry key names to 255 characters.
            let mut buffer = [0u16; 256];
            let mut size = buffer.len() as u32;
            // SAFETY: the name buffer is writable, and all unused output pointers are null.
            let status = unsafe {
                RegEnumKeyExW(
                    self.0,
                    index,
                    buffer.as_mut_ptr(),
                    &mut size,
                    null(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                )
            };
            match status {
                ERROR_SUCCESS => {
                    Some(String::from_utf16(&buffer[..size as usize]).map_err(io::Error::other))
                }
                ERROR_NO_MORE_ITEMS => None,
                _ => Some(Err(io::Error::from_raw_os_error(status as i32))),
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Machine,
    User,
}

impl Scope {
    fn key(self) -> HKEY {
        match self {
            Self::Machine => HKEY_LOCAL_MACHINE,
            Self::User => HKEY_CURRENT_USER,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Machine => "machine",
            Self::User => "user",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Machine => "All users",
            Self::User => "Current user",
        }
    }
}

const REGISTRY_VIEWS: [(u32, &str); 2] = [(KEY_WOW64_64KEY, "64"), (KEY_WOW64_32KEY, "32")];

#[derive(Hash)]
struct Registration {
    name: String,
    version: String,
    publisher: String,
    command: String,
    install_location: String,
    size_kib: Option<u32>,
    msi: bool,
    no_remove: bool,
}

impl Registration {
    fn read(key: &RegistryKey, subkey: &str) -> Option<Self> {
        let name = key.string("DisplayName").trim().to_owned();
        let publisher = key.string("Publisher").trim().to_owned();
        if name.is_empty()
            || name.contains('\0')
            || key.dword("SystemComponent").is_some_and(|value| value != 0)
            || !key.string("ParentKeyName").is_empty()
            || !key.string("ParentDisplayName").is_empty()
            || is_update(subkey, &key.string("ReleaseType"))
            || is_runtime(&name, &publisher)
        {
            return None;
        }
        Some(Self {
            name,
            version: key.string("DisplayVersion").trim().to_owned(),
            publisher,
            command: key.string("UninstallString"),
            install_location: key.string("InstallLocation"),
            size_kib: key.dword("EstimatedSize").filter(|size| *size > 0),
            msi: key.dword("WindowsInstaller") == Some(1),
            no_remove: key.dword("NoRemove").is_some_and(|value| value != 0),
        })
    }

    fn fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }

    fn plan(&self, subkey: &str, scope: Scope) -> Plan {
        if self.no_remove {
            return Plan::Unavailable;
        }
        if self.msi {
            return if valid_product_code(subkey)
                && msi_matches_registration(subkey, scope, &self.name)
            {
                Plan::Msi(subkey.to_owned())
            } else {
                Plan::Settings
            };
        }
        if let Some((path, args)) = vendor_command(&self.command)
            && let Some(file) = validated_vendor_file(&path, &self.install_location)
        {
            return Plan::Vendor(file, args);
        }
        Plan::Settings
    }

    fn app(&self, subkey: &str, scope: Scope, view: &str, plan: &Plan) -> InstalledApp {
        let (action, review) = match plan {
            Plan::Msi(_) => (
                ActionKind::Uninstall,
                "Windows Installer will open for this app. Follow its prompts to uninstall.",
            ),
            Plan::Vendor(_, _) => (
                ActionKind::Uninstall,
                "The app's registered uninstaller will open. Follow its prompts to uninstall.",
            ),
            Plan::Settings => (
                ActionKind::Manage,
                "Find this app in Windows Settings and use its Uninstall option when available.",
            ),
            Plan::Unavailable => (
                ActionKind::Unavailable,
                "This app is registered without a Remove option.",
            ),
        };
        let mut state = DefaultHasher::new();
        self.hash(&mut state);
        plan.hash(&mut state);
        InstalledApp {
            id: format!(
                "arp:{}:{}:{:016x}:{}",
                scope.id(),
                view,
                state.finish(),
                subkey
            ),
            name: self.name.clone(),
            version: self.version.clone(),
            publisher: self.publisher.clone(),
            source: if self.msi {
                "Windows Installer"
            } else {
                "Windows desktop"
            }
            .to_owned(),
            scope: scope.label().to_owned(),
            size_bytes: self.size_kib.map(|size| u64::from(size) * 1024),
            action,
            review: review.to_owned(),
        }
    }
}

fn is_update(key: &str, release_type: &str) -> bool {
    let key = key.to_ascii_uppercase();
    let update_id = key.strip_prefix("KB").or_else(|| key.strip_prefix('Q'));
    update_id.is_some_and(|digits| digits.len() >= 6 && digits.bytes().all(|b| b.is_ascii_digit()))
        || matches!(key.as_str(), "IEUPDATE" | "OEUPDATE")
        || matches!(
            release_type.trim().to_ascii_lowercase().as_str(),
            "update"
                | "security update"
                | "critical update"
                | "hotfix"
                | "update rollup"
                | "service pack"
        )
}

fn is_runtime(name: &str, publisher: &str) -> bool {
    if !publisher.to_ascii_lowercase().starts_with("microsoft") {
        return false;
    }
    let name = name.to_ascii_lowercase();
    (name.starts_with("microsoft visual c++ ") && name.contains("redistributable"))
        || [
            "microsoft .net runtime",
            "microsoft .net host",
            "microsoft .net framework",
            "microsoft windows desktop runtime",
            "microsoft asp.net core shared framework",
            "microsoft edge webview2 runtime",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

#[derive(Hash, Clone)]
struct VendorFile {
    path: PathBuf,
    size: u64,
    creation_time: u64,
    last_write_time: u64,
}

#[derive(Hash)]
enum Plan {
    Msi(String),
    Vendor(VendorFile, Vec<String>),
    Settings,
    Unavailable,
}

fn valid_product_code(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 38
        && bytes[0] == b'{'
        && bytes[37] == b'}'
        && bytes[1..37].iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn msi_arguments(product: &str) -> [&str; 3] {
    ["/x", product, "/norestart"]
}

fn msi_matches_registration(product: &str, scope: Scope, name: &str) -> bool {
    let product = wide(product);
    let installed = |context: MSIINSTALLCONTEXT| {
        let mut state = [0u16; 2];
        let mut length = state.len() as u32;
        // SAFETY: product is a validated, terminated GUID, and state has room for two UTF-16 units.
        let status = unsafe {
            MsiGetProductInfoExW(
                product.as_ptr(),
                null(),
                context,
                INSTALLPROPERTY_PRODUCTSTATE,
                state.as_mut_ptr(),
                &mut length,
            )
        };
        match status {
            ERROR_SUCCESS => Some(state[0] == u16::from(b'5')),
            ERROR_UNKNOWN_PRODUCT => Some(false),
            _ => None,
        }
    };
    // msiexec /x selects a product code. If the code exists in multiple
    // installation contexts, leave the context selection to Windows Settings.
    let context = match (
        scope,
        installed(MSIINSTALLCONTEXT_MACHINE),
        installed(MSIINSTALLCONTEXT_USERMANAGED),
        installed(MSIINSTALLCONTEXT_USERUNMANAGED),
    ) {
        (Scope::Machine, Some(true), Some(false), Some(false)) => MSIINSTALLCONTEXT_MACHINE,
        (Scope::User, Some(false), Some(true), Some(false)) => MSIINSTALLCONTEXT_USERMANAGED,
        (Scope::User, Some(false), Some(false), Some(true)) => MSIINSTALLCONTEXT_USERUNMANAGED,
        _ => return false,
    };
    let mut registered_name = vec![0u16; name.encode_utf16().count() + 1];
    let mut length = registered_name.len() as u32;
    // SAFETY: the terminated GUID and the output buffer remain valid throughout the call.
    let status = unsafe {
        MsiGetProductInfoExW(
            product.as_ptr(),
            null(),
            context,
            INSTALLPROPERTY_INSTALLEDPRODUCTNAME,
            registered_name.as_mut_ptr(),
            &mut length,
        )
    };
    status == ERROR_SUCCESS
        && String::from_utf16(&registered_name[..length as usize])
            .is_ok_and(|registered| registered.trim().eq_ignore_ascii_case(name))
}

fn vendor_command(command: &str) -> Option<(PathBuf, Vec<String>)> {
    let command = command.trim();
    if command.contains(['\0', '\n', '\r']) {
        return None;
    }
    let (executable, arguments) = if let Some(rest) = command.strip_prefix('"') {
        let (path, args) = rest.split_once('"')?;
        if !args.is_empty() && !args.starts_with([' ', '\t']) {
            return None;
        }
        (path, args)
    } else {
        command.split_at(command.find([' ', '\t']).unwrap_or(command.len()))
    };
    let path = PathBuf::from(executable);
    if !absolute_drive_path(&path) || !uninstaller_filename(&path) {
        return None;
    }
    let arguments: Vec<_> = arguments
        .split_ascii_whitespace()
        .map(str::to_owned)
        .collect();
    if arguments.len() > 1
        || !arguments.iter().all(|arg| {
            matches!(
                arg.to_ascii_lowercase().as_str(),
                "/uninstall" | "--uninstall" | "/remove" | "--remove"
            )
        })
    {
        return None;
    }
    Some((path, arguments))
}

fn absolute_drive_path(path: &Path) -> bool {
    path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
        && path
            .as_os_str()
            .to_str()
            .is_some_and(|s| !s[2..].contains([':', '%', '"', '\0']))
        && !path
            .components()
            .any(|component| component == Component::ParentDir)
}

fn uninstaller_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|part| part.to_str()) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    if matches!(
        name.as_str(),
        "uninstall.exe" | "uninstaller.exe" | "uninst.exe"
    ) {
        return true;
    }
    if name == "helper.exe" {
        return path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|parent| parent.eq_ignore_ascii_case("uninstall"));
    }
    name.strip_prefix("unins")
        .and_then(|s| s.strip_suffix(".exe"))
        .is_some_and(|digits| digits.len() == 3 && digits.bytes().all(|b| b.is_ascii_digit()))
}

fn windows_directory(get: unsafe extern "system" fn(*mut u16, u32) -> u32) -> Option<PathBuf> {
    let mut buffer = [0u16; 1024];
    // SAFETY: buffer is writable for exactly the number of characters requested.
    let length = unsafe { get(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if length == 0 || length >= buffer.len() {
        return None;
    }
    String::from_utf16(&buffer[..length])
        .ok()
        .map(PathBuf::from)
}

fn fixed_drive(path: &Path) -> bool {
    if !absolute_drive_path(path) {
        return false;
    }
    let root: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .take(3)
        .chain(Some(0))
        .collect();
    // SAFETY: root is a terminated drive root such as C:\.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
}

fn normalized_local(path: &Path) -> Option<PathBuf> {
    if !fixed_drive(path) {
        return None;
    }
    let canonical = path.canonicalize().ok()?;
    // canonicalize resolves symlinks/junctions and returns the DOS path with a verbatim prefix.
    let canonical = canonical.to_str()?;
    let path = PathBuf::from(canonical.strip_prefix(r"\\?\").unwrap_or(canonical));
    fixed_drive(&path).then_some(path)
}

fn path_under(path: &Path, directory: &Path) -> bool {
    let mut path = path.components();
    directory.components().all(|component| {
        path.next().is_some_and(|other| {
            other
                .as_os_str()
                .eq_ignore_ascii_case(component.as_os_str())
        })
    })
}

fn validated_vendor_file(path: &Path, install_location: &str) -> Option<VendorFile> {
    let path = normalized_local(path)?;
    let windows_directory = normalized_local(&windows_directory(GetSystemWindowsDirectoryW)?)?;
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() || !uninstaller_filename(&path) || path_under(&path, &windows_directory)
    {
        return None;
    }
    // A drive root cannot identify an application's installation directory.
    path.parent()?.parent()?;
    // When the installer recorded an install folder, require the uninstaller to belong to it.
    let location = Path::new(install_location.trim().trim_matches('"'));
    if !install_location.trim().is_empty()
        && (!absolute_drive_path(location) || !path_under(&path, &normalized_local(location)?))
    {
        return None;
    }
    Some(VendorFile {
        path,
        size: metadata.file_size(),
        creation_time: metadata.creation_time(),
        last_write_time: metadata.last_write_time(),
    })
}

struct RuntimeApartment;

impl RuntimeApartment {
    fn initialize() -> windows::core::Result<Self> {
        // SAFETY: the worker enters and exits the WinRT apartment on the same thread.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}

impl Drop for RuntimeApartment {
    fn drop(&mut self) {
        // SAFETY: this guard exists only after a successful RoInitialize on this thread.
        unsafe { RoUninitialize() };
    }
}

fn package_app(
    package: &Package,
    include_icon: bool,
) -> windows::core::Result<Option<(InstalledApp, Option<IconSource>)>> {
    if package.IsFramework()?
        || package.IsResourcePackage()?
        || package.IsOptional()?
        || package.SignatureKind()? == PackageSignatureKind::System
    {
        return Ok(None);
    }
    let entries = package
        .GetAppListEntries()
        .or_else(|_| package.GetAppListEntriesAsync()?.join())?;
    if entries.Size()? == 0 {
        return Ok(None);
    }
    let id = package.Id()?;
    let identity_name = id.Name()?.to_string_lossy();
    if identity_name.eq_ignore_ascii_case("Microsoft.WindowsStore") {
        return Ok(None);
    }
    let display = package
        .DisplayName()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let version = id.Version()?;
    let full_name = id.FullName()?.to_string_lossy();
    let icon = if include_icon {
        entries
            .GetAt(0)
            .and_then(|entry| entry.AppUserModelId())
            .ok()
            .map(|app_id| IconSource::package(&full_name, app_id.to_string_lossy()))
    } else {
        None
    };
    let (action, review) = package_action(
        package
            .Status()
            .and_then(|status| status.VerifyIsOK())
            .unwrap_or(false),
    );
    Ok(Some((
        InstalledApp {
            id: format!("msix:{full_name}"),
            name: if display.trim().is_empty() {
                identity_name
            } else {
                display
            },
            version: format!(
                "{}.{}.{}.{}",
                version.Major, version.Minor, version.Build, version.Revision
            ),
            publisher: package
                .PublisherDisplayName()
                .map(|name| name.to_string_lossy())
                .unwrap_or_default(),
            source: "Microsoft Store / MSIX".to_owned(),
            scope: Scope::User.label().to_owned(),
            size_bytes: None,
            action,
            review: review.to_owned(),
        },
        icon,
    )))
}

fn package_action(healthy: bool) -> (ActionKind, &'static str) {
    if healthy {
        (
            ActionKind::Uninstall,
            "Windows will uninstall this app for your account. This can remove the app's local data.",
        )
    } else {
        (
            ActionKind::Manage,
            "Open this app in Windows Settings to review its available options.",
        )
    }
}

fn collect_packages(list: &mut Inventory) -> windows::core::Result<()> {
    let _apartment = RuntimeApartment::initialize()?;
    let manager = PackageManager::new()?;
    // An empty SID selects the current Windows user.
    let packages = manager
        .FindPackagesByUserSecurityIdWithPackageTypes(&HSTRING::new(), PackageTypes::Main)?;
    let cursor = packages.First()?;
    let mut skipped = false;
    while cursor.HasCurrent()? {
        match package_app(&cursor.Current()?, true) {
            Ok(Some((app, icon))) => {
                if let Some(icon) = icon {
                    list.icons.insert(app.id.clone(), icon);
                }
                list.apps.push(app);
            }
            Ok(None) => {}
            Err(_) => skipped = true,
        }
        cursor.MoveNext()?;
    }
    if skipped {
        list.warnings
            .push("Some Microsoft Store or MSIX application details were unavailable.".to_owned());
    }
    Ok(())
}

fn collect_registry(list: &mut Inventory) {
    let mut seen = HashSet::new();
    let mut partial = false;
    for scope in [Scope::Machine, Scope::User] {
        for (view, view_id) in REGISTRY_VIEWS {
            let root = match RegistryKey::open(scope.key(), UNINSTALL_KEY, view) {
                Ok(root) => root,
                Err(error) => {
                    if !matches!(
                        error.raw_os_error().map(|value| value as u32),
                        Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
                    ) {
                        partial = true;
                    }
                    continue;
                }
            };
            for entry in root.entries() {
                let subkey = match entry {
                    Ok(subkey) => subkey,
                    Err(_) => {
                        partial = true;
                        break;
                    }
                };
                let key = match RegistryKey::open(root.0, &subkey, view) {
                    Ok(key) => key,
                    Err(_) => {
                        partial = true;
                        continue;
                    }
                };
                if let Some(registration) = Registration::read(&key, &subkey)
                    && seen.insert((
                        scope.id(),
                        subkey.to_lowercase(),
                        registration.fingerprint(),
                    ))
                {
                    let plan = registration.plan(&subkey, scope);
                    let app = registration.app(&subkey, scope, view_id, &plan);
                    let icon = IconSource::desktop(
                        key.string("DisplayIcon"),
                        &registration.install_location,
                        &registration.command,
                        &registration.name,
                        registration.msi.then_some(subkey.as_str()),
                        scope,
                    );
                    list.icons.insert(app.id.clone(), icon);
                    list.apps.push(app);
                }
            }
        }
    }
    if partial {
        list.warnings
            .push("Some Windows desktop application registrations could not be read.".to_owned());
    }
}

pub(super) fn inventory() -> Result<Inventory, String> {
    let mut list = Inventory::default();
    collect_registry(&mut list);
    if let Err(error) = collect_packages(&mut list) {
        list.warnings.push(format!(
            "Could not finish listing Microsoft Store and MSIX apps — {error}"
        ));
    }
    Ok(list)
}

fn open_settings(app: &InstalledApp) -> Result<Outcome, String> {
    show_settings(SETTINGS_URI)?;
    Ok(Outcome::Launched(format!(
        "Opened Installed apps in Windows Settings. Find {} to continue.",
        app.name
    )))
}

fn package_settings_uri(family: &HSTRING) -> Option<String> {
    let family = family.to_string_lossy();
    let (name, publisher) = family.split_once('_')?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
        || publisher.len() != 13
        || !publisher.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(format!("ms-settings:appsfeatures-app?{family}"))
}

fn package_removal(manager: &PackageManager, full_name: &HSTRING) -> windows::core::Result<()> {
    let result = manager.RemovePackageAsync(full_name)?.join()?;
    let extended = result.ExtendedErrorCode()?;
    if extended.is_err() {
        let detail = result
            .ErrorText()
            .map(|message| message.to_string_lossy())
            .unwrap_or_default();
        return Err(windows::core::Error::new(extended, detail));
    }
    Ok(())
}

fn uninstall_package(app: &InstalledApp, full_name: &str) -> Result<Outcome, String> {
    let apartment = RuntimeApartment::initialize().map_err(|error| error.to_string())?;
    let manager = PackageManager::new().map_err(|error| error.to_string())?;
    let user = HSTRING::new();
    let full_name = HSTRING::from(full_name);
    let package = manager
        .FindPackageByUserSecurityIdPackageFullName(&user, &full_name)
        .map_err(|_| STALE.to_owned())?;
    if package_app(&package, false)
        .ok()
        .flatten()
        .map(|(current, _)| current)
        .as_ref()
        != Some(app)
    {
        return Err(STALE.to_owned());
    }
    let family = package
        .Id()
        .and_then(|id| id.FamilyName())
        .map_err(|error| error.to_string())?;
    let reason = match app.action {
        ActionKind::Uninstall => match package_removal(&manager, &full_name) {
            Ok(()) => {
                let still_installed = manager
                    .FindPackagesByUserSecurityIdPackageFamilyNameWithPackageTypes(
                        &user, &family, PackageTypes::Main,
                    )
                    .and_then(|packages| packages.First()?.HasCurrent())
                    .map_err(|error| format!("Windows reported removing {}. Could not verify its current installation state — {error}", app.name))?;
                if still_installed {
                    return Err(format!(
                        "Windows still lists {} for your account. Refresh the list to check its current version.",
                        app.name
                    ));
                }
                return Ok(Outcome::Removed(format!(
                    "Windows removed {} for your account.",
                    app.name
                )));
            }
            Err(error) if matches!(error.code().0 as u32, 0x80004004 | 0x800704C7) => {
                return Ok(Outcome::Cancelled(format!(
                    "Uninstall of {} was cancelled.",
                    app.name
                )));
            }
            Err(error) => Some(format!(
                "Windows could not uninstall {} — {error}.",
                app.name
            )),
        },
        ActionKind::Manage => None,
        ActionKind::Unavailable => return Err(STALE.to_owned()),
    };
    // Release WinRT before opening Settings on an STA.
    drop(package);
    drop(manager);
    drop(apartment);
    let uri = package_settings_uri(&family);
    let settings = if let Some(uri) = uri
        && show_settings(&uri).is_ok()
    {
        Ok(Outcome::Launched(format!(
            "Opened Windows Settings for {}.",
            app.name
        )))
    } else {
        open_settings(app)
    };
    match (reason, settings) {
        (Some(reason), Ok(Outcome::Launched(message))) => {
            Ok(Outcome::Launched(format!("{reason} {message}")))
        }
        (Some(reason), Err(error)) => Err(format!("{reason} {error}")),
        (_, settings) => settings,
    }
}

fn run_plan(plan: Plan, app: &InstalledApp) -> Result<Outcome, String> {
    match plan {
        Plan::Unavailable => {
            Err("Windows did not register a Remove option for this app.".to_owned())
        }
        Plan::Settings => open_settings(app),
        Plan::Msi(product) => {
            let system = windows_directory(GetSystemDirectoryW)
                .ok_or_else(|| "Could not locate Windows Installer.".to_owned())?;
            let status = Command::new(system.join("msiexec.exe"))
                .current_dir(&system)
                .args(msi_arguments(&product))
                .status();
            match status.map(|value| value.code().map(|code| code as u32)) {
                Ok(Some(ERROR_SUCCESS)) => Ok(Outcome::Removed(format!(
                    "Windows Installer removed {}.",
                    app.name
                ))),
                Ok(Some(ERROR_SUCCESS_REBOOT_REQUIRED)) => Ok(Outcome::Removed(format!(
                    "Windows Installer removed {}. A restart is required to finish.",
                    app.name
                ))),
                Ok(Some(ERROR_INSTALL_USEREXIT | ERROR_CANCELLED)) => Ok(Outcome::Cancelled(
                    format!("Uninstall of {} was cancelled.", app.name),
                )),
                Ok(code) => Err(format!(
                    "Windows Installer did not remove {} (exit {}).",
                    app.name,
                    code.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
                )),
                Err(error) if error.raw_os_error() == Some(ERROR_CANCELLED as i32) => Ok(
                    Outcome::Cancelled(format!("Uninstall of {} was cancelled.", app.name)),
                ),
                Err(_) => open_settings(app),
            }
        }
        Plan::Vendor(file, arguments) => {
            let parent = file.path.parent().ok_or_else(|| STALE.to_owned())?;
            match Command::new(&file.path)
                .current_dir(parent)
                .args(arguments)
                .spawn()
            {
                Ok(_) => Ok(Outcome::Launched(format!(
                    "Opened the uninstaller for {}. Refresh the list when it finishes.",
                    app.name
                ))),
                Err(error) if error.raw_os_error() == Some(ERROR_CANCELLED as i32) => Ok(
                    Outcome::Cancelled(format!("Uninstall of {} was cancelled.", app.name)),
                ),
                Err(_) => open_settings(app),
            }
        }
    }
}

pub(super) fn uninstall(app: &InstalledApp) -> Result<Outcome, String> {
    if let Some(full_name) = app.id.strip_prefix("msix:") {
        return uninstall_package(app, full_name);
    }

    let mut parts = app.id.splitn(5, ':');
    let (Some("arp"), Some(scope), Some(view), Some(_), Some(subkey)) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(STALE.to_owned());
    };
    let scope = match scope {
        "machine" => Scope::Machine,
        "user" => Scope::User,
        _ => return Err(STALE.to_owned()),
    };
    let &(view, view_id) = REGISTRY_VIEWS
        .iter()
        .find(|(_, id)| *id == view)
        .ok_or_else(|| STALE.to_owned())?;
    if subkey.is_empty() || subkey.contains(['\\', '\0']) {
        return Err(STALE.to_owned());
    }
    let root = RegistryKey::open(scope.key(), UNINSTALL_KEY, view).map_err(|_| STALE.to_owned())?;
    let key = RegistryKey::open(root.0, subkey, view).map_err(|_| STALE.to_owned())?;
    let registration = Registration::read(&key, subkey).ok_or_else(|| STALE.to_owned())?;
    let plan = registration.plan(subkey, scope);
    if &registration.app(subkey, scope, view_id, &plan) != app {
        return Err(STALE.to_owned());
    }
    run_plan(plan, app)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_vendor_plan_preserves_spaces_and_has_only_the_removal_argument() {
        let (path, args) =
            vendor_command(r#""C:\Program Files\Example App\unins000.exe" /uninstall"#).unwrap();
        assert_eq!(
            path,
            Path::new(r"C:\Program Files\Example App\unins000.exe")
        );
        assert_eq!(args, ["/uninstall"]);
        assert!(vendor_command(r"C:\Example\uninstall.exe").is_some());
        assert!(vendor_command(r#""C:\Program Files\Example\uninstall\helper.exe""#).is_some());
    }

    #[test]
    fn unknown_or_noninteractive_commands_go_to_settings() {
        for command in [
            r"C:\Program Files\Example\uninst.exe",
            r"uninstall.exe",
            r"C:uninstall.exe",
            r"\\server\share\uninstall.exe",
            r"C:\apps\..\uninstall.exe",
            r"C:\apps\uninstall.exe:other",
            r"%LOCALAPPDATA%\apps\uninstall.exe",
            r"C:\apps\uninst.cmd",
            r"C:\Windows\System32\cmd.exe /c C:\apps\uninst.exe",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe -File C:\apps\remove.ps1",
            r"C:\Windows\System32\rundll32.exe setupapi.dll,InstallHinfSection",
            r#"C:\apps\uninst.exe /uninstall & "C:\another.exe""#,
            r"C:\apps\uninst.exe /S",
            r"C:\apps\uninst.exe /quiet",
            r#"C:\apps\uninst.exe --target "C:\other app""#,
            r#""C:\apps\uninst.exe"/uninstall"#,
        ] {
            assert!(vendor_command(command).is_none(), "{command}");
        }
    }

    #[test]
    fn msi_dry_run_uses_only_validated_product_identity_and_interactive_flags() {
        let product = "{000C1109-0000-0000-C000-000000000046}";
        assert!(valid_product_code(product));
        assert!(!valid_product_code(&format!("{product} /quiet")));
        assert!(!valid_product_code(
            "{000C1109_0000-0000-C000-000000000046}"
        ));
        assert_eq!(msi_arguments(product), ["/x", product, "/norestart"]);
    }

    #[test]
    fn app_identity_tracks_the_registration_and_resolved_vendor_file() {
        let subkey = "Example:User";
        let mut registration = Registration {
            name: "Example".to_owned(),
            version: "1.0".to_owned(),
            publisher: "Example Publisher".to_owned(),
            command: r"C:\Example\uninstall.exe".to_owned(),
            install_location: r"C:\Example".to_owned(),
            size_kib: Some(12),
            msi: false,
            no_remove: false,
        };
        let mut file = VendorFile {
            path: PathBuf::from(r"C:\Example\uninstall.exe"),
            size: 10,
            creation_time: 11,
            last_write_time: 12,
        };
        let reviewed = registration.app(
            subkey,
            Scope::User,
            "64",
            &Plan::Vendor(file.clone(), Vec::new()),
        );
        file.last_write_time += 1;
        let updated_plan = Plan::Vendor(file, Vec::new());
        let replaced = registration.app(subkey, Scope::User, "64", &updated_plan);
        assert_ne!(reviewed.id, replaced.id);
        registration.command.push_str(" /uninstall");
        let changed = registration.app(subkey, Scope::User, "64", &updated_plan);
        assert_ne!(replaced.id, changed.id);
    }

    #[test]
    fn packaged_apps_use_current_user_uninstall_or_the_official_settings_page() {
        assert_eq!(package_action(true).0, ActionKind::Uninstall);
        assert!(package_action(true).1.contains("local data"));
        assert_eq!(package_action(false).0, ActionKind::Manage);
        assert_eq!(
            package_settings_uri(&HSTRING::from("Example.App_8wekyb3d8bbwe")).as_deref(),
            Some("ms-settings:appsfeatures-app?Example.App_8wekyb3d8bbwe")
        );
        assert!(
            package_settings_uri(&HSTRING::from("other?Target=Example.App_8wekyb3d8bbwe"))
                .is_none()
        );
    }

    #[test]
    fn classic_update_and_dependency_filters_leave_tools_and_apps() {
        assert!(is_update("KB5042881", ""));
        assert!(is_update("vendor-update", "Security Update"));
        assert!(!is_update("KBUtilities", ""));
        assert!(is_runtime(
            "Microsoft Visual C++ 2015 Redistributable (x64)",
            "Microsoft Corporation"
        ));
        assert!(!is_runtime(
            "Microsoft Visual C++ Build Tools",
            "Microsoft Corporation"
        ));
    }
}
