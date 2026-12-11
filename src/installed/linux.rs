use super::{ActionKind, InstalledApp, Inventory, Outcome, PendingStatus};
use serde_json::Value;
use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

mod icons;
mod packages;
pub(crate) use icons::{IconSource, load_icon};

const FLATPAK: &str = "/usr/bin/flatpak";
const SNAP_SOCKET: &str = "/run/snapd.socket";
const FLATPAK_COLUMNS: &str = "--columns=installation,ref:full,active,name,version,size";
const SOURCE_DESKTOP: &str = "Desktop entry";
const SOURCE_FLATPAK: &str = "Flatpak";
const SOURCE_SNAP: &str = "Snap";

pub(super) fn inventory() -> Result<Inventory, String> {
    let mut list = Inventory::default();
    let mut icons = icons::Lookup::new();
    if Path::new(FLATPAK).is_file() {
        match flatpak_apps() {
            Ok(apps) => {
                for app in apps {
                    if let Some((installation, reference)) = app.id.split_once(':')
                        && let Some((reference, _)) = reference.split_once(':')
                        && let Some((_, name)) = flatpak_ref(reference)
                        && let Some(icon) = icons.flatpak(installation, name)
                    {
                        list.icons.insert(app.id.clone(), icon);
                    }
                    list.apps.push(app);
                }
            }
            Err(error) => list.warnings.push(error),
        }
    }
    if fs::metadata(SNAP_SOCKET).is_ok_and(|metadata| metadata.file_type().is_socket()) {
        match snap_apps() {
            Ok(apps) => {
                for SnapApp {
                    row: app,
                    desktop_files,
                } in apps
                {
                    if let Some((name, revision)) = app.id.split_once(':')
                        && let Some(icon) = icons.snap(name, revision, &desktop_files)
                    {
                        list.icons.insert(app.id.clone(), icon);
                    }
                    list.apps.push(app);
                }
            }
            Err(error) => list.warnings.push(error),
        }
    }
    for DesktopApp { row: app, icon, .. } in desktop_apps() {
        if let Some(icon) = icon.and_then(|value| icons.resolve(&value)) {
            list.icons.insert(app.id.clone(), icon);
        }
        list.apps.push(app);
    }
    Ok(list)
}

pub(super) fn uninstall(app: &InstalledApp) -> Result<Outcome, String> {
    match (app.source.as_str(), app.action) {
        (SOURCE_FLATPAK, ActionKind::Uninstall) => uninstall_flatpak(app),
        (SOURCE_SNAP, ActionKind::Uninstall) => uninstall_snap(app),
        (source, ActionKind::Uninstall) if packages::Manager::from_source(source).is_some() => {
            let current = desktop_apps()
                .into_iter()
                .find(|current| current.row == *app)
                .ok_or("The desktop app or its owning package changed. Refresh Apps and review it again.")?;
            let package = current
                .package
                .ok_or("The desktop app has no supported package owner.")?;
            packages::uninstall(app, &package, &current.path)
        }
        _ => Err("This app has no supported removal action.".into()),
    }
}

pub(super) fn check_pending(
    app: &InstalledApp,
    operation: Option<&str>,
) -> Result<PendingStatus, String> {
    if app.source != SOURCE_SNAP || app.action != ActionKind::Uninstall {
        return Err("This app has no pending Linux removal to check.".into());
    }
    let package = snap_package(app)?;
    let change = operation
        .filter(|id| valid_change_id(id))
        .ok_or("The Snap removal has no valid change ID.")?;
    check_snap_change(package, change, |path| snap_request(path, false))
}

fn valid_change_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|byte| byte.is_ascii_digit())
}

fn check_snap_change(
    package: &str,
    id: &str,
    mut request: impl FnMut(&str) -> Result<Value, String>,
) -> Result<PendingStatus, String> {
    let response = request(&format!("/v2/changes/{id}"))?;
    let change = &response["result"];
    if response["type"] != "sync" || response["status-code"] != 200 {
        if response["type"] == "error" && response["status-code"] == 404 {
            return if snap_removed(package, &request(&format!("/v2/snaps/{package}"))?)? {
                Ok(PendingStatus::Removed)
            } else {
                Ok(PendingStatus::Failed(format!(
                    "Snap no longer has change {id} and {package} is still installed."
                )))
            };
        }
        return Err(nonempty(&change["message"])
            .unwrap_or("Snap could not report the change.")
            .into());
    }
    if change["id"] != id
        || change["kind"] != "remove-snap"
        || change["data"].get("snap-names").is_some_and(|names| {
            !names
                .as_array()
                .is_some_and(|names| names.len() == 1 && names[0] == package)
        })
    {
        return Err("Snap returned a different change than the requested removal.".into());
    }
    match (change["ready"].as_bool(), change["status"].as_str()) {
        (Some(false), Some(_)) => Ok(PendingStatus::Waiting),
        (Some(true), Some("Done")) => {
            if snap_removed(package, &request(&format!("/v2/snaps/{package}"))?)? {
                Ok(PendingStatus::Removed)
            } else {
                Ok(PendingStatus::Failed(format!(
                    "Snap completed change {id}, but {package} is still installed."
                )))
            }
        }
        (Some(true), Some(_)) => Ok(PendingStatus::Failed(
            nonempty(&change["err"])
                .unwrap_or("Snap could not finish removal.")
                .into(),
        )),
        _ => Err("Snap returned an incomplete change status.".into()),
    }
}

fn flatpak_apps() -> Result<Vec<InstalledApp>, String> {
    let mut output = flatpak_list(true)?;
    if !output.status.success() && String::from_utf8_lossy(&output.stderr).contains("--bytes") {
        output = flatpak_list(false)?;
    }
    if !output.status.success() {
        return Err(command_error("Flatpak could not list apps", &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(flatpak_row)
        .collect())
}

fn flatpak_list(exact_bytes: bool) -> Result<Output, String> {
    let mut command = Command::new(FLATPAK);
    command
        .env("LC_ALL", "C.UTF-8")
        .args(["list", "--app", FLATPAK_COLUMNS]);
    if exact_bytes {
        command.arg("--bytes");
    }
    command
        .output()
        .map_err(|error| format!("Could not start Flatpak: {error}"))
}

fn flatpak_row(line: &str) -> Option<InstalledApp> {
    let mut fields = line.split('\t');
    let installation = fields.next()?;
    let flag = flatpak_installation_flag(installation)?;
    let (reference, name_id) = flatpak_ref(fields.next()?)?;
    let commit = fields.next()?;
    if commit.len() < 12 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let name = fields.next()?.trim();
    let version = fields.next()?.trim();
    let size = fields.next()?.trim();
    if fields.next().is_some() {
        return None;
    }
    Some(InstalledApp {
        id: format!("{installation}:{reference}:{commit}"),
        name: if name.is_empty() { name_id } else { name }.into(),
        version: version.into(),
        publisher: String::new(),
        source: SOURCE_FLATPAK.into(),
        scope: match flag.as_str() {
            "--user" => "Current user".into(),
            "--system" => "System".into(),
            _ => installation.into(),
        },
        size_bytes: flatpak_size(size),
        action: ActionKind::Uninstall,
        review: format!(
            "Flatpak will uninstall {reference} from {installation} and keep its app data."
        ),
    })
}

fn flatpak_installation_flag(installation: &str) -> Option<String> {
    match installation {
        "user" => Some("--user".into()),
        "system" => Some("--system".into()),
        other => {
            let name = other.strip_prefix("system (")?.strip_suffix(')')?;
            if !valid_ref_component(name) || name == "default" || name == "user" {
                return None;
            }
            Some(format!("--installation={name}"))
        }
    }
}

fn valid_ref_component(component: &str) -> bool {
    component.len() <= 255
        && component
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && component
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

fn flatpak_ref(partial: &str) -> Option<(String, &str)> {
    let partial = partial.strip_prefix("app/").unwrap_or(partial);
    let mut parts = partial.split('/');
    let app = parts.next()?;
    let arch = parts.next()?;
    let branch = parts.next()?;
    if parts.next().is_some()
        || app.split('.').count() < 3
        || !app.split('.').all(valid_ref_component)
        || !valid_ref_component(arch)
        || !valid_ref_component(branch)
    {
        return None;
    }
    Some((format!("app/{partial}"), app))
}

fn flatpak_size(size: &str) -> Option<u64> {
    if let Ok(bytes) = size.parse() {
        return Some(bytes);
    }
    let (number, unit) = size.split_once(char::is_whitespace)?;
    let number: f64 = number.parse().ok()?;
    let multiplier = match unit.trim() {
        "bytes" | "byte" | "B" => 1.0,
        "kB" => 1_000.0,
        "MB" => 1_000_000.0,
        "GB" => 1_000_000_000.0,
        "TB" => 1_000_000_000_000.0,
        _ => return None,
    };
    let bytes = number * multiplier;
    (bytes.is_finite() && bytes >= 0.0 && bytes < u64::MAX as f64).then(|| bytes.round() as u64)
}

fn uninstall_flatpak(app: &InstalledApp) -> Result<Outcome, String> {
    let current = flatpak_apps()?;
    if !current.iter().any(|entry| entry.id == app.id) {
        return Err("The Flatpak installation changed. Refresh Apps and review it again.".into());
    }
    let (installation, key) = app
        .id
        .split_once(':')
        .ok_or("Invalid Flatpak installation.")?;
    let (reference, _) = key.split_once(':').ok_or("Invalid Flatpak ref.")?;
    let flag = flatpak_installation_flag(installation).ok_or("Invalid Flatpak installation.")?;
    let (reference, _) = flatpak_ref(reference).ok_or("Invalid Flatpak ref.")?;
    let output = Command::new(FLATPAK)
        .args([
            "uninstall",
            &flag,
            "--app",
            "--no-related",
            "--assumeyes",
            "--",
            &reference,
        ])
        .output()
        .map_err(|error| format!("Could not start Flatpak: {error}"))?;
    if !output.status.success() {
        return Err(command_error(
            "Flatpak could not uninstall the app",
            &output,
        ));
    }
    Ok(Outcome::Removed(format!(
        "Flatpak uninstalled {}.",
        app.name
    )))
}

struct SnapApp {
    row: InstalledApp,
    desktop_files: Vec<PathBuf>,
}

fn snap_apps() -> Result<Vec<SnapApp>, String> {
    let response = snap_request("/v2/snaps", false)?;
    let snaps = response["result"]
        .as_array()
        .ok_or("Snap did not return an app list.")?;
    Ok(snaps
        .iter()
        .filter_map(|snap| {
            let app = snap_row(snap)?;
            let desktop_files = snap["apps"]
                .as_array()?
                .iter()
                .filter_map(snap_desktop_path)
                .map(Path::to_path_buf)
                .collect();
            Some(SnapApp {
                row: app,
                desktop_files,
            })
        })
        .collect())
}

fn snap_row(snap: &Value) -> Option<InstalledApp> {
    if snap["type"].as_str()? != "app"
        || !matches!(snap["status"].as_str()?, "active" | "installed")
    {
        return None;
    }
    let package = snap["name"].as_str()?;
    let revision = snap["revision"].as_str()?;
    if !snap_name_is_valid(package)
        || !valid_ref_component(revision)
        || !snap["apps"]
            .as_array()?
            .iter()
            .any(|entry| snap_desktop_path(entry).is_some())
    {
        return None;
    }
    Some(InstalledApp {
        id: format!("{package}:{revision}"),
        name: nonempty(&snap["title"]).unwrap_or(package).into(),
        version: nonempty(&snap["version"]).unwrap_or_default().into(),
        publisher: nonempty(&snap["publisher"]["display-name"])
            .unwrap_or_default()
            .into(),
        source: SOURCE_SNAP.into(),
        scope: "System".into(),
        size_bytes: snap["installed-size"].as_u64(),
        action: ActionKind::Uninstall,
        review: format!(
            "Snap will remove {package}, including its revisions and Snap data. Snap normally keeps a temporary snapshot."
        ),
    })
}

fn snap_desktop_path(entry: &Value) -> Option<&Path> {
    let path = Path::new(entry["desktop-file"].as_str()?);
    (entry["daemon"].as_str().is_none_or(str::is_empty)
        && path.is_absolute()
        && path.extension().is_some_and(|ext| ext == "desktop"))
    .then_some(path)
}

fn nonempty(value: &Value) -> Option<&str> {
    let value = value.as_str()?.trim();
    (!value.is_empty()).then_some(value)
}

fn snap_name_is_valid(name: &str) -> bool {
    let (base, instance) = name.split_once('_').unwrap_or((name, ""));
    !base.is_empty()
        && base.len() <= 40
        && base
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && base.bytes().any(|byte| byte.is_ascii_lowercase())
        && !base.starts_with('-')
        && !base.ends_with('-')
        && !base.contains("--")
        && (!name.contains('_') || !instance.is_empty())
        && instance.len() <= 10
        && instance
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

fn snap_request(endpoint: &str, remove: bool) -> Result<Value, String> {
    let stream = UnixStream::connect(SNAP_SOCKET)
        .map_err(|error| format!("Could not connect to Snap: {error}"))?;
    let timeout = Duration::from_secs(if remove { 120 } else { 8 });
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|_| stream.set_write_timeout(Some(timeout)))
        .map_err(|error| format!("Could not configure the Snap connection: {error}"))?;
    snap_exchange(stream, endpoint, remove)
}

fn snap_exchange(mut stream: UnixStream, endpoint: &str, remove: bool) -> Result<Value, String> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    const BODY: &str = r#"{"action":"remove"}"#;
    // HTTP/1.0 uses a connection-delimited response without chunk encoding.
    // The local socket lets snapd authenticate this process via peer credentials.
    let request = if remove {
        format!(
            "POST {endpoint} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\nX-Allow-Interaction: true\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{BODY}",
            BODY.len()
        )
    } else {
        format!("GET {endpoint} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    };
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("Could not send the Snap request: {error}"))?;
    let mut response = Vec::new();
    stream
        .take(LIMIT + 1)
        .read_to_end(&mut response)
        .map_err(|error| format!("Could not read the Snap response: {error}"))?;
    if response.len() as u64 > LIMIT {
        return Err("Snap returned a response that was too large.".into());
    }
    let body = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .filter(|_| response.starts_with(b"HTTP/1."))
        .map(|index| &response[index + 4..])
        .ok_or("Snap returned an invalid HTTP response.")?;
    serde_json::from_slice(body)
        .map_err(|error| format!("Snap returned an invalid response: {error}"))
}

fn uninstall_snap(app: &InstalledApp) -> Result<Outcome, String> {
    let current = snap_apps()?;
    if !current.iter().any(|entry| entry.row.id == app.id) {
        return Err("The Snap installation changed. Refresh Apps and review it again.".into());
    }
    let package = snap_package(app)?;
    let response = snap_request(&format!("/v2/snaps/{package}"), true)?;
    if response["type"].as_str() != Some("async") {
        let error =
            nonempty(&response["result"]["message"]).unwrap_or("Snap did not authorize removal.");
        if response["result"]["kind"].as_str() == Some("auth-cancelled") {
            return Ok(Outcome::Cancelled(error.into()));
        }
        return Err(error.into());
    }
    let change = response["change"]
        .as_str()
        .filter(|id| valid_change_id(id))
        .ok_or("Snap accepted removal but did not return a change ID.")?;
    let end = Instant::now() + Duration::from_secs(180);
    while Instant::now() < end {
        match check_snap_change(package, change, |path| snap_request(path, false)) {
            Ok(PendingStatus::Removed) => {
                return Ok(Outcome::Removed(format!("Snap uninstalled {}.", app.name)));
            }
            Ok(PendingStatus::Failed(error)) => return Err(error),
            Ok(PendingStatus::Waiting) | Err(_) => {}
        }
        thread::sleep(Duration::from_secs(1));
    }
    Ok(Outcome::Launched {
        message: format!(
            "Snap is processing removal of {} (change {change}).",
            app.name
        ),
        operation: Some(change.into()),
    })
}

fn snap_package(app: &InstalledApp) -> Result<&str, String> {
    let (package, revision) = app.id.split_once(':').ok_or("Invalid Snap package.")?;
    if snap_name_is_valid(package) && valid_ref_component(revision) {
        Ok(package)
    } else {
        Err("Invalid Snap package.".into())
    }
}

fn snap_removed(package: &str, response: &Value) -> Result<bool, String> {
    let result = &response["result"];
    match (response["type"].as_str(), response["status-code"].as_u64()) {
        (Some("sync"), Some(200)) if result["name"].as_str() == Some(package) => Ok(false),
        (Some("error"), Some(404))
            if result["kind"].as_str() == Some("snap-not-found")
                && result["value"]
                    .as_str()
                    .is_none_or(|value| value == package) =>
        {
            Ok(true)
        }
        _ => Err(nonempty(&result["message"])
            .unwrap_or("Snap did not confirm the package's current status.")
            .into()),
    }
}

fn xdg_data_roots() -> (Option<PathBuf>, Vec<PathBuf>) {
    let home_data = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(".local/share")));
    let system_data = env::var_os("XDG_DATA_DIRS")
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let system_dirs = env::split_paths(&system_data)
        .filter(|path| path.is_absolute())
        .collect();
    (home_data, system_dirs)
}

struct DesktopApp {
    row: InstalledApp,
    package: Option<packages::Package>,
    icon: Option<String>,
    path: PathBuf,
}

fn desktop_apps() -> Vec<DesktopApp> {
    let (home_data, system_dirs) = xdg_data_roots();
    let mut entries = Vec::new();
    let system_launchers = desktop_registrations(
        home_data,
        system_dirs,
        Path::new(packages::APPLICATIONS),
        |id, path, entry, user| entries.push((id, path.to_path_buf(), entry, user)),
    );
    let (mut owners, launcher_counts) =
        packages::owners(system_launchers.iter().map(PathBuf::as_path));
    let authorization_available = packages::authorization_available();
    entries
        .into_iter()
        .map(|(id, path, entry, user)| {
            let package = (!user).then(|| owners.remove(&path)).flatten();
            let mut app = InstalledApp {
                id: format!("desktop:{id}"),
                name: entry.name,
                version: String::new(),
                publisher: String::new(),
                source: SOURCE_DESKTOP.into(),
                scope: if user { "Current user" } else { "System" }.into(),
                size_bytes: None,
                action: ActionKind::Unavailable,
                review: "No supported uninstaller was found for this desktop entry.".into(),
            };
            if let Some(package) = &package {
                package.describe(
                    &mut app,
                    launcher_counts[package],
                    authorization_available,
                    packages::is_safe_launcher(&path),
                );
            }
            DesktopApp {
                row: app,
                package,
                icon: entry.icon,
                path,
            }
        })
        .collect()
}

fn desktop_registrations(
    home_data: Option<PathBuf>,
    system_dirs: Vec<PathBuf>,
    native_dir: &Path,
    mut add: impl FnMut(String, &Path, DesktopEntry, bool),
) -> HashSet<PathBuf> {
    let mut seen = HashSet::new();
    let mut launchers = HashSet::new();
    let mut counted_native_dir = false;
    let mut nested_system_dir = false;
    for (root, user) in home_data
        .into_iter()
        .map(|path| (path, true))
        .chain(system_dirs.into_iter().map(|path| (path, false)))
    {
        if root.ends_with("flatpak/exports/share") || root == Path::new("/var/lib/snapd/desktop") {
            continue;
        }
        let dir = root.join("applications");
        let native = dir == native_dir;
        counted_native_dir |= native;
        nested_system_dir |= !user && dir.starts_with(native_dir);
        walk_desktop_entries(&dir, &dir, 0, &mut |id, path| {
            let entry = desktop_entry(path);
            // Count all visible sibling registrations, including shadowed rows
            // and names which cannot themselves be selected for native removal.
            if native && entry.is_some() {
                launchers.insert(path.to_owned());
            }
            if seen.insert(id.clone())
                && let Some(entry) = entry
            {
                add(id, path, entry, user);
            }
        });
    }
    if nested_system_dir && !counted_native_dir {
        walk_desktop_entries(native_dir, native_dir, 0, &mut |_, path| {
            if desktop_entry(path).is_some() {
                launchers.insert(path.to_owned());
            }
        });
    }
    launchers
}

fn walk_desktop_entries(
    root: &Path,
    dir: &Path,
    depth: usize,
    add: &mut impl FnMut(String, &Path),
) {
    if depth > 8 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for item in entries.flatten() {
        let Ok(kind) = item.file_type() else { continue };
        let path = item.path();
        if kind.is_dir() {
            walk_desktop_entries(root, &path, depth + 1, add);
        } else if (kind.is_file() || kind.is_symlink())
            && path.extension().is_some_and(|ext| ext == "desktop")
            && let Some(relative) = path.strip_prefix(root).ok().and_then(Path::to_str)
        {
            add(relative.replace('/', "-"), &path);
        }
    }
}

fn read_bounded(path: &Path, limit: u64) -> Option<Vec<u8>> {
    if !fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() <= limit) {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > limit {
        return None;
    }
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data).ok()?;
    (data.len() as u64 <= limit).then_some(data)
}

struct DesktopEntry {
    name: String,
    icon: Option<String>,
}

fn desktop_entry(path: &Path) -> Option<DesktopEntry> {
    parse_desktop_entry(
        &String::from_utf8(read_bounded(path, 128 * 1024)?).ok()?,
        false,
    )
}

fn parse_desktop_entry(data: &str, managed: bool) -> Option<DesktopEntry> {
    let mut name = None;
    let mut icon = None;
    let mut application = false;
    let mut launchable = false;
    let mut in_entry = false;
    for line in data.lines().map(str::trim) {
        if line.starts_with('[') {
            if in_entry {
                break;
            }
            in_entry = line == "[Desktop Entry]";
        } else if in_entry && let Some((key, value)) = line.split_once('=') {
            match key.trim() {
                "Name" if !value.trim().is_empty() => name = Some(value.trim().to_owned()),
                "Icon" if !value.trim().is_empty() => {
                    icon = icons::desktop_icon_value(value.trim())
                }
                "Type" => application = value.trim() == "Application",
                "Exec" if !value.trim().is_empty() => launchable = true,
                "DBusActivatable" if value.trim() == "true" => launchable = true,
                "Hidden" | "NoDisplay" if value.trim() == "true" => return None,
                "X-Flatpak" | "X-SnapInstanceName" if !managed => return None,
                _ => {}
            }
        }
    }
    if application && launchable {
        Some(DesktopEntry { name: name?, icon })
    } else {
        None
    }
}

fn command_error(context: &str, output: &Output) -> String {
    let error = String::from_utf8_lossy(&output.stderr);
    if error.trim().is_empty() {
        format!("{context} ({})", output.status)
    } else {
        format!("{context}: {}", error.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_launcher_counts_include_unicode_siblings_outside_an_xdg_override() {
        let token = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            env::temp_dir().join(format!("spacewiz-launchers-{}-{token}", std::process::id()));
        let native = root.join("share/applications");
        let nested = native.join("group");
        let user = root.join("user");
        let selected = nested.join("applications/viewer.desktop");
        let sibling = native.join("畫.desktop");
        let shadow = user.join("applications/畫.desktop");
        for path in [&selected, &sibling, &shadow] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                path,
                "[Desktop Entry]\nType=Application\nName=Viewer\nExec=viewer\n",
            )
            .unwrap();
        }
        for data in [nested, root.join("share")] {
            let mut shown = Vec::new();
            let counted =
                desktop_registrations(Some(user.clone()), vec![data], &native, |_, path, _, _| {
                    shown.push(path.to_owned())
                });
            assert_eq!(counted, HashSet::from([selected.clone(), sibling.clone()]));
            assert!(shown.contains(&selected));
            assert!(shown.contains(&shadow));
            assert!(!shown.contains(&sibling));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snap_pending_verifies_the_change_and_then_the_exact_package() {
        let change = json!({"type":"sync","status-code":200,"result":{
            "id":"53", "kind":"remove-snap", "data":{"snap-names":["photos"]},
            "ready":false, "status":"Doing"
        }});
        let check = |change: &Value, installed: bool| {
            check_snap_change("photos", "53", |path| match path {
                "/v2/changes/53" => Ok(change.clone()),
                "/v2/snaps/photos" if installed => Ok(json!({
                    "type":"sync", "status-code":200, "result":{"name":"photos","revision":"22"}
                })),
                "/v2/snaps/photos" => Ok(json!({
                    "type":"error","status-code":404,"result":{"kind":"snap-not-found","value":"photos"}
                })),
                _ => panic!("Unexpected Snap request {path}"),
            })
        };
        assert!(matches!(check(&change, false), Ok(PendingStatus::Waiting)));
        let mut done = change.clone();
        done["result"]["ready"] = json!(true);
        done["result"]["status"] = json!("Done");
        assert!(matches!(check(&done, false), Ok(PendingStatus::Removed)));
        assert!(matches!(check(&done, true), Ok(PendingStatus::Failed(_))));
        done["result"]["id"] = json!("54");
        assert!(check(&done, false).is_err());
        let mut error = change;
        error["result"]["ready"] = json!(true);
        error["result"]["status"] = json!("Error");
        error["result"]["err"] = json!("snapshot failed");
        assert!(
            matches!(check(&error, true), Ok(PendingStatus::Failed(message)) if message == "snapshot failed")
        );
        let expired = json!({"type":"error", "status-code":404});
        assert!(matches!(check(&expired, false), Ok(PendingStatus::Removed)));
        assert!(matches!(
            check(&expired, true),
            Ok(PendingStatus::Failed(_))
        ));
        assert!(check_snap_change("photos", "53", |_| Err("socket closed".into())).is_err());
    }

    #[test]
    fn snap_removal_requires_an_exact_not_found_response() {
        let package = "photos";
        assert_eq!(
            snap_removed(
                package,
                &json!({
                    "type": "error", "status-code": 404,
                    "result": {"kind": "snap-not-found", "value": "photos"},
                })
            ),
            Ok(true)
        );
        assert_eq!(
            snap_removed(
                package,
                &json!({
                    "type": "sync", "status-code": 200,
                    "result": {"name": "photos", "revision": "421"},
                })
            ),
            Ok(false)
        );
        for result in [
            json!({"kind": "snap-not-found", "value": "other"}),
            json!({"kind": "server-error"}),
            json!({}),
        ] {
            let reply = json!({"type": "error", "status-code": 404, "result": result});
            assert!(snap_removed(package, &reply).is_err());
        }
    }

    #[test]
    fn flatpak_rows_keep_exact_scope_ref_and_revision() {
        let row = flatpak_row(
            "system (extra)\torg.example.Draw/x86_64/stable\t123456abcdef\tDraw\t2.1\t241782",
        )
        .unwrap();
        assert_eq!(
            row.id,
            "system (extra):app/org.example.Draw/x86_64/stable:123456abcdef"
        );
        assert_eq!(row.size_bytes, Some(241782));
        assert_eq!(
            flatpak_installation_flag("system (extra)").as_deref(),
            Some("--installation=extra")
        );
        assert!(flatpak_ref("runtime/org.example.Draw/x86_64/stable").is_none());
        assert!(flatpak_ref("org.example.Draw/x86_64/--all").is_none());
        assert!(flatpak_installation_flag("system (--system)").is_none());
    }

    #[test]
    fn snap_rows_exclude_platform_and_service_packages() {
        let mut snap = json!({
            "type": "app", "status": "active", "name": "photo-app_user1", "revision": "421",
            "title": "Photos", "installed-size": 4096,
            "apps": [{ "desktop-file": "/var/lib/snapd/desktop/applications/photos.desktop" }]
        });
        assert_eq!(snap_row(&snap).unwrap().id, "photo-app_user1:421");
        snap["type"] = json!("base");
        assert!(snap_row(&snap).is_none());
        snap["type"] = json!("app");
        snap["apps"][0]["daemon"] = json!("simple");
        assert!(snap_row(&snap).is_none());
        snap["apps"].as_array_mut().unwrap().push(json!({
            "desktop-file": "/var/lib/snapd/desktop/applications/photos_ui.desktop"
        }));
        assert!(snap_row(&snap).is_some());
        let desktop_files: Vec<_> = snap["apps"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(snap_desktop_path)
            .collect();
        assert_eq!(
            desktop_files,
            [Path::new(
                "/var/lib/snapd/desktop/applications/photos_ui.desktop"
            )],
        );
        assert!(!snap_name_is_valid("photos/../core"));
        assert!(!snap_name_is_valid("--purge"));
    }

    #[test]
    fn snap_removal_request_addresses_one_package_and_enables_polkit() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let response = thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            let mut reader = BufReader::new(&mut server);
            let mut line = String::new();
            let mut headers = Vec::new();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                assert!(!line.is_empty());
                headers.push(line.clone());
            }
            assert_eq!(headers[0], "POST /v2/snaps/photo-app HTTP/1.0\r\n");
            assert!(
                headers
                    .iter()
                    .any(|line| line == "X-Allow-Interaction: true\r\n")
            );
            let mut body = [0; 19];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(&body, br#"{"action":"remove"}"#);
            server
                .write_all(b"HTTP/1.0 202 Accepted\r\n\r\n{\"type\":\"async\",\"change\":\"53\"}")
                .unwrap();
        });
        let result = snap_exchange(client, "/v2/snaps/photo-app", true).unwrap();
        response.join().unwrap();
        assert_eq!(result["change"], "53");
    }
}
