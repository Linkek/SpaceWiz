#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod treemap;
mod volumes;

use std::path::PathBuf;

use eframe::egui;
use spacewiz::scanner;

fn main() -> eframe::Result {
    let initial_scan = std::env::args_os().nth(1).map(PathBuf::from).map(|path| {
        let scan = scanner::ScanHandle::start(
            path.clone(),
            scanner::ScanOptions {
                stay_on_filesystem: true,
                ..Default::default()
            },
        );
        (path, scan)
    });
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("org.spacewiz.SpaceWiz")
            .with_title(concat!("SpaceWiz ", env!("CARGO_PKG_VERSION")))
            .with_inner_size([1240.0, 800.0])
            .with_min_inner_size([790.0, 540.0])
            .with_icon(app_icon()),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };

    eframe::run_native(
        "SpaceWiz",
        native_options,
        Box::new(move |cc| Ok(Box::new(app::SpaceWizApp::new(&cc.egui_ctx, initial_scan)))),
    )
}

fn app_icon() -> egui::IconData {
    const SIZE: usize = 64;
    let mut rgba = vec![0; SIZE * SIZE * 4];
    for (x_min, y_min, x_max, y_max, color) in [
        (3, 3, 61, 61, [18, 25, 36, 255]),
        (11, 11, 37, 53, [80, 217, 168, 255]),
        (40, 11, 53, 34, [112, 165, 250, 255]),
        (40, 37, 53, 53, [246, 180, 95, 255]),
    ] {
        for y in y_min..y_max {
            for x in x_min..x_max {
                let i = (y * SIZE + x) * 4;
                rgba[i..i + 4].copy_from_slice(&color);
            }
        }
    }
    egui::IconData {
        rgba,
        width: SIZE as u32,
        height: SIZE as u32,
    }
}
