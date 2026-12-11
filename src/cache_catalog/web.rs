use super::{CacheCatalog, TargetFilter, TargetKind, UserDirs, is_real_dir, is_regular_file};
#[cfg(test)]
use std::fs;
use std::path::Path;

const WEB_CACHES: [(&str, &str); 2] = [("Cache", "Web cache"), ("Code Cache", "Code cache")];
const PROFILE_SHADERS: [(&str, &str); 3] = [
    ("GPUCache", "GPU cache"),
    ("DawnGraphiteCache", "Graphite cache"),
    ("DawnWebGPUCache", "WebGPU cache"),
];
const ENGINE_SHADERS: [(&str, &str); 4] = [
    ("ShaderCache", "Shader cache"),
    ("GrShaderCache", "Skia shader cache"),
    ("GraphiteDawnCache", "Graphite shader cache"),
    ("GPUPersistentCache", "Persistent GPU cache"),
];

fn add_leaves(
    catalog: &mut CacheCatalog,
    base: &Path,
    relative: &Path,
    kind: TargetKind,
    name: &str,
    leaves: &[(&str, &str)],
) {
    for (leaf, label) in leaves {
        catalog.add_target(
            base,
            &relative.join(leaf),
            kind,
            &format!("{name} · {label}"),
            true,
            TargetFilter::All,
        );
    }
}

fn chromium(catalog: &mut CacheCatalog, data: &Path, cache: &Path, browsers: &[(&str, &str)]) {
    for (relative, browser) in browsers {
        let relative = Path::new(relative);
        let Some(root) = catalog.existing_directory(data, relative) else {
            continue;
        };
        add_leaves(
            catalog,
            data,
            relative,
            TargetKind::ShaderCache,
            browser,
            &ENGINE_SHADERS,
        );
        catalog.visit_profile_entries(&root, |catalog, entry| {
            let profile = entry.file_name();
            let Some(name) = profile.to_str().filter(|name| chromium_profile_name(name)) else {
                return;
            };
            if !is_real_dir(&entry.path()) || !is_regular_file(&entry.path().join("Preferences")) {
                return;
            }
            let profile = relative.join(&profile);
            let label = format!("{browser} · {name}");
            add_leaves(
                catalog,
                cache,
                &profile,
                TargetKind::BrowserCache,
                &label,
                &WEB_CACHES,
            );
            add_leaves(
                catalog,
                data,
                &profile,
                TargetKind::ShaderCache,
                &label,
                &PROFILE_SHADERS,
            );
        });
    }
}

fn chromium_profile_name(name: &str) -> bool {
    matches!(name, "Default" | "Guest Profile")
        || name.strip_prefix("Profile ").is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|digit| digit.is_ascii_digit())
        })
}

fn firefox(
    catalog: &mut CacheCatalog,
    data: &Path,
    data_profiles: &str,
    cache: &Path,
    cache_profiles: &str,
    label: &str,
) {
    let Some(root) = catalog.existing_directory(data, Path::new(data_profiles)) else {
        return;
    };
    catalog.visit_profile_entries(&root, |catalog, entry| {
        if !is_real_dir(&entry.path()) || !is_regular_file(&entry.path().join("prefs.js")) {
            return;
        }
        let profile = entry.file_name();
        add_leaves(
            catalog,
            cache,
            &Path::new(cache_profiles).join(&profile).join("cache2"),
            TargetKind::BrowserCache,
            &format!("{label} · {}", profile.to_string_lossy()),
            &[
                ("entries", "HTTP cache"),
                ("doomed", "Discarded HTTP cache"),
            ],
        );
    });
}

fn embedded(catalog: &mut CacheCatalog, base: &Path, apps: &[(&str, &str)]) {
    for (relative, app) in apps {
        let relative = Path::new(relative);
        add_leaves(
            catalog,
            base,
            relative,
            TargetKind::AppCache,
            app,
            &WEB_CACHES,
        );
        add_leaves(
            catalog,
            base,
            relative,
            TargetKind::ShaderCache,
            app,
            &PROFILE_SHADERS,
        );
        add_leaves(
            catalog,
            base,
            relative,
            TargetKind::ShaderCache,
            app,
            &ENGINE_SHADERS,
        );
    }
}

fn vscode_compiled_code(catalog: &mut CacheCatalog, base: &Path) {
    let relative = Path::new("Code/CachedData");
    let Some(root) = catalog.existing_directory(base, relative) else {
        return;
    };
    catalog.visit_profile_entries(&root, |catalog, entry| {
        let name = entry.file_name();
        let Some(commit) = name
            .to_str()
            .filter(|name| name.len() == 40 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
        else {
            return;
        };
        if !is_real_dir(&entry.path()) {
            return;
        }
        add_leaves(
            catalog,
            base,
            &relative.join(commit).join("chrome"),
            TargetKind::AppCache,
            &format!("Visual Studio Code · {}", &commit[..8]),
            &[
                ("js", "Compiled JavaScript"),
                ("wasm", "Compiled WebAssembly"),
            ],
        );
    });
}

#[cfg(any(windows, target_os = "linux"))]
fn steam(catalog: &mut CacheCatalog, base: &Path, relative: &str) {
    let profile = format!("{relative}/Default");
    embedded(
        catalog,
        base,
        &[
            (relative, "Steam · Web engine"),
            (&profile, "Steam · Web content"),
        ],
    );
}

pub(super) fn discover(catalog: &mut CacheCatalog, dirs: &UserDirs) {
    platform_roots(catalog, dirs);
    if let Some(home) = dirs.home.as_deref() {
        chromium(
            catalog,
            home,
            home,
            &[(
                ".cache/chrome-devtools-mcp/chrome-profile",
                "Chrome DevTools MCP",
            )],
        );
    }
}

#[cfg(windows)]
fn platform_roots(catalog: &mut CacheCatalog, dirs: &UserDirs) {
    if let Some(local) = dirs.local.as_deref() {
        steam(catalog, local, "Steam/htmlcache");
        chromium(
            catalog,
            local,
            local,
            &[
                ("Google/Chrome/User Data", "Chrome"),
                ("Google/Chrome Beta/User Data", "Chrome Beta"),
                ("Google/Chrome Dev/User Data", "Chrome Dev"),
                ("Google/Chrome SxS/User Data", "Chrome Canary"),
                ("Google/Chrome for Testing/User Data", "Chrome for Testing"),
                ("Chromium/User Data", "Chromium"),
                ("Microsoft/Edge/User Data", "Edge"),
                ("BraveSoftware/Brave-Browser/User Data", "Brave"),
            ],
        );
        firefox(
            catalog,
            local,
            "Packages/Mozilla.Firefox_n80bbvh6b1yt2/LocalCache/Roaming/Mozilla/Firefox/Profiles",
            local,
            "Packages/Mozilla.Firefox_n80bbvh6b1yt2/LocalCache/Local/Mozilla/Firefox/Profiles",
            "Firefox (Microsoft Store)",
        );
        embedded(
            catalog,
            local,
            &[
                (
                    "Claude-Data/claude_pzs8sxrjxfjjc",
                    "Claude Desktop (Microsoft Store)",
                ),
                (
                    "Claude-Data/claude_pzs8sxrjxfjjc/Partitions/launch-preview-cowork-shared",
                    "Claude Desktop · Cowork preview",
                ),
                (
                    "Packages/OpenAI.Codex_2p2nqsd0c76g0/LocalCache/Roaming/Codex",
                    "Codex Desktop",
                ),
                (
                    "Packages/OpenAI.Codex_2p2nqsd0c76g0/LocalCache/Roaming/Codex/web/Codex",
                    "Codex Desktop · Web engine",
                ),
                (
                    "Packages/OpenAI.Codex_2p2nqsd0c76g0/LocalCache/Roaming/Codex/web/Codex/Default",
                    "Codex Desktop · Default",
                ),
                (
                    "Packages/OpenAI.Codex_2p2nqsd0c76g0/LocalCache/Roaming/Codex/web/Codex/codex-browser-app",
                    "Codex Desktop · Browser",
                ),
                (
                    "Packages/OpenAI.Codex_2p2nqsd0c76g0/LocalCache/Roaming/Codex/web/Codex/Default/Partitions/codex-browser-app",
                    "Codex Desktop · Browser partition",
                ),
                (
                    "Packages/MSTeams_8wekyb3d8bbwe/LocalCache/Microsoft/MSTeams/EBWebView",
                    "Teams · WebView engine",
                ),
                (
                    "Packages/MSTeams_8wekyb3d8bbwe/LocalCache/Microsoft/MSTeams/EBWebView/Default",
                    "Teams · Default",
                ),
                (
                    "Packages/MSTeams_8wekyb3d8bbwe/LocalCache/Microsoft/MSTeams/EBWebView/WV2Profile_tfl",
                    "Teams · Personal",
                ),
                (
                    "Packages/MSTeams_8wekyb3d8bbwe/LocalCache/Microsoft/MSTeams/EBWebView/WV2Profile_tfw",
                    "Teams · Work",
                ),
            ],
        );
        if let Some(roaming) = dirs.roaming.as_deref() {
            firefox(
                catalog,
                roaming,
                "Thunderbird/Profiles",
                local,
                "Thunderbird/Profiles",
                "Thunderbird",
            );
            firefox(
                catalog,
                roaming,
                "Mozilla/Firefox/Profiles",
                local,
                "Mozilla/Firefox/Profiles",
                "Firefox",
            );
        }
    }
    if let Some(roaming) = dirs.roaming.as_deref() {
        vscode_compiled_code(catalog, roaming);
        embedded(
            catalog,
            roaming,
            &[
                ("Claude", "Claude Desktop"),
                ("discord", "Discord"),
                ("Slack", "Slack"),
                ("Code", "Visual Studio Code"),
            ],
        );
    }
}

#[cfg(target_os = "macos")]
fn platform_roots(catalog: &mut CacheCatalog, dirs: &UserDirs) {
    if let Some(data) = dirs.config.as_deref() {
        vscode_compiled_code(catalog, data);
        if let Some(cache) = dirs.cache.as_deref() {
            chromium(
                catalog,
                data,
                cache,
                &[
                    ("Google/Chrome", "Chrome"),
                    ("Google/Chrome Beta", "Chrome Beta"),
                    ("Google/Chrome Dev", "Chrome Dev"),
                    ("Google/Chrome Canary", "Chrome Canary"),
                    ("Google/Chrome for Testing", "Chrome for Testing"),
                    ("Chromium", "Chromium"),
                    ("Microsoft Edge", "Edge"),
                    ("BraveSoftware/Brave-Browser", "Brave"),
                ],
            );
            firefox(
                catalog,
                data,
                "Firefox/Profiles",
                cache,
                "Firefox/Profiles",
                "Firefox",
            );
            embedded(
                catalog,
                cache,
                &[("Codex/Default", "Codex Desktop · Default")],
            );
        }
        embedded(
            catalog,
            data,
            &[
                ("discord", "Discord"),
                ("Slack", "Slack"),
                ("Code", "Visual Studio Code"),
                ("Claude", "Claude Desktop"),
                ("Codex", "Codex Desktop"),
                ("Codex/Default", "Codex Desktop · Default"),
                (
                    "Codex/Partitions/codex-browser-app",
                    "Codex Desktop · Browser partition",
                ),
                (
                    "Codex/Default/Partitions/codex-browser-app",
                    "Codex Desktop · Browser partition",
                ),
            ],
        );
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_roots(catalog: &mut CacheCatalog, dirs: &UserDirs) {
    #[cfg(target_os = "linux")]
    if let Some(home) = dirs.home.as_deref() {
        steam(catalog, home, ".local/share/Steam/config/htmlcache");
        steam(
            catalog,
            home,
            ".var/app/com.valvesoftware.Steam/.local/share/Steam/config/htmlcache",
        );
    }
    if let Some(data) = dirs.config.as_deref() {
        vscode_compiled_code(catalog, data);
        if let Some(cache) = dirs.cache.as_deref() {
            chromium(
                catalog,
                data,
                cache,
                &[
                    ("google-chrome", "Chrome"),
                    ("google-chrome-beta", "Chrome Beta"),
                    ("google-chrome-unstable", "Chrome Dev"),
                    ("google-chrome-canary", "Chrome Canary"),
                    ("google-chrome-for-testing", "Chrome for Testing"),
                    ("chromium", "Chromium"),
                    ("microsoft-edge", "Edge"),
                    ("BraveSoftware/Brave-Browser", "Brave"),
                ],
            );
            firefox(
                catalog,
                data,
                "mozilla/firefox",
                cache,
                "mozilla/firefox",
                "Firefox",
            );
            if let Some(home) = dirs.home.as_deref() {
                firefox(
                    catalog,
                    home,
                    ".mozilla/firefox",
                    cache,
                    "mozilla/firefox",
                    "Firefox",
                );
            }
        }
        embedded(
            catalog,
            data,
            &[
                ("discord", "Discord"),
                ("Slack", "Slack"),
                ("Code", "Visual Studio Code"),
                ("Claude", "Claude Desktop"),
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let id = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("spacewiz-catalog-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn dir(&self, path: &str) {
            fs::create_dir_all(self.0.join(path)).unwrap();
        }

        fn file(&self, path: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"fixture").unwrap();
        }

        fn catalog(&self) -> CacheCatalog {
            CacheCatalog {
                #[cfg(unix)]
                home: Some(self.0.clone()),
                ..CacheCatalog::default()
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn profile_enumeration_is_bounded_even_when_entries_are_not_cache_targets() {
        let fixture = Fixture::new();
        fixture.dir("Browser/unrelated-1");
        fixture.dir("Browser/unrelated-2");
        let mut catalog = fixture.catalog();
        catalog.inspected_profiles = super::super::MAX_PROFILE_ENTRIES - 1;
        chromium(
            &mut catalog,
            &fixture.0,
            &fixture.0,
            &[("Browser", "Browser")],
        );
        assert!(catalog.discovery_limited);
        assert!(catalog.targets.is_empty());
        assert_eq!(
            catalog.inspected_profiles,
            super::super::MAX_PROFILE_ENTRIES
        );
    }

    #[test]
    fn chromium_discovers_only_allowlisted_leaves_in_recognized_profiles() {
        let fixture = Fixture::new();
        for profile in ["Default", "Profile 12", "CustomProfile", "nested/Profile 5"] {
            fixture.file(&format!("config/Browser/{profile}/Preferences"));
            fixture.dir(&format!("cache/Browser/{profile}/Cache"));
        }
        fixture.dir("cache/Browser/Profile 13/Cache");
        fixture.dir("config/Browser/Profile 13");
        fixture.dir("config/Browser/Default/Service Worker/CacheStorage");
        fixture.dir("config/Browser/Default/Network");
        fixture.dir("cache/Browser/Default/Code Cache");
        fixture.dir("config/Browser/Default/GPUCache");

        let mut catalog = fixture.catalog();
        chromium(
            &mut catalog,
            &fixture.0.join("config"),
            &fixture.0.join("cache"),
            &[("Browser", "Browser")],
        );
        assert_eq!(catalog.targets.len(), 4);
        for (relative, kind) in [
            ("cache/Browser/Default/Cache", TargetKind::BrowserCache),
            ("cache/Browser/Default/Code Cache", TargetKind::BrowserCache),
            ("cache/Browser/Profile 12/Cache", TargetKind::BrowserCache),
            ("config/Browser/Default/GPUCache", TargetKind::ShaderCache),
        ] {
            let target = &catalog.targets[&fixture.0.join(relative)];
            assert_eq!(target.kind, kind);
            assert!(!target.default_selected);
            assert!(target.recursive);
            assert!(target.path.starts_with(&target.anchor));
        }
    }

    #[test]
    fn firefox_requires_a_matching_profile_and_scopes_cache2_to_entries() {
        let fixture = Fixture::new();
        fixture.file("config/Firefox/custom.profile/prefs.js");
        fixture.dir("cache/Firefox/custom.profile/cache2/entries");
        fixture.dir("cache/Firefox/custom.profile/cache2/doomed");
        fixture.dir("cache/Firefox/stale.profile/cache2/entries");
        fixture.dir("config/Firefox/custom.profile/storage/default/cache");

        let mut catalog = fixture.catalog();
        firefox(
            &mut catalog,
            &fixture.0,
            "config/Firefox",
            &fixture.0,
            "cache/Firefox",
            "Firefox",
        );
        assert_eq!(catalog.targets.len(), 2);
        assert!(
            catalog.targets.contains_key(
                &fixture
                    .0
                    .join("cache/Firefox/custom.profile/cache2/entries")
            )
        );
        assert!(
            catalog
                .targets
                .contains_key(&fixture.0.join("cache/Firefox/custom.profile/cache2/doomed"))
        );
    }

    #[test]
    fn vscode_accepts_only_observed_code_cache_leaves_under_a_commit() {
        let fixture = Fixture::new();
        let valid = "Code/CachedData/0123456789abcdef0123456789abcdef01234567/chrome";
        fixture.dir(&format!("{valid}/js"));
        fixture.dir(&format!("{valid}/wasm"));
        fixture.dir(&format!("{valid}/Preferences"));
        fixture.dir("Code/CachedData/latest/chrome/js");
        fixture.dir("Code/User/workspaceStorage");

        let mut catalog = fixture.catalog();
        vscode_compiled_code(&mut catalog, &fixture.0);
        assert_eq!(catalog.targets.len(), 2);
        assert!(
            catalog
                .targets
                .contains_key(&fixture.0.join(format!("{valid}/js")))
        );
        assert!(
            catalog
                .targets
                .contains_key(&fixture.0.join(format!("{valid}/wasm")))
        );
    }

    #[cfg(unix)]
    #[test]
    fn discovery_skips_linked_profiles_and_cache_leaves() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new();
        fixture.file("config/Browser/Default/Preferences");
        fixture.file("real-profile/Preferences");
        fixture.dir("real-profile/Cache");
        fixture.dir("cache/Browser/Default");
        fixture.dir("cache/Browser/Profile 1/Cache");
        symlink(
            fixture.0.join("real-profile"),
            fixture.0.join("config/Browser/Profile 1"),
        )
        .unwrap();
        symlink(
            fixture.0.join("real-profile/Cache"),
            fixture.0.join("cache/Browser/Default/Cache"),
        )
        .unwrap();

        let mut catalog = fixture.catalog();
        chromium(
            &mut catalog,
            &fixture.0.join("config"),
            &fixture.0.join("cache"),
            &[("Browser", "Browser")],
        );
        assert!(catalog.targets.is_empty());
    }
}
