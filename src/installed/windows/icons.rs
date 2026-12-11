use super::{
    MSIINSTALLCONTEXT_MACHINE, MSIINSTALLCONTEXT_USERMANAGED, MSIINSTALLCONTEXT_USERUNMANAGED,
    MsiGetProductInfoExW, RuntimeApartment, Scope, fixed_drive, normalized_local,
    uninstaller_filename, valid_product_code, wide,
};
use eframe::egui::ColorImage;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use windows::ApplicationModel::AppInfo;
use windows::Foundation::Size;
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat, BitmapTransform,
    ColorManagementMode, ExifOrientationMode,
};
use windows::Storage::Streams::IRandomAccessStream;
use windows::Storage::{FileAccessMode, StorageFile};
use windows::core::HSTRING;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GdiFlush, SelectObject,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLPROPERTY_INSTALLLOCATION, INSTALLPROPERTY_PRODUCTICON,
};
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::UI::Shell::SHDefExtractIconW;
use windows_sys::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DestroyIcon, DrawIconEx};

const EDGE: usize = 48;
const BITMAP_EDGE: u32 = 128;

#[derive(Clone, Debug)]
pub(crate) struct IconSource(Source);

#[derive(Clone, Debug)]
enum Source {
    Desktop {
        display_icon: String,
        location: String,
        uninstall_executable: Option<String>,
        name: String,
        msi: Option<(String, Scope)>,
    },
    Package {
        full_name: String,
        app_id: String,
    },
}

impl IconSource {
    pub(super) fn desktop(
        display_icon: String,
        location: &str,
        uninstall: &str,
        name: &str,
        product: Option<&str>,
        scope: Scope,
    ) -> Self {
        Self(Source::Desktop {
            display_icon,
            location: location.to_owned(),
            uninstall_executable: uninstall_executable(uninstall).map(str::to_owned),
            name: name.to_owned(),
            msi: product
                .filter(|code| valid_product_code(code))
                .map(|code| (code.to_owned(), scope)),
        })
    }

    pub(super) fn package(full_name: &str, app_id: String) -> Self {
        Self(Source::Package {
            full_name: full_name.to_owned(),
            app_id,
        })
    }
}

pub(crate) fn load_icon(source: &IconSource) -> Option<ColorImage> {
    match &source.0 {
        Source::Package { full_name, app_id } => package_logo(full_name, app_id),
        Source::Desktop {
            display_icon,
            location,
            uninstall_executable,
            name,
            msi,
        } => {
            let registered = display_resource(display_icon);
            let (uninstaller_icon, application_icon) = match registered {
                Some((path, _)) if uninstaller_filename(Path::new(path)) => (registered, None),
                _ => (None, registered),
            };
            application_icon
                .and_then(|(path, index)| load_resource(path, index))
                .or_else(|| {
                    let (code, scope) = msi.as_ref()?;
                    let icon = msi_property(code, *scope, INSTALLPROPERTY_PRODUCTICON)?;
                    let (path, index) = display_resource(&icon)?;
                    load_resource(path, index)
                })
                .or_else(|| {
                    let location = if location.trim().is_empty() {
                        let (code, scope) = msi.as_ref()?;
                        msi_property(code, *scope, INSTALLPROPERTY_INSTALLLOCATION)?
                    } else {
                        location.clone()
                    };
                    installation_icon(&location, name)
                })
                .or_else(|| {
                    let path = local_path(Path::new(uninstall_executable.as_deref()?))?;
                    let parent = path.parent()?;
                    if uninstaller_filename(&path)
                        || path.file_name()?.eq_ignore_ascii_case("Update.exe")
                    {
                        return installation_icon(parent.to_str()?, name);
                    }
                    // Some apps implement their own uninstall switch. Use that executable's
                    // icon only when its name identifies the app itself.
                    let app = compact(name);
                    let primary = compact(name.split_whitespace().next().unwrap_or_default());
                    if executable_score(&path, &app, &primary)? > 0 {
                        extract_icon(&path, 0)
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    // A registered uninstaller can have custom artwork. Prefer the app's own
                    // icon when available, including when DisplayIcon is the only path we have.
                    let (path, index) = uninstaller_icon?;
                    let path = expanded(path)?;
                    let directory = Path::new(&path).parent()?.to_str()?;
                    installation_icon(directory, name).or_else(|| load_resource(&path, index))
                })
        }
    }
}

fn display_resource(value: &str) -> Option<(&str, i32)> {
    let value = value
        .trim()
        .strip_prefix('@')
        .unwrap_or(value.trim())
        .trim();
    if value.is_empty() || value.contains(['\0', '\n', '\r']) {
        return None;
    }
    if let Some(quoted) = value.strip_prefix('"') {
        let (path, rest) = quoted.split_once('"')?;
        let index = if rest.trim().is_empty() {
            0
        } else {
            rest.trim().strip_prefix(',')?.trim().parse().ok()?
        };
        return (!path.is_empty()).then_some((path, index));
    }
    if value.contains('"') {
        return None;
    }
    if let Some((path, suffix)) = value.rsplit_once(',')
        && let Ok(index) = suffix.trim().parse()
    {
        return Some((path.trim_end(), index));
    }
    Some((value, 0))
}

fn uninstall_executable(command: &str) -> Option<&str> {
    let command = command.trim();
    if command.contains(['\0', '\r', '\n']) {
        return None;
    }
    let path = if let Some(quoted) = command.strip_prefix('"') {
        let (path, rest) = quoted.split_once('"')?;
        if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
            return None;
        }
        path
    } else {
        command.split([' ', '\t']).next()?
    };
    if Path::new(path).extension()?.eq_ignore_ascii_case("exe") {
        Some(path)
    } else {
        None
    }
}

fn expanded(value: &str) -> Option<String> {
    if value.contains('\0') {
        return None;
    }
    if !value.contains('%') {
        return Some(value.to_owned());
    }
    let value = wide(value);
    // SAFETY: value is terminated. A zero-length output queries its required capacity.
    let length = unsafe { ExpandEnvironmentStringsW(value.as_ptr(), null_mut(), 0) };
    if !(1..=32768).contains(&length) {
        return None;
    }
    let mut buffer = vec![0u16; length as usize];
    // SAFETY: buffer has the allocated length in UTF-16 code units.
    let used = unsafe { ExpandEnvironmentStringsW(value.as_ptr(), buffer.as_mut_ptr(), length) };
    if used == 0 || used > length {
        return None;
    }
    String::from_utf16(&buffer[..used as usize - 1]).ok()
}

fn local_path(path: &Path) -> Option<PathBuf> {
    if !fixed_drive(path) {
        return None;
    }
    // Check ancestors from the drive toward the file before following any junction.
    let ancestors: Vec<_> = path.ancestors().collect();
    for ancestor in ancestors.into_iter().rev() {
        if fs::symlink_metadata(ancestor).ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return None;
        }
    }
    normalized_local(path)
}

fn load_resource(value: &str, index: i32) -> Option<ColorImage> {
    let path = expanded(value)?;
    let path = local_path(Path::new(&path))?;
    if !path.is_file() {
        return None;
    }
    let filename = path.file_name()?.to_str()?.to_ascii_lowercase();
    if filename == "msiexec.exe"
        || (index == 0 && matches!(filename.as_str(), "shell32.dll" | "imageres.dll"))
    {
        return None;
    }
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "exe" | "dll" | "ico" | "icl" | "cpl" | "ocx" => extract_icon(&path, index),
        "png" | "jpg" | "jpeg" | "bmp" if index == 0 => file_bitmap(&path),
        _ => None,
    }
}

fn msi_property(code: &str, scope: Scope, property: *const u16) -> Option<String> {
    let code = wide(code);
    let contexts: &[_] = match scope {
        Scope::Machine => &[MSIINSTALLCONTEXT_MACHINE],
        Scope::User => &[
            MSIINSTALLCONTEXT_USERMANAGED,
            MSIINSTALLCONTEXT_USERUNMANAGED,
        ],
    };
    contexts.iter().find_map(|&context| {
        let mut buffer = [0u16; 1024];
        let mut length = buffer.len() as u32;
        // SAFETY: code and property are terminated, and buffer has room for length UTF-16 units.
        let status = unsafe {
            MsiGetProductInfoExW(
                code.as_ptr(),
                null(),
                context,
                property,
                buffer.as_mut_ptr(),
                &mut length,
            )
        };
        if status != ERROR_SUCCESS || length == 0 || length as usize >= buffer.len() {
            return None;
        }
        String::from_utf16(&buffer[..length as usize]).ok()
    })
}

fn compact(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn executable_score(path: &Path, app: &str, primary: &str) -> Option<u8> {
    if !path.extension()?.eq_ignore_ascii_case("exe") {
        return None;
    }
    let stem = compact(path.file_stem()?.to_str()?);
    if stem.is_empty()
        || [
            "setup", "unins", "update", "crash", "helper", "report", "install", "repair",
        ]
        .iter()
        .any(|prefix| stem.starts_with(prefix))
    {
        return None;
    }
    Some(if stem == app {
        3
    } else if stem.len() >= 3 && app.starts_with(&stem) {
        2
    } else if stem.len() >= 3 && stem == primary {
        1
    } else {
        0
    })
}

fn installation_icon(location: &str, app: &str) -> Option<ColorImage> {
    let location = expanded(location.trim().trim_matches('"'))?;
    let directory = local_path(Path::new(&location))?;
    // Installation locations that are drive roots do not identify an app.
    directory.parent()?;
    let stem = compact(app);
    let primary = compact(app.split_whitespace().next().unwrap_or_default());
    let mut candidates = Vec::new();
    for entry in fs::read_dir(&directory).ok()?.take(256).flatten() {
        let path = entry.path();
        if let Some(score) = executable_score(&path, &stem, &primary) {
            candidates.push((score, path));
            continue;
        }
        // Common layouts keep app executables in bin or a versioned app folder.
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !matches!(name.as_str(), "bin" | "current") && !name.starts_with("app-") {
            continue;
        }
        if let Some(folder) = local_path(&path)
            && let Ok(children) = fs::read_dir(folder)
        {
            for child in children.take(128).flatten() {
                let path = child.path();
                if let Some(score) = executable_score(&path, &stem, &primary) {
                    candidates.push((score, path));
                }
            }
        }
    }
    // A single executable is an appropriate fallback even if its file name and display name differ.
    let unique = candidates.len() == 1;
    candidates.sort_unstable_by(|a, b| b.cmp(a));
    candidates.into_iter().take(6).find_map(|(score, path)| {
        if score == 0 && !unique {
            return None;
        }
        extract_icon(&local_path(&path)?, 0)
    })
}

fn package_logo(full_name: &str, app_id: &str) -> Option<ColorImage> {
    let _apartment = RuntimeApartment::initialize().ok()?;
    let app = AppInfo::GetFromAppUserModelId(&HSTRING::from(app_id)).ok()?;
    if app
        .Package()
        .ok()?
        .Id()
        .ok()?
        .FullName()
        .ok()?
        .to_string_lossy()
        != full_name
    {
        return None;
    }
    let size = Size {
        Width: BITMAP_EDGE as f32,
        Height: BITMAP_EDGE as f32,
    };
    // The package API resolves the appropriate qualified logo for this app entry.
    let stream = app
        .DisplayInfo()
        .ok()?
        .GetLogo(size)
        .ok()?
        .OpenReadAsync()
        .ok()?
        .join()
        .ok()?;
    let stream: IRandomAccessStream = windows::core::Interface::cast(&stream).ok()?;
    decode_bitmap(&stream)
}

fn file_bitmap(path: &Path) -> Option<ColorImage> {
    let _apartment = RuntimeApartment::initialize().ok()?;
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path.to_str()?))
        .ok()?
        .join()
        .ok()?;
    let stream = file.OpenAsync(FileAccessMode::Read).ok()?.join().ok()?;
    decode_bitmap(&stream)
}

fn decode_bitmap(stream: &IRandomAccessStream) -> Option<ColorImage> {
    if stream.Size().ok()? > 16 * 1024 * 1024 {
        return None;
    }
    let decoder = BitmapDecoder::CreateAsync(stream).ok()?.join().ok()?;
    let (source_width, source_height) = (decoder.PixelWidth().ok()?, decoder.PixelHeight().ok()?);
    let (width, height) = bitmap_dimensions(source_width, source_height)?;
    let transform = BitmapTransform::new().ok()?;
    if (width, height) != (source_width, source_height) {
        transform.SetScaledWidth(width).ok()?;
        transform.SetScaledHeight(height).ok()?;
        transform
            .SetInterpolationMode(BitmapInterpolationMode::Fant)
            .ok()?;
    }
    let pixels = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            &transform,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::ColorManageToSRgb,
        )
        .ok()?
        .join()
        .ok()?
        .DetachPixelData()
        .ok()?;
    let (width, height) = (width as usize, height as usize);
    if pixels.len() != width * height * 4 {
        return None;
    }
    Some(ColorImage::from_rgba_unmultiplied([width, height], &pixels))
}

fn bitmap_dimensions(width: u32, height: u32) -> Option<(u32, u32)> {
    let longest = width.max(height);
    if width == 0 || height == 0 || longest > 4096 {
        return None;
    }
    if longest <= BITMAP_EDGE {
        return Some((width, height));
    }
    let scale = |length: u32| (length * BITMAP_EDGE / longest).max(1);
    Some((scale(width), scale(height)))
}

fn extract_icon(path: &Path, index: i32) -> Option<ColorImage> {
    let path = wide(path.to_str()?);
    let mut icon = null_mut();
    // SAFETY: path is a validated, terminated local resource file, and icon is writable.
    let status =
        unsafe { SHDefExtractIconW(path.as_ptr(), index, 0, &mut icon, null_mut(), EDGE as u32) };
    if icon.is_null() {
        return None;
    }
    // SAFETY: the shell returned an owned HICON. Use it while live, then destroy it once.
    unsafe {
        let image = (status == 0).then(|| rasterize_icon(icon)).flatten();
        DestroyIcon(icon);
        image
    }
}

unsafe fn rasterize_icon(
    icon: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
) -> Option<ColorImage> {
    // SAFETY: these handles and the DIB buffer are local. The bitmap is deselected before it
    // is deleted, and each drawing operation is flushed before reading its backing pixels.
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return None;
        }
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = size_of_val(&info.bmiHeader) as u32;
        info.bmiHeader.biWidth = EDGE as i32;
        info.bmiHeader.biHeight = -(EDGE as i32);
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits = null_mut();
        let dib = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let result = if !dib.is_null() && !bits.is_null() {
            let previous = SelectObject(dc, dib);
            if !previous.is_null() {
                let length = EDGE * EDGE * 4;
                let bits = bits.cast::<u8>();
                let backgrounds = [0, 255].map(|background| {
                    bits.write_bytes(background, length);
                    let drawn = DrawIconEx(
                        dc,
                        0,
                        0,
                        icon,
                        EDGE as i32,
                        EDGE as i32,
                        0,
                        null_mut(),
                        DI_NORMAL,
                    );
                    GdiFlush();
                    (drawn != 0).then(|| std::slice::from_raw_parts(bits, length).to_vec())
                });
                SelectObject(dc, previous);
                match backgrounds {
                    [Some(black), Some(white)] => Some(from_icon_backgrounds(&black, &white)),
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };
        if !dib.is_null() {
            DeleteObject(dib);
        }
        DeleteDC(dc);
        result
    }
}

fn from_icon_backgrounds(black: &[u8], white: &[u8]) -> ColorImage {
    let rgba: Vec<u8> = black
        .as_chunks::<4>()
        .0
        .iter()
        .zip(white.as_chunks::<4>().0)
        .flat_map(|(dark, light)| {
            // Recover alpha from compositing against two backgrounds. This also handles legacy
            // icons whose transparency comes from a 1-bit AND mask rather than an alpha channel.
            let alpha = 255 - light[0].saturating_sub(dark[0]);
            let straight = |channel: u8| {
                if alpha == 0 {
                    0
                } else {
                    (u32::from(channel) * 255 / u32::from(alpha)).min(255) as u8
                }
            };
            [
                straight(dark[2]),
                straight(dark[1]),
                straight(dark[0]),
                alpha,
            ]
        })
        .collect();
    ColorImage::from_rgba_unmultiplied([EDGE, EDGE], &rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_dimensions_preserve_small_and_nonsquare_logos() {
        assert_eq!(bitmap_dimensions(16, 12), Some((16, 12)));
        assert_eq!(bitmap_dimensions(100, 128), Some((100, 128)));
        assert_eq!(bitmap_dimensions(512, 256), Some((128, 64)));
        assert_eq!(bitmap_dimensions(1, 4096), Some((1, 128)));
        assert_eq!(bitmap_dimensions(16, 4097), None);
        assert_eq!(bitmap_dimensions(0, 16), None);
    }

    #[test]
    fn display_icon_preserves_quoted_paths_commas_and_signed_resource_ids() {
        assert_eq!(
            display_resource(r#""C:\Program Files\Example, Inc\app.exe", -42"#),
            Some((r"C:\Program Files\Example, Inc\app.exe", -42)),
        );
        assert_eq!(
            display_resource(r"@%SystemRoot%\System32\example.dll,6"),
            Some((r"%SystemRoot%\System32\example.dll", 6))
        );
        assert_eq!(
            display_resource(r"C:\Apps\app,2.exe"),
            Some((r"C:\Apps\app,2.exe", 0))
        );
        assert!(display_resource(r#""C:\Apps\app.exe" /launch"#).is_none());
        assert!(display_resource(r#""C:\Apps\app.exe",other"#).is_none());
    }

    #[test]
    fn resource_selection_refuses_network_device_and_relative_paths() {
        for value in [
            r"\\server\share\app.exe",
            r"\\?\C:\app.exe",
            r"C:app.exe",
            r"C:\App\..\app.exe",
        ] {
            assert!(local_path(Path::new(value)).is_none());
        }
        let (path, index) = display_resource(r"%SystemRoot%\System32\shell32.dll,3").unwrap();
        let icon =
            load_resource(path, index).expect("a Windows system DLL supplies a local test icon");
        assert_eq!(icon.size, [EDGE, EDGE]);
        assert!(icon.pixels.iter().any(|pixel| pixel.a() > 0));
    }

    #[test]
    fn install_fallback_prefers_the_application_executable() {
        assert_eq!(
            executable_score(Path::new(r"C:\App\MyEditor.exe"), "myeditor", "my"),
            Some(3)
        );
        assert!(executable_score(Path::new(r"C:\App\unins000.exe"), "myeditor", "my").is_none());
        assert!(
            uninstall_executable(r#""C:\Program Files\Example\uninstall.exe" /remove"#).is_some()
        );
        assert!(uninstall_executable(r"C:\Program Files\Example\uninstall.exe /remove").is_none());
    }
}
