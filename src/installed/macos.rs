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

mod icons;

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
    path: PathBuf,
    metadata: Metadata,
    root_metadata: Metadata,
    identifier: String,
    row: InstalledApp,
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
    if app.source != SOURCE || app.action == ActionKind::Unavailable {
        return Err("This app has no supported removal action.".into());
    }

    autoreleasepool(|_| {
        let mut selected = None;
        visit_apps(&mut Vec::new(), |bundle| {
            if bundle.row.id == app.id {
                selected = Some(bundle);
                false
            } else {
                true
            }
        });
        let selected =
            selected.ok_or("The app bundle changed. Refresh Apps and review it again.")?;
        if selected.row.action != app.action {
            return Err(
                "The app's removal options changed. Refresh Apps and review it again.".into(),
            );
        }
        match selected.row.action {
            ActionKind::Uninstall => trash_bundle(&selected),
            ActionKind::Manage => {
                crate::file_manager::reveal(&selected.path, false)?;
                Ok(Outcome::Launched(format!(
                    "Showed {} in Finder.",
                    selected.row.name
                )))
            }
            ActionKind::Unavailable => Err("This app has no supported removal action.".into()),
        }
    })
}

fn visit_apps(warnings: &mut Vec<String>, mut visit: impl FnMut(Bundle) -> bool) {
    let home = PathBuf::from(NSHomeDirectory().to_string());
    let mut roots = vec![(PathBuf::from("/Applications"), "System")];
    if home.is_absolute() && home.parent().is_some() {
        roots.push((home.join("Applications"), "Current user"));
    }
    let mut seen = HashSet::new();
    for (path, scope) in roots {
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
            && !visit_folder(&root, &root.path, &mut visit, warnings)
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
            if let Some(bundle) = autoreleasepool(|_| read_bundle(root, path))
                && !visit(bundle)
            {
                return false;
            }
        } else if directory == root.path
            && path.extension().is_none()
            && !entry.file_name().to_string_lossy().starts_with('.')
            && fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata.is_dir() && metadata.dev() == root.metadata.dev())
            && !visit_folder(root, &path, visit, warnings)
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

fn read_bundle(root: &AppRoot, path: PathBuf) -> Option<Bundle> {
    let metadata = bundle_metadata(&path, root.metadata.dev()).ok()?;
    let info = read_info(&path)?;
    if plist_string(&info, "CFBundlePackageType").as_deref() != Some("APPL") {
        return None;
    }
    let executable = plist_string(&info, "CFBundleExecutable")?;
    let mut components = Path::new(&executable).components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || !path.join("Contents/MacOS").join(&executable).is_file()
    {
        return None;
    }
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
    let (action, review) = bundle_action(root, &path, &metadata, &identifier);
    let (root_device, root_inode, _, _) = file_identity(&root.metadata);
    let (device, inode, birth, birth_nanos) = file_identity(&metadata);
    let id = format!(
        "{root_device}:{root_inode}:{device}:{inode}:{birth}:{birth_nanos}:{}:{}:{}:{identifier}:{version}",
        metadata.ctime(),
        metadata.ctime_nsec(),
        path.to_str()?
    );
    Some(Bundle {
        path,
        metadata,
        root_metadata: root.metadata.clone(),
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
    })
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

fn file_identity(metadata: &Metadata) -> (u64, u64, i64, i64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.st_birthtime(),
        metadata.st_birthtime_nsec(),
    )
}

fn bundle_action(
    root: &AppRoot,
    path: &Path,
    metadata: &Metadata,
    identifier: &str,
) -> (ActionKind, String) {
    let managed = |reason: &str| (ActionKind::Manage, reason.to_owned());
    if path.parent() != Some(&root.path) {
        return managed("Show this app in Finder to check for a vendor uninstaller in its folder.");
    }
    if identifier.eq_ignore_ascii_case(SELF_BUNDLE)
        || std::env::current_exe()
            .ok()
            .and_then(|exe| exe.canonicalize().ok())
            .is_some_and(|exe| exe.starts_with(path))
    {
        return (
            ActionKind::Unavailable,
            "Quit SpaceWiz and manage its app bundle in Finder.".into(),
        );
    }
    // SAFETY: geteuid has no arguments.
    if unsafe { libc::geteuid() } == 0
        || metadata.st_flags() & PROTECTED_FLAGS != 0
        || root.metadata.st_flags() & PROTECTED_FLAGS != 0
        || !root.path.to_str().is_some_and(|root| {
            NSFileManager::defaultManager().isWritableFileAtPath(&NSString::from_str(root))
        })
    {
        return managed("Show this app in Finder to check its removal options.");
    }
    if has_uninstaller(path) {
        return managed("Show this app in Finder to use its vendor uninstaller.");
    }
    (
        ActionKind::Uninstall,
        format!(
            "Move {} to the Trash. This moves the app bundle only.",
            path.display()
        ),
    )
}

fn has_uninstaller(bundle: &Path) -> bool {
    let bundled = ["Contents", "Contents/MacOS", "Contents/Resources"]
        .into_iter()
        .any(|folder| {
            fs::read_dir(bundle.join(folder)).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|item| is_uninstaller(&item.file_name().to_string_lossy()))
            })
        });
    bundled
        || bundle
            .parent()
            .zip(bundle.file_stem())
            .is_some_and(|(directory, app_name)| {
                let app_name = app_name.to_string_lossy().to_ascii_lowercase();
                fs::read_dir(directory).is_ok_and(|entries| {
                    entries.flatten().any(|item| {
                        let name = item.file_name().to_string_lossy().to_ascii_lowercase();
                        item.path() != bundle
                            && name.contains(app_name.as_str())
                            && is_uninstaller(&name)
                    })
                })
            })
}

fn is_uninstaller(name: &str) -> bool {
    name.split(|character: char| !character.is_alphanumeric())
        .any(|word| {
            word.eq_ignore_ascii_case("uninstall") || word.eq_ignore_ascii_case("uninstaller")
        })
}

fn trash_bundle(bundle: &Bundle) -> Result<Outcome, String> {
    let identifier = NSString::from_str(&bundle.identifier);
    if !NSRunningApplication::runningApplicationsWithBundleIdentifier(&identifier).is_empty() {
        return Err(format!(
            "Quit {} before moving it to the Trash.",
            bundle.row.name
        ));
    }
    let root = bundle
        .path
        .parent()
        .ok_or("The app no longer has an Applications folder.")?;
    let url = NSURL::fileURLWithPath_isDirectory(
        &NSString::from_str(bundle.path.to_str().ok_or("Invalid app path.")?),
        true,
    );
    let current_root = fs::symlink_metadata(root).map_err(|error| error.to_string())?;
    let current = bundle_metadata(&bundle.path, bundle.root_metadata.dev())
        .map_err(|error| error.to_string())?;
    if !current_root.is_dir()
        || file_identity(&current_root) != file_identity(&bundle.root_metadata)
        || file_identity(&current) != file_identity(&bundle.metadata)
        || current.ctime() != bundle.metadata.ctime()
        || current.ctime_nsec() != bundle.metadata.ctime_nsec()
    {
        return Err(
            "The app or its Applications folder changed. Refresh Apps and review it again.".into(),
        );
    }
    // FileManager uses a path. Run the identity checks immediately before invoking it.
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
        .map(|path| path.to_string());
    if let Some(path) = trashed_path {
        match fs::symlink_metadata(path) {
            Ok(metadata) if file_identity(&metadata) == file_identity(&bundle.metadata) => {}
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied
                && fs::symlink_metadata(&bundle.path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                // macOS may allow FileManager to trash an app while protecting the Trash from reads.
            }
            _ => return Err("macOS reported a move to the Trash. SpaceWiz could not match the item there. Check the Trash.".into()),
        }
    }
    Ok(Outcome::Removed(format!(
        "Moved {} to the Trash.",
        bundle.row.name
    )))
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
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn bundle_fixture_rejects_symlink_and_distinguishes_replacements() {
        struct TestRoot(PathBuf);
        impl Drop for TestRoot {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "spacewiz-app-identities-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&temp).unwrap();
        let temp = TestRoot(temp);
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
}
