#[cfg(any(target_os = "macos", target_os = "windows"))]
use super::TargetKind;
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
use super::hashed_thumbnail_file;
use super::{CacheCatalog, UserDirs};
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
use std::ffi::OsStr;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::path::Path;

#[cfg(target_os = "windows")]
pub(super) fn discover(catalog: &mut CacheCatalog, dirs: &UserDirs) {
    if let Some(local) = dirs.local.as_deref() {
        for profile in ["webcache", "webcache_4147", "webcache_4430"] {
            add_epic_cache(
                catalog,
                local,
                &format!("EpicGamesLauncher/Saved/{profile}"),
            );
        }
    }
    if let Some(roaming) = dirs.roaming.as_deref() {
        add_adobe_cache(catalog, roaming, "Adobe/Common");
    }
    if let Some(home) = dirs.home.as_deref() {
        add_blender_thumbnails(catalog, home);
    }
}

#[cfg(target_os = "macos")]
pub(super) fn discover(catalog: &mut CacheCatalog, dirs: &UserDirs) {
    if let Some(home) = dirs.home.as_deref() {
        add_epic_cache(
            catalog,
            home,
            "Library/Caches/com.epicgames.EpicGamesLauncher/webcache",
        );
        add_adobe_cache(catalog, home, "Library/Application Support/Adobe/Common");
        add_blender_thumbnails(catalog, home);
        for leaf in ["normal", "large"] {
            catalog.add_filtered(
                home,
                &format!("Library/Caches/org.freedesktop.thumbnails/{leaf}"),
                TargetKind::AppCache,
                "GIMP thumbnails",
                hashed_thumbnail_file,
            );
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(super) fn discover(_: &mut CacheCatalog, _: &UserDirs) {}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn add_epic_cache(catalog: &mut CacheCatalog, anchor: &Path, profile: &str) {
    // The launcher profile also contains browser state. Use only Chromium cache leaves.
    for location in [profile.to_owned(), format!("{profile}/Default")] {
        for leaf in ["Cache", "Code Cache", "GPUCache"] {
            catalog.add(
                anchor,
                &format!("{location}/{leaf}"),
                TargetKind::AppCache,
                "Epic Games Launcher web cache",
            );
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn add_adobe_cache(catalog: &mut CacheCatalog, anchor: &Path, common: &str) {
    for leaf in ["Media Cache Files", "Peak Files"] {
        catalog.add_filtered(
            anchor,
            &format!("{common}/{leaf}"),
            TargetKind::AppCache,
            "Adobe media cache",
            adobe_media_cache_file,
        );
    }
}

#[cfg(any(test, target_os = "macos", target_os = "windows"))]
fn adobe_media_cache_file(name: &OsStr) -> bool {
    let Some((stem, extension)) = name.to_str().and_then(|name| name.rsplit_once('.')) else {
        return false;
    };
    !stem.is_empty()
        && !stem.contains(['/', '\\', ':'])
        && ["pek", "cfa", "ims"]
            .iter()
            .any(|value| extension.eq_ignore_ascii_case(value))
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn add_blender_thumbnails(catalog: &mut CacheCatalog, home: &Path) {
    for leaf in ["normal", "large", "fail/blender"] {
        catalog.add_filtered(
            home,
            &format!(".thumbnails/{leaf}"),
            TargetKind::AppCache,
            "Blender file browser thumbnails",
            hashed_thumbnail_file,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adobe_filter_limits_cleanup_to_rebuildable_media_cache_files() {
        for file in ["voice.wav 48000.cfa", "clip.PEK", "clip.ims"] {
            assert!(adobe_media_cache_file(OsStr::new(file)), "{file}");
        }
        for file in [
            "project.prproj",
            "media.mp4",
            "cache.mcdb",
            "preview.pek.bak",
            ".pek",
            "subfolder/clip.pek",
        ] {
            assert!(!adobe_media_cache_file(OsStr::new(file)), "{file}");
        }
    }

    #[test]
    fn thumbnail_filter_accepts_only_hashed_thumbnail_names() {
        assert!(hashed_thumbnail_file(OsStr::new(
            "0123456789abcdef0123456789abcdef.png"
        )));
        for file in [
            "icon.png",
            "0123456789abcdef.png",
            "0123456789abcdef0123456789abcdef.blend",
        ] {
            assert!(!hashed_thumbnail_file(OsStr::new(file)), "{file}");
        }
    }
}
