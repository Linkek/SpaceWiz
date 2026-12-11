use super::{CacheCatalog, TargetKind, UserDirs};

pub(super) fn discover(catalog: &mut CacheCatalog, dirs: &UserDirs) {
    if let Some(home) = dirs.home.as_deref() {
        catalog.add(
            home,
            ".claude/downloads",
            TargetKind::BuildCache,
            "Claude Code installer downloads",
        );
        catalog.add(
            home,
            ".cache/claude/staging",
            TargetKind::BuildCache,
            "Claude Code staged updates",
        );

        #[cfg(not(windows))]
        for path in [
            ".local/share/NuGet/v3-cache",
            ".local/share/NuGet/http-cache",
        ] {
            catalog.add(home, path, TargetKind::BuildCache, "NuGet HTTP cache");
        }
    }

    #[cfg(windows)]
    if let Some(local) = dirs.local.as_deref() {
        catalog.add(
            local,
            "pip/Cache/http-v2",
            TargetKind::BuildCache,
            "pip HTTP cache",
        );
        catalog.add(
            local,
            "pip/Cache/http",
            TargetKind::BuildCache,
            "pip HTTP cache (legacy)",
        );
        catalog.add(
            local,
            "NuGet/v3-cache",
            TargetKind::BuildCache,
            "NuGet HTTP cache",
        );
    }

    #[cfg(not(windows))]
    if let Some(cache) = dirs.cache.as_deref() {
        catalog.add(
            cache,
            "pip/http-v2",
            TargetKind::BuildCache,
            "pip HTTP cache",
        );
        catalog.add(
            cache,
            "pip/http",
            TargetKind::BuildCache,
            "pip HTTP cache (legacy)",
        );
    }
}
