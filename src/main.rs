#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod app_icon_cache;
mod apps_ui;
mod cache_catalog;
mod cleaner;
mod cleaner_ui;
mod file_manager;
mod finder;
mod icons;
mod installed;
mod network_locations;
mod treemap;
mod volumes;
#[cfg(target_os = "windows")]
mod windows_wheel;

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
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/spacewiz.png"))
                    .expect("valid bundled SpaceWiz icon"),
            ),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };

    eframe::run_native(
        "SpaceWiz",
        native_options,
        Box::new(move |cc| Ok(Box::new(app::SpaceWizApp::new(&cc.egui_ctx, initial_scan)))),
    )
}
