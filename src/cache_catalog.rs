//! Allowlisted per-user cache directories. The cleaner validates and opens each target again.

mod additional;
mod development;
mod gpu;
mod web;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetKind {
    Temporary,
    BrowserCache,
    AppCache,
    ShaderCache,
    BuildCache,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum TargetFilter {
    All,
    FileName(fn(&OsStr) -> bool),
}

impl TargetFilter {
    pub(crate) fn allows(self, name: &OsStr) -> bool {
        match self {
            Self::All => true,
            Self::FileName(allows) => allows(name),
        }
    }
}

pub(crate) struct TargetSpec {
    pub(crate) label: String,
    pub(crate) path: PathBuf,
    pub(crate) anchor: PathBuf,
    pub(crate) kind: TargetKind,
    pub(crate) recursive: bool,
    pub(crate) default_selected: bool,
    pub(crate) filter: TargetFilter,
}

struct UserDirs {
    home: Option<PathBuf>,
    #[cfg(windows)]
    local: Option<PathBuf>,
    #[cfg(windows)]
    local_low: Option<PathBuf>,
    #[cfg(windows)]
    roaming: Option<PathBuf>,
    #[cfg(unix)]
    config: Option<PathBuf>,
    #[cfg(unix)]
    cache: Option<PathBuf>,
}

#[derive(Default)]
struct CacheCatalog {
    #[cfg(unix)]
    home: Option<PathBuf>,
    targets: BTreeMap<PathBuf, TargetSpec>,
    inspected_profiles: usize,
    discovery_limited: bool,
}

const MAX_PROFILE_ENTRIES: usize = 4096;

pub(crate) fn discover_cache_roots() -> (Vec<TargetSpec>, bool) {
    let dirs = user_dirs();
    let mut catalog = CacheCatalog {
        #[cfg(unix)]
        home: dirs.home.clone(),
        ..CacheCatalog::default()
    };
    web::discover(&mut catalog, &dirs);
    gpu::discover(&mut catalog, &dirs);
    development::discover(&mut catalog, &dirs);
    additional::discover(&mut catalog, &dirs);
    (
        catalog.targets.into_values().collect(),
        catalog.discovery_limited,
    )
}

impl CacheCatalog {
    fn visit_profile_entries(
        &mut self,
        root: &Path,
        mut visit: impl FnMut(&mut Self, fs::DirEntry),
    ) {
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        for entry in entries {
            if self.inspected_profiles >= MAX_PROFILE_ENTRIES {
                self.discovery_limited = true;
                break;
            }
            self.inspected_profiles += 1;
            if let Ok(entry) = entry {
                visit(self, entry);
            }
        }
    }

    fn add(&mut self, base: &Path, relative: &str, kind: TargetKind, name: &str) {
        self.add_target(
            base,
            Path::new(relative),
            kind,
            name,
            true,
            TargetFilter::All,
        );
    }

    fn add_filtered(
        &mut self,
        base: &Path,
        relative: &str,
        kind: TargetKind,
        name: &str,
        allows: fn(&OsStr) -> bool,
    ) {
        self.add_target(
            base,
            Path::new(relative),
            kind,
            name,
            false,
            TargetFilter::FileName(allows),
        );
    }

    #[cfg(windows)]
    fn add_windows_thumbnails(&mut self, base: &Path, relative: &str) {
        self.add_filtered(
            base,
            relative,
            TargetKind::AppCache,
            "Windows Explorer thumbnails",
            gpu::windows_thumbnail_name,
        );
    }

    fn add_target(
        &mut self,
        base: &Path,
        relative: &Path,
        kind: TargetKind,
        label: &str,
        recursive: bool,
        filter: TargetFilter,
    ) {
        let Some(path) = self.existing_directory(base, relative) else {
            return;
        };
        let Some(anchor) = self.anchor(base).map(Path::to_path_buf) else {
            return;
        };
        self.targets
            .entry(path.clone())
            .or_insert_with(|| TargetSpec {
                label: label.to_owned(),
                path,
                anchor,
                kind,
                recursive,
                default_selected: false,
                filter,
            });
    }

    fn anchor<'a>(&'a self, base: &'a Path) -> Option<&'a Path> {
        #[cfg(unix)]
        {
            self.home.as_deref().filter(|home| base.starts_with(home))
        }
        #[cfg(windows)]
        {
            Some(base)
        }
    }

    fn existing_directory(&self, base: &Path, relative: &Path) -> Option<PathBuf> {
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return None;
        }
        let anchor = self.anchor(base)?;
        let mut path = anchor.to_path_buf();
        if !is_real_dir(&path) {
            return None;
        }
        for part in base
            .strip_prefix(anchor)
            .ok()?
            .components()
            .chain(relative.components())
        {
            let Component::Normal(name) = part else {
                return None;
            };
            path.push(name);
            if !is_real_dir(&path) {
                return None;
            }
        }
        Some(path)
    }
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir() && !is_link(&metadata))
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file() && !is_link(&metadata))
}

fn hashed_thumbnail_file(name: &OsStr) -> bool {
    let Some((stem, extension)) = name.to_str().and_then(|name| name.rsplit_once('.')) else {
        return false;
    };
    extension.eq_ignore_ascii_case("png")
        && stem.len() == 32
        && stem.bytes().all(|value| value.is_ascii_hexdigit())
}

#[cfg(windows)]
fn is_link(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(unix)]
fn is_link(metadata: &fs::Metadata) -> bool {
    metadata.is_symlink()
}

#[cfg(windows)]
fn user_dirs() -> UserDirs {
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_LocalAppData, FOLDERID_LocalAppDataLow, FOLDERID_Profile, FOLDERID_RoamingAppData,
    };

    UserDirs {
        home: known_folder(&FOLDERID_Profile),
        local: known_folder(&FOLDERID_LocalAppData),
        local_low: known_folder(&FOLDERID_LocalAppDataLow),
        roaming: known_folder(&FOLDERID_RoamingAppData),
    }
}

#[cfg(windows)]
fn known_folder(folder: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::Prefix;
    use std::ptr::null_mut;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};

    let mut raw = null_mut();
    // The returned UTF-16 string is allocated by COM and must be released with CoTaskMemFree.
    unsafe {
        if SHGetKnownFolderPath(folder, KF_FLAG_DEFAULT as u32, null_mut(), &mut raw) < 0
            || raw.is_null()
        {
            CoTaskMemFree(raw.cast());
            return None;
        }
        let mut length = 0;
        while *raw.add(length) != 0 {
            length += 1;
        }
        let path: PathBuf = OsString::from_wide(std::slice::from_raw_parts(raw, length)).into();
        CoTaskMemFree(raw.cast());
        let local = matches!(
            path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        );
        (local && path.is_absolute() && path.parent().is_some()).then_some(path)
    }
}

#[cfg(unix)]
fn user_dirs() -> UserDirs {
    let home = account_home();
    #[cfg(target_os = "macos")]
    let (config, cache) = (
        home.as_ref()
            .map(|home| home.join("Library/Application Support")),
        home.as_ref().map(|home| home.join("Library/Caches")),
    );
    #[cfg(not(target_os = "macos"))]
    let (config, cache) = (
        home.as_ref()
            .map(|home| xdg_directory(home, "XDG_CONFIG_HOME", ".config")),
        home.as_ref()
            .map(|home| xdg_directory(home, "XDG_CACHE_HOME", ".cache")),
    );
    UserDirs {
        home,
        config,
        cache,
    }
}

#[cfg(unix)]
fn account_home() -> Option<PathBuf> {
    use std::ffi::CStr;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;
    use std::ptr::null_mut;

    let mut account = MaybeUninit::<libc::passwd>::uninit();
    let mut result = null_mut();
    let mut buffer = vec![0_u8; 16 * 1024];
    // getpwuid_r populates the structure and stores its strings inside buffer for this call.
    let path = unsafe {
        let uid = libc::geteuid();
        loop {
            let status = libc::getpwuid_r(
                uid,
                account.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            );
            if status == libc::ERANGE && buffer.len() < 1024 * 1024 {
                buffer.resize(buffer.len() * 2, 0);
                continue;
            }
            if status != 0 || result.is_null() || (*result).pw_dir.is_null() {
                return None;
            }
            break PathBuf::from(OsStr::from_bytes(
                CStr::from_ptr((*result).pw_dir).to_bytes(),
            ));
        }
    };
    (path.is_absolute()
        && path.parent().is_some()
        && !path.components().any(|part| part == Component::ParentDir))
    .then_some(path)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn xdg_directory(home: &Path, name: &str, fallback: &str) -> PathBuf {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| {
            path.strip_prefix(home).is_ok_and(|relative| {
                !relative.as_os_str().is_empty()
                    && relative
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
            })
        })
        .unwrap_or_else(|| home.join(fallback))
}
