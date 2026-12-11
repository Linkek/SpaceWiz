use super::{parse_desktop_entry, read_bounded, valid_ref_component, xdg_data_roots};
use eframe::egui::ColorImage;
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};

const ICON_SIZE: u32 = 64;
const MAX_SOURCE_DIMENSION: u32 = 4096;
const MAX_PNG_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SVG_BYTES: u64 = 1024 * 1024;
const MAX_METADATA: u64 = 256 * 1024;
const MAX_CANDIDATES: usize = 6;

#[derive(Clone, Debug)]
pub(crate) struct IconSource(Vec<PathBuf>);

pub(crate) fn load_icon(source: &IconSource) -> Option<ColorImage> {
    source.0.iter().find_map(|path| {
        let image = match extension(path)? {
            "png" => decode_png(&read_bounded(path, MAX_PNG_BYTES)?),
            "svg" => decode_svg(&read_bounded(path, MAX_SVG_BYTES)?),
            _ => None,
        }?;
        image
            .pixels
            .iter()
            .any(|pixel| pixel.a() != 0)
            .then_some(image)
    })
}

fn decode_png(data: &[u8]) -> Option<ColorImage> {
    let mut reader = image::ImageReader::with_format(Cursor::new(data), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let rgba = if image.width() > ICON_SIZE || image.height() > ICON_SIZE {
        image.thumbnail(ICON_SIZE, ICON_SIZE).into_rgba8()
    } else {
        image.into_rgba8()
    };
    Some(ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

fn decode_svg(data: &[u8]) -> Option<ColorImage> {
    use resvg::{tiny_skia, usvg};

    let options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_str(std::str::from_utf8(data).ok()?, &options).ok()?;
    let size = tree.size();
    let longest = size.width().max(size.height());
    if longest > MAX_SOURCE_DIMENSION as f32 {
        return None;
    }
    let scale = ICON_SIZE as f32 / longest;
    if !scale.is_finite() {
        return None;
    }
    let width = (size.width() * scale).ceil().clamp(1.0, ICON_SIZE as f32) as u32;
    let height = (size.height() * scale).ceil().clamp(1.0, ICON_SIZE as f32) as u32;
    let mut pixmap = tiny_skia::Pixmap::new(width, height)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some(ColorImage::from_rgba_premultiplied(
        [width as usize, height as usize],
        pixmap.data(),
    ))
}

pub(super) struct Lookup {
    icon_dirs: Vec<PathBuf>,
    flatpak_shares: HashMap<String, PathBuf>,
    names: HashMap<String, Option<IconSource>>,
}

impl Lookup {
    pub(super) fn new() -> Self {
        let (home_data, system_data) = xdg_data_roots();
        let home = env::home_dir();
        let flatpak_user = home_data
            .as_ref()
            .map(|root| root.join("flatpak/exports/share"));
        let flatpak_system = PathBuf::from("/var/lib/flatpak/exports/share");
        let mut flatpak_shares = custom_flatpak_shares(Path::new("/etc/flatpak/installations.d"));
        flatpak_shares.insert("system".into(), flatpak_system.clone());
        if let Some(share) = &flatpak_user {
            flatpak_shares.insert("user".into(), share.clone());
        }
        let mut data = home_data
            .iter()
            .cloned()
            .chain(system_data)
            .chain(flatpak_user)
            .chain([flatpak_system, PathBuf::from("/var/lib/snapd/desktop")])
            .collect::<Vec<_>>();
        let mut seen = HashSet::new();
        data.retain(|root| seen.insert(root.clone()));
        let bases: Vec<_> = home
            .iter()
            .map(|home| home.join(".icons"))
            .chain(data.iter().map(|root| root.join("icons")))
            .filter(|root| root.is_dir())
            .take(32)
            .collect();
        let mut icon_dirs = theme_icon_dirs(&bases, configured_theme(home.as_deref()));
        icon_dirs.extend(bases);
        icon_dirs.extend(data.iter().take(32).map(|root| root.join("pixmaps")));
        icon_dirs.push(PathBuf::from("/usr/share/pixmaps"));
        icon_dirs.retain(|dir| dir.is_dir());
        Self {
            icon_dirs,
            flatpak_shares,
            names: HashMap::new(),
        }
    }

    pub(super) fn resolve(&mut self, value: &str) -> Option<IconSource> {
        let path = Path::new(value);
        if path.is_absolute() {
            return available([path.to_path_buf()]);
        }
        if !single_name(value) {
            return None;
        }
        self.names
            .entry(value.to_owned())
            .or_insert_with(|| available(named_candidates(&self.icon_dirs, value)))
            .clone()
    }

    pub(super) fn flatpak(&mut self, installation: &str, name: &str) -> Option<IconSource> {
        let mut source = None;
        if let Some(share) = self.flatpak_shares.get(installation) {
            let desktop = share.join("applications").join(format!("{name}.desktop"));
            let value = metadata_icon(&desktop);
            let directories = fallback_directories()
                .into_iter()
                .map(|dir| share.join("icons/hicolor").join(dir))
                .collect::<Vec<_>>();
            if let Some(value) = value.as_deref() {
                source = if Path::new(value).is_absolute() {
                    self.resolve(value)
                } else if single_name(value) {
                    available(named_candidates(&directories, value)).or_else(|| self.resolve(value))
                } else {
                    None
                };
            }
            if source.is_none() {
                source = available(named_candidates(&directories, name));
            }
        }
        source.or_else(|| self.resolve(name))
    }

    pub(super) fn snap(
        &mut self,
        name: &str,
        revision: &str,
        desktop_files: &[PathBuf],
    ) -> Option<IconSource> {
        let mounts =
            ["/snap", "/var/lib/snapd/snap"].map(|root| Path::new(root).join(name).join(revision));
        for path in desktop_files.iter().take(32) {
            if path.parent() != Some(Path::new("/var/lib/snapd/desktop/applications")) {
                continue;
            }
            let Some(value) = metadata_icon(path) else {
                continue;
            };
            if let Some(relative) = value.strip_prefix("${SNAP}/")
                && relative_path(relative)
                && let Some(icon) = available(mounts.iter().map(|root| root.join(relative)))
            {
                return Some(icon);
            }
            if let Some(icon) = self.resolve(&value) {
                return Some(icon);
            }
        }
        available(mounts.iter().flat_map(|root| {
            ["meta/gui/icon.svg", "meta/gui/icon.png"].map(|leaf| root.join(leaf))
        }))
    }
}

fn metadata_icon(path: &Path) -> Option<String> {
    parse_desktop_entry(
        &String::from_utf8(read_bounded(path, 128 * 1024)?).ok()?,
        true,
    )?
    .icon
}

pub(super) fn desktop_icon_value(raw: &str) -> Option<String> {
    let mut decoded = String::new();
    let mut chars = raw.chars();
    while let Some(char) = chars.next() {
        let char = if char == '\\' {
            match chars.next()? {
                's' => ' ',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                '\\' => '\\',
                _ => return None,
            }
        } else {
            char
        };
        if char.is_control() {
            return None;
        }
        decoded.push(char);
    }
    (!decoded.is_empty() && decoded.len() <= 4096).then_some(decoded)
}

fn extension(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    ["png", "svg"]
        .into_iter()
        .find(|candidate| ext.eq_ignore_ascii_case(candidate))
}

fn available(paths: impl IntoIterator<Item = PathBuf>) -> Option<IconSource> {
    let mut files = Vec::new();
    for path in paths {
        if extension(&path).is_some() && !files.contains(&path) && path.is_file() {
            files.push(path);
            if files.len() == MAX_CANDIDATES {
                break;
            }
        }
    }
    (!files.is_empty()).then_some(IconSource(files))
}

fn named_candidates<'a>(
    directories: &'a [PathBuf],
    name: &'a str,
) -> impl Iterator<Item = PathBuf> + 'a {
    let has_extension = extension(Path::new(name)).is_some();
    directories.iter().flat_map(move |directory| {
        ["png", "svg"]
            .into_iter()
            .enumerate()
            .filter_map(move |(index, ext)| {
                if has_extension {
                    (index == 0).then(|| directory.join(name))
                } else {
                    Some(directory.join(format!("{name}.{ext}")))
                }
            })
    })
}

fn relative_path(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && Path::new(value)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn single_name(value: &str) -> bool {
    relative_path(value) && !value.contains('/')
}

fn custom_flatpak_shares(directory: &Path) -> HashMap<String, PathBuf> {
    let mut shares = HashMap::new();
    for entry in fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .take(64)
    {
        let path = entry.path();
        if path.extension().is_none_or(|value| value != "conf") {
            continue;
        }
        let Some(data) =
            read_bounded(&path, MAX_METADATA).and_then(|data| String::from_utf8(data).ok())
        else {
            continue;
        };
        for section in data
            .lines()
            .map(str::trim)
            .filter_map(|line| line.strip_prefix("[Installation \"")?.strip_suffix("\"]"))
            .filter(|name| valid_ref_component(name))
            .take(32)
        {
            let header = format!("Installation \"{section}\"");
            if let Some((_, root)) = section_keys(&data, &header).find(|(key, _)| *key == "Path")
                && Path::new(root).is_absolute()
            {
                shares.insert(
                    format!("system ({section})"),
                    Path::new(root).join("exports/share"),
                );
            }
        }
    }
    shares
}

fn configured_theme(home: Option<&Path>) -> Option<String> {
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|path| path.join(".config")))?;
    let kde = ("kdeglobals", "Icons", "Theme");
    let gtk4 = ("gtk-4.0/settings.ini", "Settings", "gtk-icon-theme-name");
    let gtk3 = ("gtk-3.0/settings.ini", "Settings", "gtk-icon-theme-name");
    let plasma = env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
        desktop
            .split(':')
            .any(|name| name.eq_ignore_ascii_case("KDE"))
    });
    let preferences = if plasma {
        [kde, gtk4, gtk3]
    } else {
        [gtk4, gtk3, kde]
    };
    preferences.into_iter().find_map(|(file, section, key)| {
        let content = String::from_utf8(read_bounded(&config.join(file), MAX_METADATA)?).ok()?;
        let themed = section_keys(&content, section)
            .find(|(name, _)| *name == key)?
            .1;
        single_name(themed).then(|| themed.to_owned())
    })
}

fn section_keys<'a>(data: &'a str, section: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
    data.lines()
        .map(str::trim)
        .skip_while(move |line| {
            line.strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
                != Some(section)
        })
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            Some((key.trim(), value.trim()))
        })
}

fn theme_icon_dirs(bases: &[PathBuf], configured: Option<String>) -> Vec<PathBuf> {
    let mut pending = VecDeque::from([configured.unwrap_or_else(|| "default".into())]);
    let mut inspected = HashSet::new();
    let mut paths = Vec::new();
    let fallback = ["hicolor", "Adwaita", "breeze"];
    let mut fallback = fallback.into_iter();
    while inspected.len() < 12 {
        let Some(theme) = pending
            .pop_front()
            .or_else(|| fallback.next().map(str::to_owned))
        else {
            break;
        };
        if !inspected.insert(theme.clone()) {
            continue;
        }
        let index = bases.iter().find_map(|base| {
            String::from_utf8(read_bounded(
                &base.join(&theme).join("index.theme"),
                MAX_METADATA,
            )?)
            .ok()
        });
        let mut directories = Vec::new();
        if let Some(index) = &index {
            for (key, value) in section_keys(index, "Icon Theme") {
                match key {
                    "Inherits" => pending.extend(
                        value
                            .split(',')
                            .map(str::trim)
                            .filter(|name| single_name(name))
                            .take(12)
                            .map(str::to_owned),
                    ),
                    "Directories" | "ScaledDirectories" => directories.extend(
                        value
                            .split(',')
                            .map(str::trim)
                            .filter(|dir| relative_path(dir))
                            .take(128)
                            .map(str::to_owned),
                    ),
                    _ => {}
                }
            }
            // Prefer a directory close to the rendered size while keeping other contexts available.
            directories.sort_by_key(|directory| {
                (
                    theme_size_distance(directory),
                    !directory.ends_with("/apps"),
                )
            });
        }
        if directories.is_empty() || theme == "hicolor" {
            directories.extend(fallback_directories());
        }
        for directory in directories.into_iter().take(256) {
            for base in bases {
                let path = base.join(&theme).join(&directory);
                if path.is_dir() {
                    paths.push(path);
                }
            }
        }
    }
    let mut seen = HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
    paths
}

fn fallback_directories() -> Vec<String> {
    [
        "64x64", "scalable", "48x48", "96x96", "128x128", "32x32", "256x256", "24x24", "22x22",
        "16x16", "512x512",
    ]
    .map(|directory| format!("{directory}/apps"))
    .into()
}

fn theme_size_distance(directory: &str) -> u32 {
    let mut parts = directory.split('/');
    let size = parts.next().unwrap_or_default();
    if size == "scalable" {
        return 0;
    }
    let (size, scale) = size.split_once('@').unwrap_or((size, "1"));
    let Some((width, _)) = size.split_once('x') else {
        return ICON_SIZE;
    };
    let width = width.parse::<u32>().unwrap_or_default();
    let scale = scale.parse::<u32>().unwrap_or(1);
    width.saturating_mul(scale).abs_diff(ICON_SIZE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ExtendedColorType, ImageEncoder};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let id = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = env::temp_dir().join(format!("spacewiz-icons-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn write(&self, path: &str, data: &[u8]) -> PathBuf {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, data).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolves_named_theme_icons_and_ignores_path_traversal() {
        let fixture = Fixture::new();
        fixture.write(
            "current/index.theme",
            b"[Icon Theme]\nDirectories=32x32/apps,64x64/apps,../outside\nInherits=parent\n",
        );
        fixture.write(
            "parent/index.theme",
            b"[Icon Theme]\nDirectories=scalable/apps\nInherits=current\n",
        );
        let small = fixture.write("current/32x32/apps/paint.png", b"fixture");
        let large = fixture.write("current/64x64/apps/paint.png", b"fixture");
        let parent = fixture.write("parent/scalable/apps/paint.svg", b"fixture");
        fixture.write("outside/paint.png", b"fixture");
        let fallback = fixture.write("hicolor/48x48/apps/paint.png", b"fixture");
        let mut lookup = Lookup {
            icon_dirs: theme_icon_dirs(std::slice::from_ref(&fixture.0), Some("current".into())),
            flatpak_shares: HashMap::new(),
            names: HashMap::new(),
        };
        assert_eq!(
            lookup.resolve("paint").unwrap().0,
            [large, small, parent, fallback]
        );
        assert!(lookup.resolve("../outside/paint.png").is_none());
    }

    #[test]
    fn icon_worker_decodes_local_png_and_svg_with_a_bounded_fallback() {
        let fixture = Fixture::new();
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&[255, 0, 0, 255], 1, 1, ExtendedColorType::Rgba8)
            .unwrap();
        let png_path = fixture.write("icon.png", &png);
        assert_eq!(load_icon(&IconSource(vec![png_path])).unwrap().size, [1, 1]);
        let unsupported = fixture.write(
            "oversized.svg",
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="10000" height="10000"/>"#,
        );
        let svg = fixture.write(
            "valid.svg",
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="20" height="10" fill="red"/></svg>"#,
        );
        let transparent = fixture.write(
            "transparent.svg",
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="20" height="10" opacity="0"/></svg>"#,
        );
        assert!(load_icon(&IconSource(vec![unsupported.clone()])).is_none());
        assert!(load_icon(&IconSource(vec![transparent.clone()])).is_none());
        let image = load_icon(&IconSource(vec![unsupported, transparent, svg])).unwrap();
        assert_eq!(image.size, [64, 32]);
        assert_eq!(image.pixels[0], eframe::egui::Color32::RED);
    }

    #[test]
    fn flatpak_export_uses_the_manifest_icon_from_its_own_scope() {
        let fixture = Fixture::new();
        fixture.write(
            "flatpak/exports/share/applications/org.example.Paint.desktop",
            b"[Desktop Entry]\nType=Application\nName=Paint\nExec=paint\nIcon=paint-studio\nX-Flatpak=org.example.Paint\n",
        );
        let icon = fixture.write(
            "flatpak/exports/share/icons/hicolor/scalable/apps/paint-studio.svg",
            b"fixture",
        );
        fixture.write(
            "installations.d/extra.conf",
            b"[Installation \"extra\"]\nPath=/data/Flatpak\n[Installation \"relative\"]\nPath=../outside\n",
        );
        let mut flatpak_shares = custom_flatpak_shares(&fixture.0.join("installations.d"));
        assert_eq!(
            flatpak_shares.get("system (extra)").unwrap(),
            Path::new("/data/Flatpak/exports/share"),
        );
        assert!(!flatpak_shares.contains_key("system (relative)"));
        flatpak_shares.insert("user".into(), fixture.0.join("flatpak/exports/share"));
        let mut lookup = Lookup {
            icon_dirs: Vec::new(),
            flatpak_shares,
            names: HashMap::new(),
        };
        assert_eq!(
            lookup.flatpak("user", "org.example.Paint").unwrap().0,
            [icon]
        );
        assert_eq!(
            desktop_icon_value("/foo/bar\\sbaz.png").as_deref(),
            Some("/foo/bar baz.png")
        );
    }
}
