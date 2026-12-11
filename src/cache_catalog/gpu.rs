#[cfg(any(target_os = "windows", target_os = "linux"))]
use super::TargetKind;
use super::{CacheCatalog, UserDirs};
#[cfg(any(windows, test))]
use std::ffi::OsStr;

#[cfg(target_os = "windows")]
pub(super) fn discover(catalog: &mut CacheCatalog, dirs: &UserDirs) {
    if let Some(local) = dirs.local.as_deref() {
        for (relative, name) in [
            ("D3DSCache", "DirectX shader cache"),
            ("NVIDIA/DXCache", "NVIDIA DirectX shader cache"),
            ("NVIDIA/GLCache", "NVIDIA OpenGL shader cache"),
            ("NVIDIA Corporation/NV_Cache", "NVIDIA legacy shader cache"),
            ("AMD/DxCache", "AMD DirectX shader cache"),
            ("AMD/DxcCache", "AMD DirectX 12 shader cache"),
            ("AMD/DX9Cache", "AMD DirectX 9 shader cache"),
            ("AMD/GLCache", "AMD OpenGL shader cache"),
            ("AMD/VkCache", "AMD Vulkan shader cache"),
            ("Intel/ShaderCache", "Intel shader cache"),
        ] {
            catalog.add(local, relative, TargetKind::ShaderCache, name);
        }
        catalog.add_windows_thumbnails(local, "Microsoft/Windows/Explorer");
    }
    if let Some(local_low) = dirs.local_low.as_deref() {
        catalog.add(
            local_low,
            "NVIDIA/DXCache",
            TargetKind::ShaderCache,
            "NVIDIA DirectX shader cache (LocalLow)",
        );
        catalog.add(
            local_low,
            "NVIDIA/PerDriverVersion/DXCache",
            TargetKind::ShaderCache,
            "NVIDIA per-driver DirectX shader cache",
        );
        catalog.add(
            local_low,
            "Intel/ShaderCache",
            TargetKind::ShaderCache,
            "Intel shader cache (LocalLow)",
        );
    }
}

#[cfg(target_os = "linux")]
pub(super) fn discover(catalog: &mut CacheCatalog, dirs: &UserDirs) {
    if let Some(cache) = dirs.cache.as_deref() {
        for (relative, name) in [
            ("mesa_shader_cache", "Mesa shader cache"),
            ("mesa_shader_cache_db", "Mesa shader cache database"),
            ("nvidia/GLCache", "NVIDIA OpenGL shader cache"),
            (".nv/GLCache", "NVIDIA legacy OpenGL shader cache"),
        ] {
            catalog.add(cache, relative, TargetKind::ShaderCache, name);
        }
        for size in ["normal", "large", "x-large", "xx-large"] {
            catalog.add_filtered(
                cache,
                &format!("thumbnails/{size}"),
                TargetKind::AppCache,
                "Desktop thumbnails",
                super::hashed_thumbnail_file,
            );
        }
    }
    if let Some(home) = dirs.home.as_deref() {
        catalog.add(
            home,
            ".nv/GLCache",
            TargetKind::ShaderCache,
            "NVIDIA legacy OpenGL shader cache",
        );
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub(super) fn discover(_: &mut CacheCatalog, _: &UserDirs) {}

// Explorer keeps unrelated state in this directory. Match only direct thumbnail databases.
#[cfg(any(windows, test))]
pub(super) fn windows_thumbnail_name(name: &OsStr) -> bool {
    const PREFIX: &str = "thumbcache_";
    let Some(name) = name.to_str() else {
        return false;
    };
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    if !extension.eq_ignore_ascii_case("db")
        || !stem
            .get(..PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
    {
        return false;
    }
    let suffix = &stem[PREFIX.len()..];
    (!suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()))
        || [
            "custom_stream",
            "exif",
            "idx",
            "sr",
            "wide",
            "wide_alternate",
        ]
        .iter()
        .any(|known| suffix.eq_ignore_ascii_case(known))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_thumbnail_filter_limits_cleanup_to_thumbnail_database_names() {
        for name in ["thumbcache_256.db", "THUMBCACHE_IDX.DB"] {
            assert!(windows_thumbnail_name(OsStr::new(name)), "{name}");
        }
        for name in [
            "Thumbs.db",
            "thumbcache_.db",
            "iconcache_256.db",
            "thumbcache_256.db-wal",
            "thumbcache_document.db",
            "thumbcache_subdir/foreign.db",
            "thumbcache_256:foreign.db",
        ] {
            assert!(!windows_thumbnail_name(OsStr::new(name)), "{name}");
        }
    }
}
