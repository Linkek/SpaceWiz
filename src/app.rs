use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, FontId, RichText, Sense, Stroke, Vec2};

use crate::scanner::{NodeKind, ScanHandle, ScanOptions, ScanTree};
use crate::treemap::{self, REMAINDER_ID};
use crate::volumes::{self, Volume};

const BG: Color32 = Color32::from_rgb(17, 21, 28);
const PANEL: Color32 = Color32::from_rgb(23, 28, 37);
const SURFACE: Color32 = Color32::from_rgb(30, 36, 47);
const LINE: Color32 = Color32::from_rgb(45, 54, 67);
const TEXT: Color32 = Color32::from_rgb(235, 239, 244);
const MUTED: Color32 = Color32::from_rgb(142, 154, 171);
const ACCENT: Color32 = Color32::from_rgb(111, 226, 189);

#[derive(Clone)]
struct Entry {
    id: usize,
    name: String,
    kind: NodeKind,
    bytes: u64,
    files: u64,
}

enum MapTarget {
    Entry(Entry),
    Group { bytes: u64, items: usize },
}

struct MapRegion {
    rect: egui::Rect,
    target: MapTarget,
}

struct MapLayout {
    bounds: egui::Rect,
    tiles: Vec<treemap::Tile>,
    previews: HashMap<usize, Vec<PreviewTile>>,
}

struct PreviewTile {
    bounds: egui::Rect,
    label: String,
    color: Color32,
}

#[derive(Debug, PartialEq, Eq)]
enum MapAction {
    Enter(usize),
    Select(usize),
}

fn map_hit(regions: &[MapRegion], position: egui::Pos2) -> Option<&MapRegion> {
    // Only current-level tiles are interactive. Previews belong to their folder.
    regions.iter().find(|region| region.rect.contains(position))
}

fn map_action(entry: &Entry) -> MapAction {
    if entry.kind == NodeKind::Directory {
        MapAction::Enter(entry.id)
    } else {
        MapAction::Select(entry.id)
    }
}

#[derive(Default)]
struct View {
    entries: Vec<Entry>,
    crumbs: Vec<(usize, String)>,
    bytes: u64,
    files: u64,
    errors: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ViewProgress {
    files: u64,
    directories: u64,
    links: u64,
    errors: u64,
    mounts: u64,
    finished: bool,
}

pub struct SpaceWizApp {
    scan: Option<ScanHandle>,
    path_input: String,
    current: usize,
    selected: Option<usize>,
    view: View,
    filter: String,
    filtered: Vec<usize>,
    last_refresh: Instant,
    last_progress: Option<ViewProgress>,
    picker: Option<Receiver<Option<PathBuf>>>,
    message: Option<String>,
    show_errors: bool,
    show_map: bool,
    recent: Vec<PathBuf>,
    map_cache: Option<MapLayout>,
    map_context_entry: Option<Entry>,
    volumes: Vec<Volume>,
    volume_discovery: Option<Receiver<Vec<Volume>>>,
}

impl SpaceWizApp {
    pub fn new(ctx: &egui::Context, initial_scan: Option<(PathBuf, ScanHandle)>) -> Self {
        ctx.set_visuals(egui::Visuals::dark());
        let mut style = (*ctx.global_style()).clone();
        style.visuals.panel_fill = BG;
        style.visuals.window_fill = PANEL;
        style.visuals.extreme_bg_color = BG;
        style.visuals.faint_bg_color = SURFACE;
        style.visuals.override_text_color = Some(TEXT);
        style.visuals.selection.bg_fill = ACCENT.gamma_multiply(0.25);
        style.visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
        style.visuals.widgets.inactive.bg_fill = SURFACE;
        style.visuals.widgets.inactive.weak_bg_fill = SURFACE;
        style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, LINE);
        style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(43, 55, 66);
        style.visuals.widgets.active.bg_fill = Color32::from_rgb(49, 72, 72);
        style.spacing.item_spacing = Vec2::new(9.0, 9.0);
        style.spacing.button_padding = Vec2::new(12.0, 8.0);
        style
            .text_styles
            .insert(egui::TextStyle::Body, FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Button, FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Small, FontId::proportional(12.0));
        ctx.set_global_style(style);
        let mut app = Self {
            scan: None,
            path_input: String::new(),
            current: 0,
            selected: None,
            view: View::default(),
            filter: String::new(),
            filtered: Vec::new(),
            last_refresh: Instant::now(),
            last_progress: None,
            picker: None,
            message: None,
            show_errors: false,
            show_map: true,
            recent: Vec::new(),
            map_cache: None,
            map_context_entry: None,
            volumes: Vec::new(),
            volume_discovery: None,
        };
        app.discover_volumes(ctx);
        if let Some((path, scan)) = initial_scan {
            app.set_scan(path, scan);
        }
        app
    }

    fn start_scan(&mut self, path: PathBuf) {
        let scan = ScanHandle::start(
            path.clone(),
            ScanOptions {
                stay_on_filesystem: true,
                ..ScanOptions::default()
            },
        );
        self.set_scan(path, scan);
    }

    fn discover_volumes(&mut self, ctx: &egui::Context) {
        if self.volume_discovery.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.volume_discovery = Some(receiver);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(volumes::list());
            ctx.request_repaint();
        });
    }

    fn volume_buttons(&mut self, ui: &mut egui::Ui) {
        let mut selected = None;
        ui.horizontal_wrapped(|ui| {
            for volume in &self.volumes {
                let button = egui::Button::new(RichText::new(&volume.label).strong())
                    .min_size(Vec2::new(108.0, 48.0));
                if ui
                    .add(button)
                    .on_hover_text(format!("Scan entire volume {}", volume.path.display()))
                    .clicked()
                {
                    selected = Some(volume.path.clone());
                }
            }
        });
        if let Some(path) = selected {
            self.start_scan(path);
        }
        if self.volume_discovery.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Finding volumes…");
            });
        } else if self.volumes.is_empty() {
            ui.label(RichText::new("Enter a volume root using Scan path.").color(MUTED));
        }
    }

    fn set_scan(&mut self, path: PathBuf, scan: ScanHandle) {
        if let Some(scan) = &self.scan {
            scan.cancel();
        }
        self.path_input = path.to_string_lossy().into_owned();
        self.recent.retain(|previous| previous != &path);
        self.recent.insert(0, path.clone());
        self.recent.truncate(5);
        self.current = 0;
        self.selected = None;
        self.filter.clear();
        self.view = View::default();
        self.filtered.clear();
        self.message = None;
        self.map_context_entry = None;
        self.last_progress = None;
        self.scan = Some(scan);
        self.refresh_view();
    }

    fn choose_folder(&mut self, ctx: &egui::Context) {
        if self.picker.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.picker = Some(receiver);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let path = rfd::FileDialog::new()
                .set_title("Choose a folder to explore")
                .pick_folder();
            let _ = sender.send(path);
            ctx.request_repaint();
        });
    }

    fn refresh_view(&mut self) {
        let Some(scan) = &self.scan else { return };
        let Ok(tree) = scan.tree.read() else { return };
        let Some(folder) = tree.nodes.get(self.current) else {
            return;
        };
        let make_entry = |id: usize| {
            let node = &tree.nodes[id];
            Entry {
                id,
                name: node.name.to_string_lossy().into_owned(),
                kind: node.kind,
                bytes: node.bytes,
                files: node.files,
            }
        };
        let entries: Vec<Entry> = folder.children.iter().map(|&id| make_entry(id)).collect();
        let mut crumbs = Vec::new();
        let mut ancestor = Some(self.current);
        while let Some(id) = ancestor {
            let node = &tree.nodes[id];
            crumbs.push((id, node.name.to_string_lossy().into_owned()));
            ancestor = node.parent;
        }
        crumbs.reverse();
        self.view = View {
            entries,
            crumbs,
            bytes: folder.bytes,
            files: folder.files,
            errors: tree
                .errors
                .iter()
                .take(100)
                .map(|error| format!("{} — {}", error.path.display(), error.message))
                .collect(),
        };
        drop(tree);
        sort_entries(&mut self.view.entries);
        self.apply_filter();
        self.last_refresh = Instant::now();
    }

    fn apply_filter(&mut self) {
        self.map_cache = None;
        let query = self.filter.to_lowercase();
        self.filtered = self
            .view
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| query.is_empty() || entry.name.to_lowercase().contains(&query))
            .map(|(index, _)| index)
            .collect();
    }

    fn enter(&mut self, id: usize) {
        self.current = id;
        self.selected = None;
        self.filter.clear();
        self.refresh_view();
    }

    fn up(&mut self) {
        let parent = self.view.crumbs.iter().rev().nth(1).map(|&(id, _)| id);
        if let Some(parent) = parent {
            self.enter(parent);
        }
    }

    fn selected_entry(&self) -> Option<(Entry, PathBuf)> {
        let scan = self.scan.as_ref()?;
        let tree = scan.tree.read().ok()?;
        let id = self.selected?;
        let node = tree.nodes.get(id)?;
        Some((
            Entry {
                id,
                name: node.name.to_string_lossy().into_owned(),
                kind: node.kind,
                bytes: node.bytes,
                files: node.files,
            },
            tree.path(id),
        ))
    }

    fn command_bar(&mut self, root_ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::Panel::top("commands")
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(egui::Margin::symmetric(20, 10)),
            )
            .show_inside(root_ui, |ui| {
                ui.horizontal(|ui| {
                    let (logo, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
                    let painter = ui.painter();
                    painter.rect_filled(logo, 5.0, ACCENT);
                    for (offset, size) in [
                        (Vec2::new(4.0, 4.0), Vec2::new(6.0, 14.0)),
                        (Vec2::new(12.0, 4.0), Vec2::splat(6.0)),
                        (Vec2::new(12.0, 12.0), Vec2::splat(6.0)),
                    ] {
                        painter.rect_filled(
                            egui::Rect::from_min_size(logo.min + offset, size),
                            1.5,
                            BG,
                        );
                    }
                    ui.label(RichText::new("SpaceWiz").size(20.0).strong());
                    ui.add_space(12.0);
                    let shortcut = if cfg!(target_os = "macos") {
                        "Cmd+O"
                    } else {
                        "Ctrl+O"
                    };
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Open folder…").color(BG).strong())
                                .fill(ACCENT),
                        )
                        .on_hover_text(format!("Choose a folder ({shortcut})"))
                        .clicked()
                    {
                        self.choose_folder(ctx);
                    }
                    ui.menu_button("Drives", |ui| {
                        ui.set_min_width(220.0);
                        let mut selected = None;
                        for volume in &self.volumes {
                            if ui
                                .button(&volume.label)
                                .on_hover_text(volume.path.display().to_string())
                                .clicked()
                            {
                                selected = Some(volume.path.clone());
                            }
                        }
                        if let Some(path) = selected {
                            self.start_scan(path);
                            ui.close();
                        }
                        if self.volume_discovery.is_some() {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("Finding drives…");
                            });
                        }
                        ui.separator();
                        if ui.button("Refresh drives").clicked() {
                            self.discover_volumes(ctx);
                        }
                    });
                    ui.menu_button("Scan path…", |ui| {
                        ui.set_min_width(360.0);
                        ui.label("Folder, drive root, or network path");
                        let input = ui.add(
                            egui::TextEdit::singleline(&mut self.path_input)
                                .desired_width(360.0)
                                .hint_text("Enter a location"),
                        );
                        let enter = input.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter));
                        let path = self.path_input.trim();
                        let scan = ui
                            .add_enabled(!path.is_empty(), egui::Button::new("Scan location"))
                            .clicked();
                        if !path.is_empty() && (enter || scan) {
                            self.start_scan(PathBuf::from(path));
                            ui.close();
                        }
                    });
                    ui.menu_button("Locations", |ui| {
                        ui.set_min_width(200.0);
                        let mut location = None;
                        if let Some(home) = home_dir()
                            && ui.button("Home folder").clicked()
                        {
                            location = Some(home);
                        }
                        if let Ok(path) = std::env::current_dir()
                            && ui.button("Current folder").clicked()
                        {
                            location = Some(path);
                        }
                        if !self.recent.is_empty() {
                            ui.separator();
                            for path in &self.recent {
                                let name = path
                                    .file_name()
                                    .unwrap_or(path.as_os_str())
                                    .to_string_lossy();
                                if ui
                                    .button(name.as_ref())
                                    .on_hover_text(path.display().to_string())
                                    .clicked()
                                {
                                    location = Some(path.clone());
                                }
                            }
                        }
                        if let Some(path) = location {
                            self.start_scan(path);
                            ui.close();
                        }
                    });
                    if self.scan.is_some() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button("Rescan")
                                .on_hover_text("Rescan the starting location (F5)")
                                .clicked()
                            {
                                self.rescan();
                            }
                        });
                    }
                });
            });
    }

    fn rescan(&mut self) {
        let path = self
            .scan
            .as_ref()
            .and_then(|scan| scan.tree.read().ok().map(|tree| tree.root.clone()));
        if let Some(path) = path {
            self.start_scan(path);
        }
    }

    fn inspector(&mut self, root_ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.selected.is_none() {
            return;
        }
        egui::Panel::right("details")
            .exact_size(255.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(PANEL).inner_margin(16))
            .show_inside(root_ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Item details");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button("Close")
                            .on_hover_text("Close item details (Esc)")
                            .clicked()
                        {
                            self.selected = None;
                        }
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("detail-body")
                    .show(ui, |ui| {
                        self.selection_panel(ui, ctx);
                    });
            });
    }

    fn selection_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some((entry, path)) = self.selected_entry() else {
            return;
        };
        ui.add_space(5.0);
        ui.label(RichText::new(&entry.name).size(16.0).strong());
        ui.label(RichText::new(kind_label(entry.kind)).color(MUTED));
        ui.add_space(8.0);
        ui.label(RichText::new(format_bytes(entry.bytes)).size(29.0).strong());
        if entry.kind == NodeKind::Directory {
            ui.label(RichText::new(format!("{} files", format_count(entry.files))).color(MUTED));
        }
        ui.add_space(9.0);
        ui.label(
            RichText::new(path.display().to_string())
                .size(11.0)
                .color(MUTED),
        );
        ui.add_space(10.0);
        if entry.kind == NodeKind::Directory
            && entry.id != self.current
            && ui.button("Explore folder").clicked()
        {
            self.enter(entry.id);
        }
        if entry.kind == NodeKind::MountPoint {
            ui.label(
                RichText::new("This mounted volume is available as a separate scan.")
                    .size(12.0)
                    .color(MUTED),
            );
            if ui.button("Scan this volume").clicked() {
                self.start_scan(path.clone());
            }
        }
        if ui.button("Show in file manager").clicked()
            && let Err(error) = reveal(
                &path,
                matches!(entry.kind, NodeKind::Directory | NodeKind::MountPoint),
            )
        {
            self.message = Some(error);
        }
        if ui.button("Copy path").clicked() {
            ctx.copy_text(path.to_string_lossy().into_owned());
        }
    }

    fn status_bar(&mut self, root_ui: &mut egui::Ui) {
        egui::Panel::bottom("status")
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(egui::Margin::symmetric(20, 10)),
            )
            .show_inside(root_ui, |ui| {
                ui.horizontal(|ui| {
                    if let Some(scan) = &self.scan {
                        let progress = scan.progress();
                        let (label, color) = if progress.cancelled {
                            ("Cancelled · partial results", MUTED)
                        } else if progress.finished {
                            ("Scan complete", ACCENT)
                        } else {
                            ("Scanning", ACCENT)
                        };
                        if !progress.finished {
                            ui.spinner();
                        }
                        ui.label(RichText::new(label).color(color));
                        ui.label(
                            RichText::new(format!(
                                "{} files  /  {} folders  /  {:.1}s",
                                format_count(progress.files),
                                format_count(progress.directories),
                                progress.elapsed.as_secs_f64()
                            ))
                            .color(MUTED),
                        );
                        if progress.errors > 0
                            && ui
                                .button(
                                    RichText::new(format!("{} issues", progress.errors))
                                        .color(Color32::from_rgb(244, 186, 114)),
                                )
                                .clicked()
                        {
                            self.show_errors = true;
                        }
                        if progress.mounts > 0 {
                            ui.label(RichText::new(format!("{} mounted volumes skipped", progress.mounts)).size(11.0).color(MUTED))
                                .on_hover_text("Each scan stays on its starting filesystem. Select a mounted volume in the list to scan it separately.");
                        }
                        if !progress.finished && ui.small_button("Cancel").clicked() {
                            scan.cancel();
                        }
                    } else {
                        ui.label(RichText::new("Ready to explore").color(MUTED));
                    }
                    if let Some(message) = &self.message {
                        ui.separator();
                        ui.label(RichText::new(message).color(Color32::from_rgb(244, 186, 114)));
                    }
                });
            });
    }

    fn empty(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width();
        ui.add_space((ui.available_height() * 0.13).clamp(20.0, 96.0));
        ui.horizontal(|ui| {
            ui.add_space((width * 0.10).clamp(16.0, 100.0));
            ui.vertical(|ui| {
                ui.label(RichText::new("Scan a drive or folder").size(38.0).strong());
                ui.label(
                    RichText::new("Choose a drive below to scan the entire volume.")
                        .size(16.0)
                        .color(MUTED),
                );
                ui.add_space(22.0);
                self.volume_buttons(ui);
            });
        });
    }

    fn content(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(self.current != 0, egui::Button::new("Up"))
                .on_hover_text("Parent folder (Backspace)")
                .clicked()
            {
                self.up();
            }
            for (index, (id, name)) in self.view.crumbs.clone().iter().enumerate() {
                if index > 0 {
                    ui.label(RichText::new("/").color(MUTED));
                }
                if *id == self.current {
                    ui.label(RichText::new(name).strong());
                } else if ui
                    .add(egui::Button::new(RichText::new(name).color(MUTED)).frame(false))
                    .on_hover_text("Open this parent folder")
                    .clicked()
                {
                    self.enter(*id);
                }
            }
        });
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.show_map, true, "Map")
                .on_hover_text("Click a folder block to open it. Click a file for details.");
            ui.selectable_value(&mut self.show_map, false, "List")
                .on_hover_text("View all entries, including empty files, links and mounted volumes.");
            ui.separator();
            ui.label(RichText::new(format_bytes(self.view.bytes)).strong())
                .on_hover_text("Logical file sizes count each path. Compressed or sparse files may occupy less space.");
            ui.label(RichText::new(format!("{} files", format_count(self.view.files))).color(MUTED));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !self.filter.is_empty() && ui.small_button("Clear").clicked() {
                    self.filter.clear();
                    self.apply_filter();
                }
                let width = ui.available_width().clamp(100.0, 235.0);
                let response = ui.add(egui::TextEdit::singleline(&mut self.filter)
                    .hint_text("Filter this folder…")
                    .desired_width(width));
                if response.changed() {
                    self.apply_filter();
                }
            });
        });
        ui.add_space(5.0);
        if self.show_map {
            let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
            self.map(ui, rect, ctx);
        } else {
            self.file_list(ui, ctx);
        }
    }

    fn build_map_layout(&self, bounds: egui::Rect) -> MapLayout {
        let weights = self
            .filtered
            .iter()
            .map(|&index| (index, self.view.entries[index].bytes));
        let tiles = treemap::layout_iter_limited(weights, bounds.shrink(4.0), 700);
        let mut previews = HashMap::new();
        if let Some(scan) = &self.scan
            && let Ok(tree) = scan.tree.read()
        {
            let mut remaining = 900;
            for tile in &tiles {
                if remaining == 0 {
                    break;
                }
                let Some(entry) = self.view.entries.get(tile.id) else {
                    continue;
                };
                if entry.kind != NodeKind::Directory {
                    continue;
                }
                let bounds = preview_bounds(tile.rect.shrink(2.0), 39.0);
                let mut items = Vec::new();
                let budget = remaining.min(96);
                let mut left = budget;
                collect_previews(&tree, entry.id, bounds, 3, &mut left, &mut items);
                if !items.is_empty() {
                    previews.insert(tile.id, items);
                }
                remaining -= budget - left;
            }
        }
        MapLayout {
            bounds,
            tiles,
            previews,
        }
    }

    fn map(&mut self, ui: &mut egui::Ui, rect: egui::Rect, ctx: &egui::Context) {
        ui.painter().rect_filled(rect, 8.0, PANEL);
        if self
            .map_cache
            .as_ref()
            .is_none_or(|layout| layout.bounds != rect)
        {
            self.map_cache = Some(self.build_map_layout(rect));
        }
        let layout = self.map_cache.as_ref().unwrap();
        if layout.tiles.is_empty() {
            let scanning = !self.last_progress.is_some_and(|progress| progress.finished);
            let text = if !self.filter.is_empty() {
                "No matching items with a non-zero size"
            } else if scanning {
                "Building your storage map…"
            } else {
                "This folder contains no files with a non-zero size"
            };
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                text,
                FontId::proportional(16.0),
                MUTED,
            );
            return;
        }
        let mut regions = Vec::new();
        for tile in &layout.tiles {
            let tile_rect = tile.rect.shrink(2.0);
            if tile_rect.width() < 1.0 || tile_rect.height() < 1.0 {
                continue;
            }
            if tile.id == REMAINDER_ID {
                paint_tile(
                    ui,
                    tile_rect,
                    &format!("{} other items", tile.items),
                    tile.bytes,
                    SURFACE,
                    false,
                    false,
                );
                regions.push(MapRegion {
                    rect: tile_rect,
                    target: MapTarget::Group {
                        bytes: tile.bytes,
                        items: tile.items,
                    },
                });
                continue;
            }
            let Some(entry) = self.view.entries.get(tile.id) else {
                continue;
            };
            let color = entry_color(&entry.name, entry.kind);
            let selected = self.selected == Some(entry.id);
            paint_tile(
                ui,
                tile_rect,
                &entry.name,
                entry.bytes,
                color,
                selected,
                entry.kind == NodeKind::Directory,
            );
            regions.push(MapRegion {
                rect: tile_rect,
                target: MapTarget::Entry(entry.clone()),
            });
            if let Some(previews) = layout.previews.get(&tile.id) {
                for preview in previews {
                    ui.painter().rect_filled(preview.bounds, 2.0, preview.color);
                    if preview.bounds.width() >= 37.0 && preview.bounds.height() >= 16.0 {
                        clipped_text(ui, preview.bounds.shrink(4.0), &preview.label, 11.0, TEXT);
                    }
                }
            }
        }

        // A single egui response owns pointer input. Every part of a folder
        // tile expands it, including its passive content previews.
        let response = ui.interact(rect, ui.id().with("storage_map"), Sense::click());
        let hit = response
            .hover_pos()
            .and_then(|position| map_hit(&regions, position));
        if let Some(region) = hit {
            match &region.target {
                MapTarget::Entry(entry) => {
                    ui.painter().rect_stroke(
                        region.rect,
                        3.0,
                        Stroke::new(2.0_f32, Color32::WHITE),
                        egui::StrokeKind::Inside,
                    );
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    response.clone().on_hover_ui(|ui| {
                        ui.label(RichText::new(&entry.name).strong());
                        ui.label(format!(
                            "{} · {}",
                            format_bytes(entry.bytes),
                            kind_label(entry.kind)
                        ));
                        if entry.kind == NodeKind::Directory {
                            ui.label(format!(
                                "{} files · Click to expand this folder",
                                format_count(entry.files)
                            ));
                        } else {
                            ui.label("Click to inspect");
                        }
                    });
                }
                MapTarget::Group { bytes, items } => {
                    response.clone().on_hover_text(format!(
                        "{} smaller entries · {}\nSwitch to List to see every entry.",
                        format_count(*items as u64),
                        format_bytes(*bytes)
                    ));
                }
            }
        }
        let mut action = None;
        if response.clicked()
            && let Some(MapRegion {
                target: MapTarget::Entry(entry),
                ..
            }) = hit
        {
            action = Some(map_action(entry));
        }
        if response.secondary_clicked() {
            self.map_context_entry = hit.and_then(|region| match &region.target {
                MapTarget::Entry(entry) => Some(entry.clone()),
                MapTarget::Group { .. } => None,
            });
        }
        if let Some(entry) = self.map_context_entry.clone() {
            response.context_menu(|ui| {
                ui.label(RichText::new(&entry.name).strong());
                if entry.kind == NodeKind::Directory && ui.button("Explore folder").clicked() {
                    action = Some(MapAction::Enter(entry.id));
                    ui.close();
                }
                if ui.button("Inspect").clicked() {
                    action = Some(MapAction::Select(entry.id));
                    ui.close();
                }
                if ui.button("Copy path").clicked() {
                    if let Some(scan) = &self.scan
                        && let Ok(tree) = scan.tree.read()
                    {
                        ctx.copy_text(tree.path(entry.id).to_string_lossy().into_owned());
                    }
                    ui.close();
                }
            });
        }
        match action {
            Some(MapAction::Enter(id)) => self.enter(id),
            Some(MapAction::Select(id)) => self.selected = Some(id),
            None => {}
        }
    }

    fn file_list(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (header, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 18.0), Sense::hover());
        let size_x = header.max.x - 252.0;
        let share_x = header.max.x - 148.0;
        let type_x = header.max.x - 76.0;
        for (x, label) in [
            (header.min.x + 30.0, "NAME"),
            (size_x, "SIZE"),
            (share_x, "SHARE"),
            (type_x, "TYPE"),
        ] {
            ui.painter().text(
                egui::pos2(x, header.center().y),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(10.0),
                MUTED,
            );
        }
        ui.separator();
        if self.filtered.is_empty() {
            ui.label(
                RichText::new(if !self.filter.is_empty() {
                    "No items match your filter."
                } else if self.last_progress.is_some_and(|progress| progress.finished) {
                    "No entries found."
                } else {
                    "Discovering entries…"
                })
                .color(MUTED),
            );
            return;
        }
        let mut enter = None;
        let mut select = None;
        egui::ScrollArea::vertical()
            .id_salt("files")
            .auto_shrink([false, false])
            .show_rows(ui, 33.0, self.filtered.len(), |ui, range| {
                for row in range {
                    let entry = &self.view.entries[self.filtered[row]];
                    let (rect, response) = ui
                        .allocate_exact_size(Vec2::new(ui.available_width(), 33.0), Sense::click());
                    if self.selected == Some(entry.id) {
                        ui.painter()
                            .rect_filled(rect, 4.0, ACCENT.gamma_multiply(0.12));
                    } else if response.hovered() {
                        ui.painter().rect_filled(rect, 4.0, SURFACE);
                    }
                    let dot = egui::Rect::from_min_size(
                        rect.min + Vec2::new(10.0, 11.0),
                        Vec2::splat(10.0),
                    );
                    ui.painter().rect_filled(
                        dot,
                        if entry.kind == NodeKind::Directory {
                            2.0
                        } else {
                            5.0
                        },
                        entry_color(&entry.name, entry.kind),
                    );
                    let name_rect = egui::Rect::from_min_max(
                        rect.min + Vec2::new(30.0, 7.0),
                        egui::pos2(size_x - 8.0, rect.max.y),
                    );
                    clipped_text(ui, name_rect, &entry.name, 13.0, TEXT);
                    ui.painter().text(
                        egui::pos2(size_x, rect.center().y),
                        Align2::LEFT_CENTER,
                        format_bytes(entry.bytes),
                        FontId::proportional(12.0),
                        TEXT,
                    );
                    let share = if self.view.bytes > 0 {
                        100.0 * entry.bytes as f64 / self.view.bytes as f64
                    } else {
                        0.0
                    };
                    ui.painter().text(
                        egui::pos2(share_x, rect.center().y),
                        Align2::LEFT_CENTER,
                        format!("{share:.1}%"),
                        FontId::proportional(12.0),
                        MUTED,
                    );
                    ui.painter().text(
                        egui::pos2(type_x, rect.center().y),
                        Align2::LEFT_CENTER,
                        kind_label(entry.kind),
                        FontId::proportional(11.0),
                        MUTED,
                    );
                    if response.clicked() {
                        select = Some(entry.id);
                    }
                    if response.double_clicked() && entry.kind == NodeKind::Directory {
                        enter = Some(entry.id);
                    }
                    response.on_hover_text(&entry.name).context_menu(|ui| {
                        if entry.kind == NodeKind::Directory
                            && ui.button("Explore folder").clicked()
                        {
                            enter = Some(entry.id);
                            ui.close();
                        }
                        if ui.button("Copy path").clicked() {
                            if let Some(scan) = &self.scan
                                && let Ok(tree) = scan.tree.read()
                            {
                                ctx.copy_text(tree.path(entry.id).to_string_lossy().into_owned());
                            }
                            ui.close();
                        }
                    });
                }
            });
        if let Some(id) = select {
            self.selected = Some(id);
        }
        if let Some(id) = enter {
            self.enter(id);
        }
    }
}

impl eframe::App for SpaceWizApp {
    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = &root_ui.ctx().clone();
        if let Some(receiver) = &self.volume_discovery {
            match receiver.try_recv() {
                Ok(volumes) => {
                    self.volumes = volumes;
                    self.volume_discovery = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.volume_discovery = None,
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
        }
        if let Some(receiver) = &self.picker {
            match receiver.try_recv() {
                Ok(path) => {
                    self.picker = None;
                    if let Some(path) = path {
                        self.start_scan(path);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => self.picker = None,
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
        }
        if ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::O)) {
            self.choose_folder(ctx);
        }
        if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::F5)) {
            self.rescan();
        }
        if !ctx.egui_wants_keyboard_input()
            && ctx.input(|input| input.key_pressed(egui::Key::Backspace))
        {
            self.up();
        }
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.selected = None;
        }
        if let Some(scan) = &self.scan {
            let progress = scan.progress();
            let marker = ViewProgress {
                files: progress.files,
                directories: progress.directories,
                links: progress.links,
                errors: progress.errors,
                mounts: progress.mounts,
                finished: progress.finished,
            };
            if Some(marker) != self.last_progress
                && (progress.finished
                    || self.view.entries.is_empty()
                    || self.last_refresh.elapsed() > Duration::from_millis(300))
            {
                self.last_progress = Some(marker);
                self.refresh_view();
            }
            if !progress.finished {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        self.status_bar(root_ui);
        self.command_bar(root_ui, ctx);
        self.inspector(root_ui, ctx);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(20, 10)),
            )
            .show_inside(root_ui, |ui| {
                if self.scan.is_none() {
                    self.empty(ui);
                } else {
                    self.content(ui, ctx);
                }
            });
        egui::Window::new("Scan issues").open(&mut self.show_errors).default_width(650.0).show(ctx, |ui| {
            ui.label("Some entries could not be inspected. Results include every accessible entry found.");
            ui.add_space(8.0);
            egui::ScrollArea::vertical().max_height(380.0).show(ui, |ui| {
                for error in &self.view.errors { ui.label(RichText::new(error).size(12.0).color(MUTED)); ui.separator(); }
            });
            ui.label(RichText::new("Showing up to 100 recorded issues.").size(11.0).color(MUTED));
        });
    }
}

impl Drop for SpaceWizApp {
    fn drop(&mut self) {
        if let Some(scan) = &self.scan {
            scan.cancel();
        }
    }
}

fn sort_entries(entries: &mut [Entry]) {
    entries.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
}

fn clipped_text(ui: &egui::Ui, rect: egui::Rect, text: &str, size: f32, color: Color32) {
    ui.painter()
        .with_clip_rect(rect.intersect(ui.clip_rect()))
        .text(
            rect.min,
            Align2::LEFT_TOP,
            text,
            FontId::proportional(size),
            color,
        );
}

fn paint_tile(
    ui: &egui::Ui,
    rect: egui::Rect,
    name: &str,
    bytes: u64,
    color: Color32,
    selected: bool,
    directory: bool,
) {
    ui.painter().rect_filled(
        rect,
        4.0,
        color.gamma_multiply(if directory { 0.67 } else { 0.83 }),
    );
    if selected {
        ui.painter().rect_stroke(
            rect,
            4.0,
            Stroke::new(2.0_f32, ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    if rect.width() > 48.0 && rect.height() > 23.0 {
        clipped_text(
            ui,
            egui::Rect::from_min_max(rect.min + Vec2::new(9.0, 7.0), rect.max - Vec2::splat(5.0)),
            name,
            13.0,
            Color32::WHITE,
        );
    }
    if rect.width() > 60.0 && rect.height() > 43.0 {
        clipped_text(
            ui,
            egui::Rect::from_min_max(rect.min + Vec2::new(9.0, 25.0), rect.max - Vec2::splat(5.0)),
            &format_bytes(bytes),
            10.0,
            Color32::from_white_alpha(185),
        );
    }
}

fn preview_bounds(tile: egui::Rect, header: f32) -> egui::Rect {
    egui::Rect::from_min_max(
        tile.min + Vec2::new(4.0, header),
        tile.max - Vec2::splat(4.0),
    )
}

fn collect_previews(
    tree: &ScanTree,
    folder: usize,
    bounds: egui::Rect,
    depth: usize,
    budget: &mut usize,
    output: &mut Vec<PreviewTile>,
) {
    if depth == 0 || *budget == 0 || bounds.width() < 42.0 || bounds.height() < 22.0 {
        return;
    }

    let weights = tree.nodes[folder]
        .children
        .iter()
        .map(|&id| (id, tree.nodes[id].bytes));
    let slots = ((bounds.area() / 1550.0) as usize)
        .clamp(2, 18)
        .min(*budget);
    let tiles = treemap::layout_iter_limited(weights, bounds, slots);
    // Reserve room for siblings before exploring another level.
    *budget -= tiles.len();
    for tile in tiles {
        let bounds = tile.rect.shrink(1.0);
        if bounds.width() < 2.0 || bounds.height() < 2.0 {
            continue;
        }
        if tile.id == REMAINDER_ID {
            output.push(PreviewTile {
                bounds,
                label: format!("+{} more", format_count(tile.items as u64)),
                color: SURFACE,
            });
            continue;
        }
        let node = &tree.nodes[tile.id];
        let label = node.name.to_string_lossy().into_owned();
        let color =
            entry_color(&label, node.kind).gamma_multiply(if node.is_dir() { 0.72 } else { 0.9 });
        output.push(PreviewTile {
            bounds,
            label,
            color,
        });
        if node.is_dir() {
            collect_previews(
                tree,
                tile.id,
                preview_bounds(bounds, 20.0),
                depth - 1,
                budget,
                output,
            );
        }
    }
}

fn entry_color(name: &str, kind: NodeKind) -> Color32 {
    if kind == NodeKind::Symlink {
        return Color32::from_rgb(168, 139, 206);
    }
    let extension = Path::new(name)
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    match extension.as_str() {
        "mp4" | "mkv" | "mov" | "avi" | "webm" => Color32::from_rgb(162, 107, 171),
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "raw" => Color32::from_rgb(90, 139, 189),
        "zip" | "7z" | "rar" | "gz" | "tar" | "iso" => Color32::from_rgb(184, 133, 85),
        "mp3" | "wav" | "flac" | "ogg" | "m4a" => Color32::from_rgb(158, 117, 153),
        "rs" | "js" | "ts" | "py" | "go" | "cpp" | "c" | "h" | "json" | "toml" => {
            Color32::from_rgb(74, 152, 144)
        }
        "pdf" | "doc" | "docx" | "txt" | "md" | "xlsx" => Color32::from_rgb(143, 148, 106),
        _ => {
            let colors = [
                Color32::from_rgb(61, 133, 134),
                Color32::from_rgb(75, 120, 157),
                Color32::from_rgb(118, 110, 156),
                Color32::from_rgb(129, 128, 98),
                Color32::from_rgb(156, 112, 103),
                Color32::from_rgb(77, 142, 117),
            ];
            let hash = name.bytes().fold(0usize, |hash, byte| {
                hash.wrapping_mul(31).wrapping_add(byte as usize)
            });
            colors[hash % colors.len()]
        }
    }
}

fn kind_label(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Directory => "Folder",
        NodeKind::File => "File",
        NodeKind::Symlink => "Link",
        NodeKind::Other => "Special",
        NodeKind::Unreadable => "Unreadable",
        NodeKind::MountPoint => "Volume",
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let exponent = ((bytes as f64).log(1024.0).floor() as usize).min(UNITS.len() - 1);
    format!(
        "{:.1} {}",
        bytes as f64 / 1024_f64.powi(exponent as i32),
        UNITS[exponent]
    )
}

fn format_count(count: u64) -> String {
    let digits = count.to_string();
    let mut formatted = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(ch);
    }
    formatted
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

fn reveal(path: &Path, directory: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let result = {
        let mut command = std::process::Command::new("explorer.exe");
        if directory {
            command.arg(path);
        } else {
            command.arg(format!("/select,{}", path.display()));
        }
        command.spawn()
    };
    #[cfg(target_os = "macos")]
    let result = {
        let mut command = std::process::Command::new("open");
        if !directory {
            command.arg("-R");
        }
        command.arg(path).spawn()
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let result = std::process::Command::new("xdg-open")
        .arg(if directory {
            path
        } else {
            path.parent().unwrap_or(path)
        })
        .spawn();
    result
        .map(|_| ())
        .map_err(|error| format!("Could not open file manager — {error}"))
}

#[cfg(test)]
mod map_interaction_tests {
    use super::*;

    fn region(id: usize, kind: NodeKind, min: [f32; 2], max: [f32; 2]) -> MapRegion {
        MapRegion {
            rect: egui::Rect::from_min_max(min.into(), max.into()),
            target: MapTarget::Entry(Entry {
                id,
                name: format!("entry-{id}"),
                kind,
                bytes: 100,
                files: 1,
            }),
        }
    }

    fn fixture() -> Vec<MapRegion> {
        vec![
            region(10, NodeKind::Directory, [0.0, 0.0], [300.0, 250.0]),
            region(13, NodeKind::File, [305.0, 0.0], [400.0, 250.0]),
        ]
    }

    fn action_at(regions: &[MapRegion], position: [f32; 2]) -> Option<MapAction> {
        match &map_hit(regions, position.into())?.target {
            MapTarget::Entry(entry) => Some(map_action(entry)),
            MapTarget::Group { .. } => None,
        }
    }

    #[test]
    fn entire_folder_tile_including_nested_previews_expands_containing_folder() {
        let regions = fixture();
        assert_eq!(
            action_at(&regions, [70.0, 100.0]),
            Some(MapAction::Enter(10))
        );
        assert_eq!(
            action_at(&regions, [70.0, 20.0]),
            Some(MapAction::Enter(10))
        );
        assert_eq!(
            action_at(&regions, [148.0, 100.0]),
            Some(MapAction::Enter(10))
        );
        assert_eq!(
            action_at(&regions, [200.0, 100.0]),
            Some(MapAction::Enter(10))
        );
    }

    #[test]
    fn current_level_files_inspect_and_children_activate_after_expansion() {
        let regions = fixture();
        assert_eq!(
            action_at(&regions, [350.0, 100.0]),
            Some(MapAction::Select(13))
        );
        assert_eq!(action_at(&regions, [500.0, 100.0]), None);

        let expanded = vec![
            region(11, NodeKind::Directory, [0.0, 0.0], [200.0, 250.0]),
            region(12, NodeKind::File, [205.0, 0.0], [400.0, 250.0]),
        ];
        assert_eq!(
            action_at(&expanded, [70.0, 100.0]),
            Some(MapAction::Enter(11))
        );
        assert_eq!(
            action_at(&expanded, [300.0, 100.0]),
            Some(MapAction::Select(12))
        );
    }

    #[test]
    fn combined_small_entries_do_not_activate_an_unrelated_folder() {
        let regions = [MapRegion {
            rect: egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::splat(100.0)),
            target: MapTarget::Group {
                bytes: 100,
                items: 20,
            },
        }];
        assert_eq!(action_at(&regions, [50.0, 50.0]), None);
    }

    #[test]
    fn rendered_map_expands_one_folder_per_click_and_then_inspects_a_file() {
        use std::{fs, time::SystemTime};

        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("spacewiz-click-{}-{unique}", std::process::id()));
        let outer = root.join("Outer");
        let inner = outer.join("Inner");
        let file = inner.join("file.bin");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outer).unwrap();
        fs::create_dir(&inner).unwrap();
        fs::write(&file, [1, 2, 3]).unwrap();
        let scan = ScanHandle::start(root.clone(), ScanOptions::default());
        scan.wait();
        fs::remove_file(&file).unwrap();
        fs::remove_dir(&inner).unwrap();
        fs::remove_dir(&outer).unwrap();
        fs::remove_dir(&root).unwrap();

        let ctx = egui::Context::default();
        let mut app = SpaceWizApp::new(&ctx, Some((root.clone(), scan)));
        let draw = |app: &mut SpaceWizApp, time, events| {
            let _output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(900.0, 600.0),
                    )),
                    events,
                    time: Some(time),
                    ..Default::default()
                },
                |ui| app.content(ui, &ctx),
            );
        };
        let click_center = |app: &mut SpaceWizApp, time| {
            draw(app, time, Vec::new());
            let map = app.map_cache.as_ref().unwrap().bounds;
            assert!(map.height() > 500.0);
            let pos = map.center();
            for (offset, pressed) in [(0.01, true), (0.02, false)] {
                draw(
                    app,
                    time + offset,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        let location = |app: &SpaceWizApp| {
            app.scan
                .as_ref()
                .unwrap()
                .tree
                .read()
                .unwrap()
                .path(app.current)
        };

        draw(&mut app, 0.5, Vec::new());
        let previews = &app.map_cache.as_ref().unwrap().previews;
        assert!(
            previews
                .values()
                .flatten()
                .any(|tile| tile.label == "Inner")
        );
        assert!(
            previews
                .values()
                .flatten()
                .any(|tile| tile.label == "file.bin")
        );

        click_center(&mut app, 1.0);
        assert_eq!(location(&app), outer);
        click_center(&mut app, 2.0);
        assert_eq!(location(&app), inner);
        click_center(&mut app, 3.0);
        assert_eq!(location(&app), inner);
        assert_eq!(app.selected_entry().unwrap().1, file);

        app.up();
        assert_eq!(location(&app), outer);
        app.show_map = false;
        draw(&mut app, 4.0, Vec::new());
        assert!(app.map_cache.is_none());
    }
}
