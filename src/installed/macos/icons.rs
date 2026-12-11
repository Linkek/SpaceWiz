use eframe::egui::ColorImage;
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSGraphicsContext, NSImage, NSWorkspace};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextGetData, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo, CGInterpolationQuality, kCGColorSpaceSRGB,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use std::path::PathBuf;

const EDGE: usize = 64;

#[derive(Clone, Debug)]
pub(crate) struct IconSource {
    bundle_path: PathBuf,
}

impl IconSource {
    pub(super) fn new(bundle_path: PathBuf) -> Self {
        Self { bundle_path }
    }
}

pub(crate) fn load_icon(source: &IconSource) -> Option<ColorImage> {
    if !source
        .bundle_path
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
    {
        return None;
    }
    autoreleasepool(|_| {
        let path = NSString::from_str(source.bundle_path.to_str()?);
        // AppKit supports icon lookup from any thread. Keep native images on this worker.
        let image = NSWorkspace::sharedWorkspace().iconForFile(&path);
        render(&image)
    })
}

fn render(icon: &NSImage) -> Option<ColorImage> {
    let bounds = NSRect::new(NSPoint::ZERO, NSSize::new(EDGE as f64, EDGE as f64));
    // SAFETY: Core Graphics initializes its immutable sRGB color space name.
    let srgb = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    let bitmap_info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
    let stride = EDGE * 4;
    // SAFETY: With a null data pointer, Quartz allocates and owns the bitmap.
    let bitmap = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            EDGE,
            EDGE,
            8,
            stride,
            Some(&srgb),
            bitmap_info,
        )
    }?;
    let graphics = NSGraphicsContext::graphicsContextWithCGContext_flipped(&bitmap, false);
    let mut proposal = bounds;
    // SAFETY: The proposed rectangle is writable and no hints dictionary is passed.
    let source =
        unsafe { icon.CGImageForProposedRect_context_hints(&mut proposal, Some(&graphics), None) }?;
    let (width, height) = (
        CGImage::width(Some(&source)),
        CGImage::height(Some(&source)),
    );
    if width == 0 || height == 0 {
        return None;
    }
    let scale = EDGE as f64 / width.max(height) as f64;
    let size = NSSize::new(width as f64 * scale, height as f64 * scale);
    let destination = NSRect::new(
        NSPoint::new(
            (EDGE as f64 - size.width) / 2.0,
            (EDGE as f64 - size.height) / 2.0,
        ),
        size,
    );
    CGContext::clear_rect(Some(&bitmap), bounds);
    CGContext::set_interpolation_quality(Some(&bitmap), CGInterpolationQuality::High);
    CGContext::draw_image(Some(&bitmap), destination, Some(&source));
    CGContext::flush(Some(&bitmap));

    let data = CGBitmapContextGetData(Some(&bitmap)).cast::<u8>();
    if data.is_null() {
        return None;
    }
    // SAFETY: The live bitmap owns stride * EDGE initialized bytes. It is not being drawn into.
    let rgba = unsafe { std::slice::from_raw_parts(data, stride * EDGE) };
    if !rgba.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0) {
        return None;
    }
    Some(ColorImage::from_rgba_premultiplied([EDGE, EDGE], rgba))
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::AnyThread;
    use objc2_foundation::NSData;

    #[test]
    fn offscreen_raster_preserves_rgba_and_vertical_order() {
        // A 2×2 PNG with a half-transparent red top row and an opaque blue bottom row.
        let png = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x72, 0xb6, 0x0d, 0x24, 0x00, 0x00, 0x00, 0x15, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xd0, 0x00, 0xc2, 0x0c, 0x0c, 0x0c, 0xff, 0xff, 0x83,
            0x30, 0x00, 0x37, 0xe6, 0x06, 0xfb, 0x4d, 0xcb, 0x2f, 0x40, 0x00, 0x00, 0x00, 0x00,
            0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        autoreleasepool(|_| {
            let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(&png)).unwrap();
            let raster = render(&image).unwrap();
            assert_eq!(raster.size, [64, 64]);
            let top = raster[(32, 16)];
            let bottom = raster[(32, 48)];
            assert!(top.r() > top.b() && (120..=136).contains(&top.a()));
            assert!(bottom.b() > bottom.r() && bottom.a() == 255);
        });
    }
}
