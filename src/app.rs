use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    Arc, RwLock,
    mpsc::{self, Receiver},
};
use std::time::{Duration, Instant};

use crate::file_manager::reveal;
use eframe::egui::{self, Align2, Color32, FontId, RichText, Sense, Stroke, Vec2};

use crate::apps_ui::InstalledAppsUi;
use crate::cleaner_ui::CleanerUi;
use crate::icons::{self, Icon};
use crate::network_locations::{NetworkLocations, same_location, validate_location};
use crate::scan_resume::ScanResume;
#[cfg(test)]
use crate::scanner::ScanOptions;
use crate::scanner::live::{ScanSnapshot, WatchHandle, WatchStatus};
use crate::scanner::{ChildSizes, NodeKind, ScanHandle, ScanTree};
use crate::treemap::{self, REMAINDER_ID};
use crate::volumes::{self, Capacity, Volume};

use wiz_ui::{ACCENT, BG, LINE, MUTED, PANEL, SURFACE, TEXT};
pub(crate) use wiz_ui::{CONTROL_HEIGHT, text_edit as control_text_edit};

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
    regions: Vec<MapRegion>,
    previews: HashMap<usize, Vec<PreviewTile>>,
}

struct PreviewTile {
    bounds: egui::Rect,
    label: String,
    color: Color32,
    kind: NodeKind,
    bytes: u64,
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

const WIDE_VIEW: usize = 4096;
const SNAPSHOT_BATCH: usize = 1024;

#[derive(Default)]
struct View {
    entries: Arc<Vec<Entry>>,
    crumbs: Vec<(usize, String)>,
    bytes: u64,
    files: u64,
    positive: usize,
    weight: u128,
    path: Option<PathBuf>,
}

impl View {
    fn header(tree: &ScanTree, id: usize) -> Self {
        let mut crumbs = Vec::new();
        let mut ancestor = Some(id);
        while let Some(parent) = ancestor {
            let node = &tree.nodes[parent];
            crumbs.push((parent, node.name.to_string_lossy().into_owned()));
            ancestor = node.parent;
        }
        crumbs.reverse();
        Self {
            crumbs,
            bytes: tree.nodes[id].bytes,
            files: tree.nodes[id].files,
            path: Some(tree.path(id)),
            entries: Arc::default(),
            positive: 0,
            weight: 0,
        }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        if self.entries.len() > WIDE_VIEW {
            // This also covers a completed worker result discarded by navigation.
            let entries = std::mem::take(&mut self.entries);
            std::thread::spawn(move || drop(entries));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ViewProgress {
    files: u64,
    bytes: u64,
    children: usize,
    kind: NodeKind,
    reclassifications: u64,
    finished: bool,
}

impl ViewProgress {
    fn new(tree: &ScanTree, id: usize, finished: bool) -> Self {
        let folder = &tree.nodes[id];
        Self {
            files: folder.files,
            bytes: folder.bytes,
            children: folder.children.len(),
            kind: folder.kind,
            reclassifications: tree.reclassifications.get(&id).copied().unwrap_or_default(),
            finished,
        }
    }
}

struct Pending<T> {
    stop: Arc<AtomicBool>,
    result: Receiver<T>,
}

impl<T: Send + 'static> Pending<T> {
    fn spawn(
        ctx: &egui::Context,
        run: impl FnOnce(&AtomicBool) -> Option<T> + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let ctx = ctx.clone();
        let (sender, result) = mpsc::channel();
        std::thread::spawn(move || {
            if let Some(value) = run(&flag)
                && sender.send(value).is_ok()
            {
                ctx.request_repaint();
            }
        });
        Self { stop, result }
    }
}

impl<T> Drop for Pending<T> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct FilterRows {
    // All entries are already sorted. An empty query needs no index array.
    matches: Option<Vec<usize>>,
    count: usize,
    positive: usize,
    weight: u128,
}

impl FilterRows {
    fn index(&self, row: usize) -> usize {
        self.matches.as_ref().map_or(row, |indices| indices[row])
    }

    fn search(entries: &[Entry], query: &str, stop: &AtomicBool) -> Option<Self> {
        let mut rows = FilterRows::default();
        let mut matches = Vec::new();
        for (start, batch) in entries.chunks(SNAPSHOT_BATCH).enumerate() {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            for (offset, entry) in batch.iter().enumerate() {
                if crate::finder::rank(&entry.name, query).is_some() {
                    matches.push(start * SNAPSHOT_BATCH + offset);
                    rows.positive += usize::from(entry.bytes > 0);
                    rows.weight += u128::from(entry.bytes);
                }
            }
        }
        rows.count = matches.len();
        rows.matches = Some(matches);
        Some(rows)
    }
}

fn read_view(
    tree: &RwLock<ScanTree>,
    id: usize,
    marker: ViewProgress,
    stop: &AtomicBool,
    blocking: bool,
) -> Option<View> {
    let read = || {
        if blocking {
            tree.read().ok()
        } else {
            tree.try_read().ok()
        }
    };
    let initial = read()?;
    if !initial.contains(id) {
        return None;
    }
    let mut view = View::header(&initial, id);
    drop(initial);
    let single = id == 0 && marker.kind != NodeKind::Directory && marker.finished;
    let length = if single { 1 } else { marker.children };
    let mut entries = Vec::with_capacity(length);
    let mut files = 0u64;
    for start in (0..length).step_by(SNAPSHOT_BATCH) {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let batch = read()?;
        if marker.finished && ViewProgress::new(&batch, id, true) != marker {
            return None;
        }
        for index in start..(start + SNAPSHOT_BATCH).min(length) {
            let child = if single {
                id
            } else {
                *batch.nodes[id].children.get(index)?
            };
            let node = &batch.nodes[child];
            entries.push(Entry {
                id: child,
                name: node.name.to_string_lossy().into_owned(),
                kind: node.kind,
                bytes: node.bytes,
                files: node.files,
            });
            files = files.saturating_add(node.files);
            view.positive += usize::from(node.bytes > 0);
            view.weight += u128::from(node.bytes);
        }
    }
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    sort_entries(&mut entries);
    view.bytes = view.weight.min(u128::from(u64::MAX)) as u64;
    view.files = files;
    view.entries = Arc::new(entries);
    Some(view)
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Workspace {
    #[default]
    Explorer,
    Cleaner,
    Apps,
}

struct Navigation {
    locations: Vec<usize>,
    cursor: usize,
}

impl Default for Navigation {
    fn default() -> Self {
        Self {
            locations: vec![0],
            cursor: 0,
        }
    }
}

impl Navigation {
    fn visit(&mut self, id: usize) {
        if self.locations[self.cursor] == id {
            return;
        }
        self.locations.truncate(self.cursor + 1);
        self.locations.push(id);
        self.cursor += 1;
    }

    fn back(&mut self) -> Option<usize> {
        self.cursor = self.cursor.checked_sub(1)?;
        Some(self.locations[self.cursor])
    }

    fn forward(&mut self) -> Option<usize> {
        if self.cursor + 1 >= self.locations.len() {
            return None;
        }
        self.cursor += 1;
        Some(self.locations[self.cursor])
    }

    fn retain_folders(&mut self, tree: &ScanTree, current: usize) {
        self.remap(current, |id| {
            (id == 0 || (tree.contains(id) && tree.nodes[id].is_dir())).then_some(id)
        });
    }

    fn remap(&mut self, current: usize, mut change: impl FnMut(usize) -> Option<usize>) {
        let mut cursor = 0;
        let mut index = 0;
        self.locations.retain_mut(|id| {
            let keep = change(*id).map(|mapped| *id = mapped).is_some();
            if keep && index < self.cursor {
                cursor += 1;
            }
            index += 1;
            keep
        });
        if self.locations.get(cursor) != Some(&current) {
            if cursor > 0 && self.locations.get(cursor - 1) == Some(&current) {
                cursor -= 1;
            } else {
                self.locations.insert(cursor, current);
            }
        }
        self.cursor = cursor;
    }
}

fn surviving_folder(tree: &ScanTree, mut id: usize) -> usize {
    while let Some(node) = tree.nodes.get(id) {
        if id == 0 || node.is_dir() {
            return id;
        }
        id = node.parent.unwrap_or(0);
    }
    0
}

#[derive(Default)]
struct NetworkLocationDraft {
    path: String,
    error: Option<String>,
    focus_path: bool,
}

struct NetworkDriveCard {
    volume: Volume,
    saved_shortcut: Option<PathBuf>,
}

enum VolumeUpdate {
    Roots(Vec<Volume>),
    Capacity { index: usize, capacity: Capacity },
}

fn stream_volumes(
    volumes: Vec<Volume>,
    mut query: impl FnMut(&Path) -> Option<Capacity>,
    mut send: impl FnMut(VolumeUpdate) -> bool,
) {
    let local: Vec<_> = volumes
        .iter()
        .enumerate()
        .filter(|(_, volume)| !volume.is_network && volume.capacity.is_none())
        .map(|(index, volume)| (index, volume.path.clone()))
        .collect();
    // Roots are selectable before any statistics query. Subsequent messages
    // refer to indices in this single, ordered discovery stream.
    if !send(VolumeUpdate::Roots(volumes)) {
        return;
    }
    for (index, path) in local {
        if let Some(capacity) = query(&path)
            && !send(VolumeUpdate::Capacity { index, capacity })
        {
            break;
        }
    }
}

pub struct SpaceWizApp {
    scan: Option<ScanHandle>,
    watch: Option<WatchHandle>,
    watch_status: Option<WatchStatus>,
    watch_revision: u64,
    scan_resume: ScanResume,
    resume_close_deadline: Option<Instant>,
    path_input: String,
    current: usize,
    selected: Option<usize>,
    selected_row_hint: Option<usize>,
    view: View,
    filter: String,
    filtered: FilterRows,
    view_job: Option<Pending<View>>,
    filter_job: Option<Pending<FilterRows>>,
    ctx: egui::Context,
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
    volume_discovery: Option<Receiver<VolumeUpdate>>,
    network_locations: NetworkLocations,
    network_locations_loading: Option<Receiver<NetworkLocations>>,
    network_drives: Vec<NetworkDriveCard>,
    network_draft: Option<NetworkLocationDraft>,
    network_notice: Option<String>,
    scan_path_error: Option<String>,
    workspace: Workspace,
    cleaner: CleanerUi,
    apps: InstalledAppsUi,
    navigation: Navigation,
    show_scan_dialog: bool,
    focus_filter: bool,
    reveal_result: Option<Receiver<Result<(), String>>>,
    finder: crate::finder::Finder,
}

impl SpaceWizApp {
    pub fn new_desktop(ctx: &egui::Context, explicit_scan: Option<PathBuf>) -> Self {
        let mut app = Self::build(ctx);
        let repaint = ctx.clone();
        app.scan_resume = ScanResume::start(explicit_scan.is_none(), move || {
            repaint.request_repaint();
        });
        let (sender, receiver) = mpsc::channel();
        let repaint = ctx.clone();
        let worker = std::thread::Builder::new()
            .name("spacewiz-network-settings".into())
            .spawn(move || {
                let _ = sender.send(NetworkLocations::load());
                repaint.request_repaint();
            });
        if worker.is_ok() {
            app.network_locations_loading = Some(receiver);
        } else {
            app.network_notice = Some("Could not start loading saved network locations.".into());
        }
        if let Some(path) = explicit_scan {
            app.begin_scan(path);
        }
        app
    }

    #[cfg(test)]
    pub fn new(ctx: &egui::Context, initial_scan: Option<(PathBuf, ScanHandle)>) -> Self {
        let mut app = Self::build(ctx);
        app.network_locations = NetworkLocations::load();
        app.refresh_network_drives();
        if let Some((path, scan)) = initial_scan {
            app.set_scan(path, scan);
        }
        app
    }

    fn build(ctx: &egui::Context) -> Self {
        wiz_ui::configure(ctx);
        let mut app = Self {
            scan: None,
            watch: None,
            watch_status: None,
            watch_revision: 0,
            scan_resume: ScanResume::default(),
            resume_close_deadline: None,
            path_input: String::new(),
            current: 0,
            selected: None,
            selected_row_hint: None,
            view: View::default(),
            filter: String::new(),
            filtered: FilterRows::default(),
            view_job: None,
            filter_job: None,
            ctx: ctx.clone(),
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
            network_locations: NetworkLocations::default(),
            network_locations_loading: None,
            network_drives: Vec::new(),
            network_draft: None,
            network_notice: None,
            scan_path_error: None,
            workspace: Workspace::Explorer,
            cleaner: CleanerUi::default(),
            apps: InstalledAppsUi::default(),
            navigation: Navigation::default(),
            show_scan_dialog: false,
            focus_filter: false,
            reveal_result: None,
            finder: crate::finder::Finder::default(),
        };
        app.discover_volumes(ctx);
        app
    }

    fn start_scan(&mut self, path: PathBuf) {
        self.scan_resume.remember(path.clone());
        self.begin_scan(path);
    }

    fn poll_startup_settings(&mut self) {
        if let Some(receiver) = &self.network_locations_loading {
            match receiver.try_recv() {
                Ok(locations) => {
                    self.network_locations_loading = None;
                    self.network_locations = locations;
                    self.refresh_network_drives();
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.network_locations_loading = None;
                    self.network_notice = Some("Could not load saved network locations.".into());
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.scan_resume.poll()
            && let Some(message) = self.scan_resume.notice()
        {
            self.message = Some(message.into());
        }
        if self.network_draft.is_none()
            && !self.show_scan_dialog
            && self.picker.is_none()
            && let Some(path) = self.scan_resume.take_startup_path()
        {
            let current_workspace = self.workspace;
            self.begin_scan(path);
            self.workspace = current_workspace;
        }
    }

    fn finish_pending_settings_on_close(&mut self, ctx: &egui::Context) {
        if self.resume_close_deadline.is_none()
            && (!self.scan_resume.pending()
                || !ctx.input(|input| input.viewport().close_requested()))
        {
            return;
        }
        let deadline = self
            .resume_close_deadline
            .get_or_insert_with(|| Instant::now() + Duration::from_millis(750));
        if self.scan_resume.pending() && Instant::now() < *deadline {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn begin_scan(&mut self, path: PathBuf) {
        let ctx = self.ctx.clone();
        let known_network = self.network_drives.iter().any(|card| {
            path.starts_with(&card.volume.path)
                || card
                    .volume
                    .network_path
                    .as_ref()
                    .is_some_and(|root| path.starts_with(root))
        });
        let (scan, watch) = WatchHandle::start(
            path.clone(),
            move |root| {
                if known_network {
                    Some("This location uses a network filesystem.".to_owned())
                } else {
                    volumes::polling_reason(root).map(str::to_owned)
                }
            },
            move || ctx.request_repaint(),
        );
        self.set_scan(path, scan);
        self.watch = Some(watch);
        self.watch_status = Some(WatchStatus::Starting);
    }

    fn discover_volumes(&mut self, ctx: &egui::Context) {
        if self.volume_discovery.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.volume_discovery = Some(receiver);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            stream_volumes(volumes::list(), volumes::capacity, |update| {
                let sent = sender.send(update).is_ok();
                if sent {
                    ctx.request_repaint();
                }
                sent
            });
        });
    }

    fn volume_buttons(&mut self, ui: &mut egui::Ui) {
        let mut selected = None;
        let mut removed = None;
        ui.label(RichText::new("Drives and volumes").strong());
        if self.volume_discovery.is_some() && self.volumes.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Finding volumes…");
            });
        } else if self.volumes.iter().any(|volume| !volume.is_network) {
            let local_volumes = self.volumes.iter().filter(|volume| !volume.is_network);
            volume_group(ui, "local_drives", local_volumes, |ui, volume, width| {
                if volume_card(ui, volume, width).clicked() {
                    selected = Some(volume.path.clone());
                }
            });
        } else {
            ui.weak("No local drives found.");
        }

        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Network drives").strong());
            if ui
                .add_enabled(
                    self.network_locations_loading.is_none(),
                    egui::Button::new("Add network location"),
                )
                .clicked()
            {
                self.network_draft = Some(NetworkLocationDraft {
                    focus_path: true,
                    ..Default::default()
                });
            }
        });
        if self.network_drives.is_empty() {
            ui.weak("Mapped and saved network locations appear here.");
        } else {
            volume_group(
                ui,
                "network_drives",
                &self.network_drives,
                |ui, card, width| {
                    let response = volume_card(ui, &card.volume, width);
                    if response.clicked() {
                        selected = Some(card.volume.path.clone());
                    }
                    if let Some(path) = &card.saved_shortcut {
                        remove_shortcut_menu(&response, path, &mut removed);
                    }
                },
            );
            if !self.network_locations.locations().is_empty() {
                ui.weak("Right-click a saved location to remove its shortcut.");
            }
        }
        if let Some(path) = removed {
            self.network_notice = self.network_locations.remove(&path).err();
            if self.network_notice.is_none() {
                self.refresh_network_drives();
            }
        }
        if let Some(message) = self
            .network_notice
            .as_deref()
            .or(self.network_locations.warning())
        {
            ui.colored_label(Color32::from_rgb(244, 186, 114), message);
        }
        if let Some(path) = selected {
            self.start_scan(path);
        }
    }

    fn refresh_network_drives(&mut self) {
        let mut cards: Vec<_> = self
            .volumes
            .iter()
            .filter(|volume| volume.is_network)
            .cloned()
            .map(|volume| NetworkDriveCard {
                volume,
                saved_shortcut: None,
            })
            .collect();
        let discovered = cards.len();
        for path in self.network_locations.locations() {
            if let Some(card) = cards[..discovered]
                .iter_mut()
                .find(|card| volume_matches(&card.volume, path))
            {
                card.saved_shortcut = Some(path.clone());
            } else {
                cards.push(NetworkDriveCard {
                    volume: Volume {
                        label: path
                            .file_name()
                            .unwrap_or(path.as_os_str())
                            .to_string_lossy()
                            .into(),
                        path: path.clone(),
                        capacity: None,
                        is_network: true,
                        network_path: None,
                    },
                    saved_shortcut: Some(path.clone()),
                });
            }
        }
        self.network_drives = cards;
    }

    fn set_scan(&mut self, path: PathBuf, scan: ScanHandle) {
        self.retire_scan();
        self.path_input = path.to_string_lossy().into_owned();
        self.scan_path_error = None;
        self.network_draft = None;
        self.recent.retain(|previous| previous != &path);
        self.recent.insert(0, path.clone());
        self.recent.truncate(5);
        self.current = 0;
        self.navigation = Navigation::default();
        self.finder = crate::finder::Finder::default();
        self.workspace = Workspace::Explorer;
        self.show_scan_dialog = false;
        self.selected = None;
        self.filter.clear();
        self.reset_view();
        self.message = None;
        self.map_context_entry = None;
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

    fn retire_scan(&mut self) {
        self.watch = None;
        self.watch_status = None;
        self.watch_revision = 0;
        if let Some(scan) = self.scan.take() {
            scan.cancel();
            // The final handle owns every node and native filename. Release it
            // outside the frame that opens a new scan or closes the window.
            std::thread::spawn(move || drop(scan));
        }
    }

    fn reset_view(&mut self) {
        self.view_job = None;
        self.filter_job = None;
        self.selected_row_hint = None;
        self.last_progress = None;
        self.view = View::default();
        self.filtered = FilterRows::default();
        self.map_cache = None;
    }

    fn refresh_view(&mut self) {
        let Some(scan) = &self.scan else { return };
        let finished = scan.is_finished();
        let Ok(tree) = scan.tree.try_read() else {
            self.ctx.request_repaint_after(Duration::from_millis(16));
            return;
        };
        let id = self.current;
        if !tree.contains(id) {
            return;
        }
        let marker = ViewProgress::new(&tree, id, finished);
        if marker.children > WIDE_VIEW && self.view.crumbs.is_empty() {
            self.view = View::header(&tree, id);
        }
        drop(tree);
        self.last_progress = Some(marker);
        self.last_refresh = Instant::now();
        if marker.children > WIDE_VIEW {
            let tree = Arc::clone(&scan.tree);
            self.view_job = Some(Pending::spawn(&self.ctx, move |stop| {
                read_view(&tree, id, marker, stop, true)
            }));
        } else if let Some(view) = read_view(&scan.tree, id, marker, &AtomicBool::new(false), false)
        {
            if id == 0
                && marker.kind != NodeKind::Directory
                && finished
                && self.view.entries.is_empty()
            {
                self.show_map = false;
                self.selected = Some(id);
            }
            self.view = view;
            self.apply_filter();
        } else {
            self.last_progress = None;
            self.ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    fn update_watch(&mut self) {
        if let Some(replacement) = self.watch.as_ref().and_then(WatchHandle::replacement) {
            self.apply_scan_snapshot(replacement);
            if let Some(watch) = &self.watch {
                watch.replacement_applied();
            }
        }
        let Some(watch) = &self.watch else { return };
        loop {
            match watch.status() {
                Ok(Some(status)) => self.watch_status = Some(status),
                Ok(None) => break,
                Err(_) => {
                    if self
                        .scan
                        .as_ref()
                        .is_some_and(|scan| !scan.progress().cancelled)
                    {
                        self.watch_status = Some(WatchStatus::Issue(
                            "The background watcher stopped.".to_owned(),
                        ));
                    }
                    self.watch = None;
                    break;
                }
            }
        }
    }

    fn apply_scan_snapshot(&mut self, replacement: ScanSnapshot) {
        // The worker has left this handle in place while preparing a separate
        // arena. Capture any surviving ancestor before discarding its IDs.
        let old = self
            .scan
            .as_ref()
            .and_then(|scan| scan.tree.try_read().ok());
        let current = old
            .as_ref()
            .and_then(|tree| replacement.updated_id(surviving_folder(tree, self.current)))
            .unwrap_or(0);
        self.navigation.remap(current, |id| {
            if old
                .as_ref()
                .is_none_or(|tree| id == 0 || tree.nodes[id].is_dir())
            {
                replacement.updated_id(id)
            } else {
                None
            }
        });
        drop(old);
        self.current = current;
        self.selected = self.selected.and_then(|id| replacement.updated_id(id));
        self.map_context_entry = None;
        self.reset_view();
        self.finder.scan_changed();
        if let Some(old) = self.scan.replace(replacement.scan) {
            std::thread::spawn(move || drop(old));
        }
        if self.workspace == Workspace::Explorer {
            self.refresh_view();
        }
    }

    fn update_scan_view(&mut self, ctx: &egui::Context, workspace_changed: bool) {
        let Some(scan) = &self.scan else { return };
        let finished = scan.is_finished();
        if !finished {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let revision = self
            .watch
            .as_ref()
            .map_or(self.watch_revision, WatchHandle::revision);
        if revision != self.watch_revision {
            let Ok(tree) = scan.tree.try_read() else {
                ctx.request_repaint_after(Duration::from_millis(16));
                return;
            };
            let current = surviving_folder(&tree, self.current);
            self.navigation.retain_folders(&tree, current);
            if self.selected.is_some_and(|id| !tree.contains(id)) {
                self.selected = None;
                self.selected_row_hint = None;
            }
            self.watch_revision = revision;
            self.finder.scan_changed();
            self.map_cache = None;
            self.map_context_entry = None;
            if current != self.current {
                self.current = current;
                self.view_job = None;
                self.last_progress = None;
            }
        }
        if self.workspace != Workspace::Explorer {
            return;
        }
        if let Some(job) = &self.view_job {
            match job.result.try_recv() {
                Ok(view) => {
                    self.view_job = None;
                    self.view = view;
                    self.apply_filter();
                    self.last_refresh = Instant::now();
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.view_job = None;
                    self.last_progress = None;
                }
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        if let Some(job) = &self.filter_job {
            match job.result.try_recv() {
                Ok(rows) => {
                    self.filtered = rows;
                    self.filter_job = None;
                    self.map_cache = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.filter_job = None,
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        if self.view_job.is_some() {
            return;
        }
        let tree = &self.scan.as_ref().unwrap().tree;
        let Ok(tree) = tree.try_read() else {
            ctx.request_repaint_after(Duration::from_millis(16));
            return;
        };
        if !tree.contains(self.current) {
            ctx.request_repaint_after(Duration::from_millis(16));
            return;
        }
        let marker = ViewProgress::new(&tree, self.current, finished);
        drop(tree);
        if Some(marker) != self.last_progress
            && (workspace_changed
                || finished
                || self.view.entries.is_empty()
                || self.last_refresh.elapsed() > Duration::from_millis(300))
        {
            self.refresh_view();
        }
    }

    fn apply_filter(&mut self) {
        self.map_cache = None;
        self.filter_job = None;
        let query = self.filter.to_lowercase();
        self.filtered = if query.is_empty() {
            FilterRows {
                count: self.view.entries.len(),
                positive: self.view.positive,
                weight: self.view.weight,
                matches: None,
            }
        } else if self.view.entries.len() > WIDE_VIEW {
            let entries = Arc::clone(&self.view.entries);
            self.filter_job = Some(Pending::spawn(&self.ctx, move |stop| {
                FilterRows::search(&entries, &query, stop)
            }));
            FilterRows::default()
        } else {
            FilterRows::search(&self.view.entries, &query, &AtomicBool::new(false)).unwrap()
        };
    }

    fn enter(&mut self, id: usize) {
        if self.scan.as_ref().is_none_or(|scan| {
            scan.tree
                .try_read()
                .is_ok_and(|tree| tree.contains(id) && (id == 0 || tree.nodes[id].is_dir()))
        }) {
            self.navigation.visit(id);
            self.navigate_to(id);
        }
    }

    fn navigate_to(&mut self, id: usize) {
        self.current = id;
        self.reset_view();
        self.selected = None;
        self.filter.clear();
        self.map_context_entry = None;
        self.refresh_view();
    }

    fn go_back(&mut self) {
        if let Some(id) = self.navigation.back() {
            self.navigate_to(id);
        }
    }

    fn go_forward(&mut self) {
        if let Some(id) = self.navigation.forward() {
            self.navigate_to(id);
        }
    }

    fn jump_to_result(&mut self, id: usize) {
        let target = self.scan.as_ref().and_then(|scan| {
            let tree = scan.tree.try_read().ok()?;
            if !tree.contains(id) {
                return None;
            }
            let node = tree.nodes.get(id)?;
            Some((
                node.kind,
                node.parent,
                node.name.to_string_lossy().into_owned(),
            ))
        });
        let Some((kind, parent, name)) = target else {
            return;
        };
        if kind == NodeKind::Directory {
            self.enter(id);
        } else {
            self.enter(parent.unwrap_or(0));
            self.show_map = false;
            self.filter = name;
            self.apply_filter();
            self.selected = Some(id);
        }
    }

    fn up(&mut self) {
        let parent = self.view.crumbs.iter().rev().nth(1).map(|&(id, _)| id);
        if let Some(parent) = parent {
            self.enter(parent);
        }
    }

    fn selected_entry(&self) -> Option<(Entry, PathBuf)> {
        let id = self.selected?;
        let tree = self.scan.as_ref()?.tree.try_read().ok()?;
        if !tree.contains(id) {
            return None;
        }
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

    fn command_bar(&mut self, root_ui: &mut egui::Ui, _ctx: &egui::Context) {
        egui::Panel::top("commands")
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(egui::Margin::symmetric(20, 12)),
            )
            .show_inside(root_ui, |ui| {
                ui.horizontal(|ui| {
                    icons::ui(ui, Icon::Brand, 27.0, ACCENT);
                    if ui.available_width() > 540.0 {
                        ui.label(RichText::new("SpaceWiz").size(21.0).strong());
                        ui.add_space(22.0);
                    }
                    if tab_button(ui, self.workspace == Workspace::Explorer, "Explorer").clicked() {
                        self.workspace = Workspace::Explorer;
                    }
                    if tab_button(ui, self.workspace == Workspace::Cleaner, "Cleaner").clicked() {
                        self.workspace = Workspace::Cleaner;
                    }
                    if tab_button(ui, self.workspace == Workspace::Apps, "Installed apps").clicked()
                    {
                        self.workspace = Workspace::Apps;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("New scan").color(BG).strong())
                                    .fill(ACCENT),
                            )
                            .on_hover_text(
                                "Choose a drive, folder, or network path (Ctrl+O / Cmd+O)",
                            )
                            .clicked()
                        {
                            self.show_scan_dialog = true;
                        }
                        if self.workspace == Workspace::Explorer
                            && self.scan.is_some()
                            && ui
                                .button("Find")
                                .on_hover_text("Find any scanned file or folder (Ctrl+K / Cmd+K)")
                                .clicked()
                        {
                            self.finder.open();
                        }
                    });
                });
            });
    }

    fn scan_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_scan_dialog {
            return;
        }
        let mut open = true;
        egui::Window::new("Choose a location")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(640.0)
            .default_height((ctx.content_rect().height() - 70.0).clamp(240.0, 680.0))
            .max_height((ctx.content_rect().height() - 70.0).max(240.0))
            .vscroll(true)
            .show(ctx, |ui| {
                self.volume_buttons(ui);
                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add(
                            egui::Button::new("Choose a folder…")
                                .wrap_mode(egui::TextWrapMode::Extend),
                        )
                        .clicked()
                    {
                        self.choose_folder(ctx);
                    }
                    if let Some(home) = home_dir()
                        && ui
                            .add(
                                egui::Button::new("Home folder")
                                    .wrap_mode(egui::TextWrapMode::Extend),
                            )
                            .clicked()
                    {
                        self.start_scan(home);
                    }
                    if ui
                        .add(
                            egui::Button::new("Refresh drives")
                                .wrap_mode(egui::TextWrapMode::Extend),
                        )
                        .clicked()
                    {
                        self.discover_volumes(ctx);
                    }
                });
                ui.add_space(10.0);
                ui.label(
                    RichText::new("Folder, drive root, or network path")
                        .size(12.0)
                        .color(MUTED),
                );
                let response = ui.add(
                    control_text_edit(ui, &mut self.path_input)
                        .desired_width(f32::INFINITY)
                        .hint_text("Enter a location"),
                );
                if response.changed() {
                    self.scan_path_error = None;
                }
                let submit =
                    response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                let valid = !self.path_input.trim().is_empty();
                if ui
                    .add_enabled(valid, egui::Button::new("Scan this location"))
                    .clicked()
                    || (valid && submit)
                {
                    self.scan_entered_path();
                }
                if let Some(message) = &self.scan_path_error {
                    ui.colored_label(Color32::from_rgb(244, 186, 114), message);
                }
                let mut remember = self.scan_resume.enabled();
                if ui
                    .add_enabled(
                        self.scan_resume.available(),
                        egui::Checkbox::new(&mut remember, "Remember last scan on startup"),
                    )
                    .on_hover_text("Turn this off to forget the saved location.")
                    .changed()
                {
                    self.scan_resume.set_enabled(remember);
                }
                if let Some(message) = self.scan_resume.notice() {
                    ui.colored_label(Color32::from_rgb(244, 186, 114), message);
                }
                if !self.recent.is_empty() {
                    ui.add_space(14.0);
                    ui.label(RichText::new("Recent locations").size(12.0).color(MUTED));
                    let mut selected = None;
                    for path in &self.recent {
                        if ui
                            .add(egui::Button::new(path.display().to_string()).truncate())
                            .on_hover_text(path.display().to_string())
                            .clicked()
                        {
                            selected = Some(path.clone());
                        }
                    }
                    if let Some(path) = selected {
                        self.start_scan(path);
                    }
                }
            });
        self.show_scan_dialog &= open;
    }

    fn scan_entered_path(&mut self) {
        let input = self.path_input.trim();
        if input
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("smb://"))
        {
            self.scan_path_error = validate_location(input).err();
        } else if !input.is_empty() {
            self.start_scan(PathBuf::from(input));
        }
    }

    fn network_location_dialog(&mut self, ctx: &egui::Context) {
        let Some(draft) = &mut self.network_draft else {
            return;
        };
        let modal = egui::Modal::new(egui::Id::new("add_network_location")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 48.0).clamp(240.0, 460.0));
            ui.heading("Add network location");
            let (help, example) = if cfg!(target_os = "windows") {
                (
                    "Enter the UNC path of a share you can open in File Explorer.",
                    r"\\NAS\Photos",
                )
            } else if cfg!(target_os = "macos") {
                (
                    "Connect to the share in Finder, then enter its mounted folder.",
                    "/Volumes/Photos",
                )
            } else {
                (
                    "Mount the share in your desktop or operating system, then enter its folder.",
                    "/mnt/nas/photos",
                )
            };
            ui.label(help);
            let field = ui.add(
                control_text_edit(ui, &mut draft.path)
                    .desired_width(f32::INFINITY)
                    .hint_text(example),
            );
            if draft.focus_path {
                field.request_focus();
                draft.focus_path = false;
            }
            if field.changed() {
                draft.error = None;
            }
            if let Some(error) = &draft.error {
                ui.colored_label(Color32::from_rgb(244, 186, 114), error);
            }
            let submitted =
                field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            let valid = !draft.path.trim().is_empty();
            let mut save = valid && submitted;
            let mut cancel = false;
            ui.horizontal(|ui| {
                save |= ui
                    .add_enabled(valid, egui::Button::new("Save location"))
                    .clicked();
                cancel = ui.button("Cancel").clicked();
            });
            (save, cancel)
        });
        let (save, cancel) = modal.inner;
        if cancel || modal.should_close() {
            self.network_draft = None;
        } else if save {
            let result = validate_location(&draft.path).and_then(|path| {
                if self
                    .volumes
                    .iter()
                    .any(|volume| volume.is_network && volume_matches(volume, &path))
                {
                    Err("This location is already listed under Network drives.".to_owned())
                } else {
                    self.network_locations.add(&draft.path)
                }
            });
            match result {
                Ok(()) => {
                    self.network_notice = None;
                    self.network_draft = None;
                    self.refresh_network_drives();
                }
                Err(error) => draft.error = Some(error),
            }
        }
    }

    fn rescan(&mut self) {
        if let Some(watch) = &self.watch
            && self
                .scan
                .as_ref()
                .is_some_and(|scan| !scan.progress().cancelled)
        {
            watch.refresh();
            return;
        }
        let path = self
            .scan
            .as_ref()
            .and_then(|scan| scan.tree.try_read().ok().map(|tree| tree.root.clone()));
        if let Some(path) = path {
            self.begin_scan(path);
        }
    }

    fn inspector(&mut self, root_ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.selected.is_none() || self.workspace != Workspace::Explorer {
            return;
        }
        if root_ui.available_width() < 980.0 {
            let mut open = true;
            egui::Window::new("Item details")
                .open(&mut open)
                .default_width(310.0)
                .resizable(true)
                .show(ctx, |ui| {
                    self.selection_panel(ui, ctx);
                });
            if !open {
                self.selected = None;
            }
            return;
        }
        egui::Panel::right("details")
            .default_size(272.0)
            .size_range(230.0..=370.0)
            .resizable(true)
            .frame(egui::Frame::new().fill(PANEL).inner_margin(18))
            .show_inside(root_ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Item details");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icons::button(ui, Icon::Close, "Close details (Esc)").clicked() {
                            self.selected = None;
                        }
                    });
                });
                ui.add_space(8.0);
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
        ui.add_space(14.0);
        icons::ui(
            ui,
            icons::for_entry(&entry.name, entry.kind),
            34.0,
            entry_color(&entry.name, entry.kind),
        );
        ui.add_space(8.0);
        ui.label(RichText::new(&entry.name).size(19.0).strong());
        ui.label(RichText::new(icons::content_label(&entry.name, entry.kind)).color(MUTED));
        ui.add_space(14.0);
        ui.label(RichText::new(format_bytes(entry.bytes)).size(30.0).strong());
        ui.label(RichText::new("Logical size").size(11.0).color(MUTED)).on_hover_text("File lengths are counted for each path. Compressed or sparse files may occupy less disk space.");
        if entry.kind == NodeKind::Directory {
            ui.label(RichText::new(file_count(entry.files)).color(MUTED));
        }
        ui.add_space(18.0);
        if entry.kind == NodeKind::Directory
            && entry.id != self.current
            && ui.button("Explore folder").clicked()
        {
            self.enter(entry.id);
        }
        if entry.kind == NodeKind::MountPoint && ui.button("Scan this volume").clicked() {
            self.start_scan(path.clone());
        }
        if ui.button("Show in file manager").clicked() {
            self.show_in_manager(&path, entry.kind);
        }
        if ui.button("Copy path").clicked() {
            ctx.copy_text(path.to_string_lossy().into_owned());
        }
        ui.add_space(18.0);
        ui.label(RichText::new("Location").size(11.0).color(MUTED));
        ui.label(RichText::new(path.display().to_string()).size(12.0));
    }

    fn show_in_manager(&mut self, path: &Path, kind: NodeKind) {
        let (sender, receiver) = mpsc::channel();
        self.reveal_result = Some(receiver);
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            let _ = sender.send(reveal(
                &path,
                matches!(kind, NodeKind::Directory | NodeKind::MountPoint),
            ));
        });
    }

    fn status_bar(&mut self, root_ui: &mut egui::Ui) {
        if self.workspace != Workspace::Explorer
            && self.scan.as_ref().is_none_or(|scan| scan.is_finished())
            && self.message.is_none()
        {
            return;
        }
        egui::Panel::bottom("status").frame(egui::Frame::new().fill(PANEL).inner_margin(egui::Margin::symmetric(20, 9))).show_inside(root_ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if let Some(scan) = &self.scan {
                    let progress = scan.progress();
                    if progress.finished { icons::ui(ui, if progress.cancelled { Icon::Stop } else { Icon::Check }, 14.0, if progress.cancelled { MUTED } else { ACCENT }); }
                    let (status, detail) = if progress.cancelled {
                        ("Stopped · partial results", None)
                    } else if !progress.finished {
                        ("Scanning", None)
                    } else {
                        match &self.watch_status {
                            Some(WatchStatus::Watching) => ("Watching for changes", None),
                            Some(WatchStatus::Polling(reason)) => ("Periodic refresh", Some(reason.as_str())),
                            Some(WatchStatus::Refreshing) => ("Refreshing", None),
                            Some(WatchStatus::Issue(error)) => ("Refresh issue", Some(error.as_str())),
                            _ => ("Scan complete", None),
                        }
                    };
                    let status = ui.label(RichText::new(status).size(12.0));
                    if let Some(detail) = detail { status.on_hover_text(detail); }
                    ui.label(RichText::new(format!("{} · {} · {:.1}s", file_count(progress.files), format_bytes(progress.bytes), progress.elapsed.as_secs_f64())).size(12.0).color(MUTED));
                    if progress.errors > 0 && ui.small_button(format!("{} issues", progress.errors)).clicked() { self.show_errors = true; }
                    if progress.mounts > 0 { ui.label(RichText::new(format!("{} volumes skipped", progress.mounts)).size(11.0).color(MUTED)).on_hover_text("Each scan stays on its starting filesystem. Choose a mounted volume for a separate scan."); }
                    if !progress.finished && ui.small_button("Stop scan").clicked() { scan.cancel(); }
                    if !progress.finished
                        && let Some(path) = scan.active_directory()
                    {
                        let label = path.display().to_string();
                        let width = ui.available_width().clamp(120.0, 480.0);
                        ui.add_sized([width, 16.0], egui::Label::new(RichText::new(&label).size(12.0).color(MUTED)).truncate())
                            .on_hover_text(label);
                    }
                } else { ui.label(RichText::new("Ready").size(12.0).color(MUTED)); }
                if let Some(message) = self.message.clone() {
                    ui.separator();
                    ui.label(RichText::new(message).size(12.0).color(Color32::from_rgb(244, 186, 114)));
                    if ui.small_button("Dismiss").clicked() { self.message = None; }
                }
            });
            if self.scan.as_ref().is_some_and(|scan| !scan.is_finished())
                || matches!(self.watch_status, Some(WatchStatus::Refreshing))
            {
                wiz_ui::activity_bar(ui);
            }
        });
    }

    fn empty(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_space((ui.available_height() * 0.13).clamp(18.0, 100.0));
            ui.horizontal(|ui| {
                ui.add_space((ui.available_width() * 0.10).clamp(8.0, 100.0));
                ui.vertical(|ui| {
                    icons::ui(ui, Icon::Drive, 46.0, ACCENT);
                    ui.add_space(16.0);
                    let heading_size = if ui.available_width() < 500.0 {
                        30.0
                    } else {
                        42.0
                    };
                    ui.label(
                        RichText::new("See where your space goes.")
                            .size(heading_size)
                            .strong(),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(
                            "Choose a drive or network share, or use New scan for a folder.",
                        )
                        .size(15.0)
                        .color(MUTED),
                    );
                    ui.add_space(28.0);
                    self.volume_buttons(ui);
                    if !self.recent.is_empty() {
                        ui.add_space(26.0);
                        ui.label(RichText::new("Recent locations").size(12.0).color(MUTED));
                        let mut selected = None;
                        for path in &self.recent {
                            if ui
                                .add(egui::Button::new(path.display().to_string()).truncate())
                                .on_hover_text(path.display().to_string())
                                .clicked()
                            {
                                selected = Some(path.clone());
                            }
                        }
                        if let Some(path) = selected {
                            self.start_scan(path);
                        }
                    }
                });
            });
        });
    }

    fn content(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let current_name = self
            .view
            .crumbs
            .last()
            .map(|(_, name)| name.as_str())
            .unwrap_or("Storage")
            .to_owned();
        let current_path = self.view.path.clone();
        let current_kind = self
            .view
            .entries
            .first()
            .filter(|e| e.id == self.current)
            .map_or(NodeKind::Directory, |entry| entry.kind);
        ui.horizontal(|ui| {
            let can_back = self.navigation.cursor > 0;
            if ui
                .add_enabled_ui(can_back, |ui| {
                    icons::button(ui, Icon::Back, "Back (Alt+Left)")
                })
                .inner
                .clicked()
            {
                self.go_back();
            }
            let can_forward = self.navigation.cursor + 1 < self.navigation.locations.len();
            if ui
                .add_enabled_ui(can_forward, |ui| {
                    icons::button(ui, Icon::Forward, "Forward (Alt+Right)")
                })
                .inner
                .clicked()
            {
                self.go_forward();
            }
            if ui
                .add_enabled_ui(self.current != 0, |ui| {
                    icons::button(ui, Icon::Up, "Parent folder (Backspace)")
                })
                .inner
                .clicked()
            {
                self.up();
            }
            ui.add_space(6.0);
            let natural_width = ui
                .painter()
                .layout_no_wrap(current_name.clone(), FontId::proportional(25.0), TEXT)
                .size()
                .x
                + 4.0;
            let title_width = natural_width.min((ui.available_width() - 210.0).clamp(90.0, 420.0));
            ui.add_sized(
                [title_width, 34.0],
                egui::Label::new(RichText::new(&current_name).size(25.0).strong()).truncate(),
            )
            .on_hover_text(
                current_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            );
            if ui.available_width() > 330.0 {
                ui.label(
                    RichText::new(format!(
                        "{} · {}",
                        format_bytes(self.view.bytes),
                        file_count(self.view.files)
                    ))
                    .size(12.0)
                    .color(MUTED),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.menu_button("More", |ui| {
                    if ui.button("Rescan starting location  F5").clicked() {
                        self.rescan();
                        ui.close();
                    }
                    if ui
                        .button(if current_kind == NodeKind::Directory {
                            "Copy current folder path"
                        } else {
                            "Copy item path"
                        })
                        .clicked()
                    {
                        if let Some(path) = &current_path {
                            ctx.copy_text(path.to_string_lossy().into_owned());
                        }
                        ui.close();
                    }
                });
                let reveal_label = if current_kind == NodeKind::Directory {
                    "Show current folder in file manager"
                } else {
                    "Show item in file manager"
                };
                if icons::button(ui, Icon::Open, reveal_label).clicked()
                    && let Some(path) = &current_path
                {
                    self.show_in_manager(path, current_kind);
                }
            });
        });
        if self.view.crumbs.len() > 1 {
            egui::ScrollArea::horizontal()
                .id_salt("breadcrumbs")
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (id, name) in self
                            .view
                            .crumbs
                            .clone()
                            .iter()
                            .take(self.view.crumbs.len() - 1)
                        {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new(name).size(11.0).color(MUTED))
                                        .frame(false),
                                )
                                .clicked()
                            {
                                self.enter(*id);
                            }
                            icons::ui(ui, Icon::ChevronRight, 11.0, MUTED);
                        }
                    });
                });
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if tab_button(ui, self.show_map, "Map").clicked() {
                self.show_map = true;
            }
            if tab_button(ui, !self.show_map, "List").clicked() {
                self.show_map = false;
            }
            if ui.available_width() > 620.0 {
                ui.label(
                    RichText::new(if self.show_map {
                        "Click a folder to expand"
                    } else {
                        "Double-click or press Enter to open a folder"
                    })
                    .size(11.0)
                    .color(MUTED),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let clear = !self.filter.is_empty()
                    && icons::button(ui, Icon::Close, "Clear filter").clicked();
                if clear {
                    self.filter.clear();
                    self.apply_filter();
                }
                let width = (ui.available_width() - 28.0).clamp(65.0, 265.0);
                let response = ui.add(
                    control_text_edit(ui, &mut self.filter)
                        .id_salt("folder_filter")
                        .hint_text("Filter this folder")
                        .desired_width(width),
                );
                if self.focus_filter || clear {
                    response.request_focus();
                    self.focus_filter = false;
                }
                if response.changed() {
                    self.apply_filter();
                }
                icons::ui(ui, Icon::Search, 16.0, MUTED);
            });
        });
        ui.add_space(10.0);
        if self.show_map {
            let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
            self.map(ui, rect, ctx);
        } else {
            self.file_list(ui, ctx);
        }
    }

    fn build_map_layout(&self, bounds: egui::Rect) -> MapLayout {
        let weights = (0..self.filtered.positive).map(|row| {
            let index = self.filtered.index(row);
            (index, self.view.entries[index].bytes)
        });
        let tiles = treemap::layout_ranked(
            weights,
            self.filtered.positive,
            self.filtered.weight,
            bounds.shrink(4.0),
            700,
        );
        let mut previews = HashMap::new();
        if let Some(scan) = &self.scan
            && let Ok(tree) = scan.tree.try_read()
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
                let tile_rect = tile.rect.shrink(2.0);
                let bounds = preview_bounds(tile_rect, tile_typography(tile_rect, false).header);
                let mut items = Vec::new();
                let budget = remaining.min(96);
                let mut left = budget;
                collect_previews(&tree, entry.id, bounds, 3, &mut left, &mut items);
                if !items.is_empty() {
                    previews.insert(entry.id, items);
                }
                remaining -= budget - left;
            }
        }
        let regions = tiles
            .iter()
            .filter_map(|tile| {
                let rect = tile.rect.shrink(2.0);
                if rect.width() < 1.0 || rect.height() < 1.0 {
                    return None;
                }
                let target = if tile.id == REMAINDER_ID {
                    MapTarget::Group {
                        bytes: tile.bytes,
                        items: tile.items,
                    }
                } else {
                    MapTarget::Entry(self.view.entries[tile.id].clone())
                };
                Some(MapRegion { rect, target })
            })
            .collect();
        MapLayout {
            bounds,
            tiles,
            regions,
            previews,
        }
    }

    fn map(&mut self, ui: &mut egui::Ui, rect: egui::Rect, ctx: &egui::Context) {
        ui.painter().rect_filled(rect, 8.0, BG);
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
            let text = if self.view_job.is_some() || self.filter_job.is_some() {
                "Preparing folder view…"
            } else if !self.filter.is_empty() {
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
        for region in &layout.regions {
            match &region.target {
                MapTarget::Group { bytes, items } => {
                    paint_tile(
                        ui,
                        region.rect,
                        &format!("{items} other items"),
                        *bytes,
                        SURFACE,
                        false,
                        false,
                    );
                }
                MapTarget::Entry(entry) => {
                    paint_tile(
                        ui,
                        region.rect,
                        &entry.name,
                        entry.bytes,
                        entry_color(&entry.name, entry.kind),
                        self.selected == Some(entry.id),
                        entry.kind == NodeKind::Directory,
                    );
                    if let Some(previews) = layout.previews.get(&entry.id) {
                        for preview in previews {
                            paint_preview(ui, preview);
                        }
                    }
                }
            }
        }

        // A single egui response owns pointer input. Every part of a folder
        // tile expands it, including its passive content previews.
        let response = ui.interact(rect, ui.id().with("storage_map"), Sense::click());
        let hit = response
            .hover_pos()
            .and_then(|position| map_hit(&layout.regions, position));
        if let Some(region) = hit {
            match &region.target {
                MapTarget::Entry(entry) => {
                    ui.painter().rect_stroke(
                        region.rect,
                        3.0,
                        Stroke::new(1.5_f32, ACCENT),
                        egui::StrokeKind::Inside,
                    );
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    response.clone().on_hover_ui(|ui| {
                        ui.label(RichText::new(&entry.name).strong());
                        ui.label(format!(
                            "{} · {}",
                            format_bytes(entry.bytes),
                            crate::icons::content_label(&entry.name, entry.kind)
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
        let mut reveal_target = None;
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
                if ui.button("Show in file manager").clicked() {
                    if let Some(scan) = &self.scan
                        && let Ok(tree) = scan.tree.try_read()
                        && tree.contains(entry.id)
                    {
                        reveal_target = Some((tree.path(entry.id), entry.kind));
                    }
                    ui.close();
                }
                if ui.button("Copy path").clicked() {
                    if let Some(scan) = &self.scan
                        && let Ok(tree) = scan.tree.try_read()
                        && tree.contains(entry.id)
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
        if let Some((path, kind)) = reveal_target {
            self.show_in_manager(&path, kind);
        }
    }

    fn selected_row(&self) -> Option<usize> {
        let id = self.selected?;
        let matches = |row| self.view.entries[self.filtered.index(row)].id == id;
        self.selected_row_hint
            .filter(|&row| row < self.filtered.count && matches(row))
            .or_else(|| (0..self.filtered.count).position(matches))
    }

    fn file_list(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut keyboard_selection = None;
        if self.filtered.count > 0
            && !ctx.egui_wants_keyboard_input()
            && !self.finder.is_open()
            && !self.show_scan_dialog
        {
            keyboard_selection = ctx.input(|input| {
                if input.key_pressed(egui::Key::Home) {
                    Some(0)
                } else if input.key_pressed(egui::Key::End) {
                    Some(self.filtered.count - 1)
                } else if input.key_pressed(egui::Key::ArrowDown) {
                    Some(
                        self.selected_row()
                            .map_or(0, |row| (row + 1).min(self.filtered.count - 1)),
                    )
                } else if input.key_pressed(egui::Key::ArrowUp) {
                    Some(self.selected_row().unwrap_or(0).saturating_sub(1))
                } else {
                    None
                }
            });
            if let Some(row) = keyboard_selection {
                self.selected = Some(self.view.entries[self.filtered.index(row)].id);
                self.selected_row_hint = Some(row);
            }
            if ctx.input(|input| input.key_pressed(egui::Key::Enter))
                && let Some(row) = self.selected_row()
                && let entry = &self.view.entries[self.filtered.index(row)]
                && entry.kind == NodeKind::Directory
            {
                self.enter(entry.id);
                return;
            }
        }
        let width = ui.available_width();
        let wide = width > 650.0;
        let show_share = width > 430.0;
        let size_x = ui.max_rect().right()
            - if wide {
                270.0
            } else if show_share {
                190.0
            } else {
                92.0
            };
        let share_x = size_x + 105.0;
        let (header, _) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::hover());
        for (x, label) in [(header.min.x + 36.0, "Name"), (size_x, "Size")] {
            ui.painter().text(
                egui::pos2(x, header.center().y),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(11.0),
                MUTED,
            );
        }
        if show_share {
            ui.painter().text(
                egui::pos2(share_x, header.center().y),
                Align2::LEFT_CENTER,
                "Share",
                FontId::proportional(11.0),
                MUTED,
            );
        }
        if wide {
            ui.painter().text(
                egui::pos2(header.max.x - 70.0, header.center().y),
                Align2::LEFT_CENTER,
                "Type",
                FontId::proportional(11.0),
                MUTED,
            );
        }
        ui.separator();
        if self.filtered.count == 0 {
            ui.add_space(18.0);
            ui.label(
                RichText::new(if self.view_job.is_some() || self.filter_job.is_some() {
                    "Preparing folder view…"
                } else if !self.filter.is_empty() {
                    "No items match this filter."
                } else if self.last_progress.is_some_and(|p| p.finished) {
                    "This folder is empty."
                } else {
                    "Discovering files…"
                })
                .color(MUTED),
            );
            return;
        }
        let mut enter = None;
        let mut select = None;
        let mut reveal_target = None;
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(("files", self.current))
            .auto_shrink([false, false]);
        if let Some(row) = keyboard_selection {
            let row_height = 38.0 + ui.spacing().item_spacing.y;
            scroll = scroll.vertical_scroll_offset(
                (row as f32 * row_height - ui.available_height() * 0.5).max(0.0),
            );
        }
        scroll.show_rows(ui, 38.0, self.filtered.count, |ui, range| {
            for row in range {
                let entry = &self.view.entries[self.filtered.index(row)];
                let (rect, response) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 38.0), Sense::click());
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::SelectableLabel,
                        ui.is_enabled(),
                        format!(
                            "{}, {}, {}",
                            entry.name,
                            icons::content_label(&entry.name, entry.kind),
                            format_bytes(entry.bytes)
                        ),
                    )
                });
                let fill = if self.selected == Some(entry.id) {
                    ACCENT.gamma_multiply(0.13)
                } else if response.hovered() {
                    SURFACE
                } else if row.is_multiple_of(2) {
                    PANEL.gamma_multiply(0.55)
                } else {
                    BG
                };
                ui.painter().rect_filled(rect, 4.0, fill);
                icons::draw(
                    ui.painter(),
                    egui::Rect::from_center_size(
                        egui::pos2(rect.min.x + 16.0, rect.center().y),
                        Vec2::splat(18.0),
                    ),
                    icons::for_entry(&entry.name, entry.kind),
                    entry_color(&entry.name, entry.kind),
                );
                clipped_text(
                    ui,
                    egui::Rect::from_min_max(
                        rect.min + Vec2::new(36.0, 10.0),
                        egui::pos2(size_x - 12.0, rect.max.y),
                    ),
                    &entry.name,
                    13.0,
                    TEXT,
                );
                ui.painter().text(
                    egui::pos2(size_x, rect.center().y),
                    Align2::LEFT_CENTER,
                    format_bytes(entry.bytes),
                    FontId::proportional(12.0),
                    TEXT,
                );
                if show_share {
                    let share = if self.view.bytes > 0 {
                        entry.bytes as f64 / self.view.bytes as f64
                    } else {
                        0.0
                    };
                    let bar = egui::Rect::from_min_size(
                        egui::pos2(share_x, rect.center().y - 2.0),
                        Vec2::new(34.0, 4.0),
                    );
                    ui.painter().rect_filled(bar, 2.0, LINE);
                    ui.painter().rect_filled(
                        egui::Rect::from_min_size(bar.min, Vec2::new(34.0 * share as f32, 4.0)),
                        2.0,
                        entry_color(&entry.name, entry.kind),
                    );
                    ui.painter().text(
                        egui::pos2(share_x + 40.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        format!("{:.1}%", share * 100.0),
                        FontId::proportional(11.0),
                        MUTED,
                    );
                }
                if wide {
                    ui.painter().text(
                        egui::pos2(rect.max.x - 70.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        icons::content_label(&entry.name, entry.kind),
                        FontId::proportional(11.0),
                        MUTED,
                    );
                }
                if response.clicked() {
                    select = Some((row, entry.id));
                }
                if response.double_clicked() && entry.kind == NodeKind::Directory {
                    enter = Some(entry.id);
                }
                response.on_hover_text(&entry.name).context_menu(|ui| {
                    if entry.kind == NodeKind::Directory && ui.button("Explore folder").clicked() {
                        enter = Some(entry.id);
                        ui.close();
                    }
                    if ui.button("Show in file manager").clicked() {
                        reveal_target = Some((entry.id, entry.kind));
                        ui.close();
                    }
                    if ui.button("Copy path").clicked() {
                        if let Some(scan) = &self.scan
                            && let Ok(tree) = scan.tree.try_read()
                            && tree.contains(entry.id)
                        {
                            ctx.copy_text(tree.path(entry.id).to_string_lossy().into_owned());
                        }
                        ui.close();
                    }
                });
            }
        });
        if let Some((row, id)) = select {
            self.selected = Some(id);
            self.selected_row_hint = Some(row);
        }
        if let Some(id) = enter {
            self.enter(id);
        }
        if let Some((id, kind)) = reveal_target {
            let path = self.scan.as_ref().and_then(|scan| {
                let tree = scan.tree.try_read().ok()?;
                tree.contains(id).then(|| tree.path(id))
            });
            if let Some(path) = path {
                self.show_in_manager(&path, kind);
            }
        }
    }
}

impl eframe::App for SpaceWizApp {
    #[cfg(target_os = "windows")]
    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        crate::windows_wheel::apply_system_scroll_lines(ctx, input);
    }

    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = &root_ui.ctx().clone();
        let mut volumes_updated = false;
        if let Some(receiver) = &self.volume_discovery {
            loop {
                match receiver.try_recv() {
                    Ok(VolumeUpdate::Capacity { index, capacity }) => {
                        self.volumes[index].capacity = Some(capacity);
                    }
                    Ok(VolumeUpdate::Roots(volumes)) => {
                        self.volumes = volumes;
                        volumes_updated = true;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.volume_discovery = None;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(100));
                        break;
                    }
                }
            }
        }
        if volumes_updated {
            self.refresh_network_drives();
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
        self.poll_startup_settings();
        if let Some(receiver) = &self.reveal_result {
            match receiver.try_recv() {
                Ok(result) => {
                    self.reveal_result = None;
                    if let Err(error) = result {
                        self.message = Some(error);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => self.reveal_result = None,
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100))
                }
            }
        }
        self.update_watch();
        let location_modal_closed = self.network_draft.is_none();
        if location_modal_closed
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::O))
        {
            self.show_scan_dialog = true;
        }
        if location_modal_closed
            && self.workspace == Workspace::Explorer
            && self.scan.is_some()
            && !self.show_scan_dialog
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::K))
        {
            self.finder.open();
        }
        if location_modal_closed
            && self.workspace == Workspace::Explorer
            && !self.finder.is_open()
            && !self.show_scan_dialog
        {
            if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::F5)) {
                self.rescan();
            }
            if ctx.input_mut(|input| input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowLeft))
            {
                self.go_back();
            }
            if ctx.input_mut(|input| input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowRight))
            {
                self.go_forward();
            }
            if ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::F)) {
                self.focus_filter = true;
            }
            if !ctx.egui_wants_keyboard_input()
                && ctx.input(|input| input.key_pressed(egui::Key::Backspace))
            {
                self.up();
            }
        }
        if location_modal_closed
            && self.show_scan_dialog
            && ctx.input(|input| input.key_pressed(egui::Key::Escape))
        {
            self.show_scan_dialog = false;
        } else if location_modal_closed
            && self.workspace == Workspace::Explorer
            && !self.finder.is_open()
            && ctx.input(|input| input.key_pressed(egui::Key::Escape))
        {
            self.selected = None;
        }
        self.status_bar(root_ui);
        let previous_workspace = self.workspace;
        self.command_bar(root_ui, ctx);
        if self.workspace != Workspace::Apps {
            self.apps.update_hidden(ctx);
        }
        self.update_scan_view(ctx, previous_workspace != self.workspace);
        self.inspector(root_ui, ctx);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(20, 10)),
            )
            .show_inside(root_ui, |ui| {
                if self.workspace == Workspace::Cleaner {
                    self.cleaner.show(ui);
                } else if self.workspace == Workspace::Apps {
                    self.apps.show(ui);
                } else if self.scan.is_none() {
                    self.empty(ui);
                } else {
                    self.content(ui, ctx);
                }
            });
        self.scan_dialog(ctx);
        self.network_location_dialog(ctx);
        if self.workspace == Workspace::Explorer {
            let result = self
                .scan
                .as_ref()
                .and_then(|scan| self.finder.show(ctx, &scan.tree, scan.progress().finished));
            if let Some(id) = result {
                self.jump_to_result(id);
            }
        }
        egui::Window::new("Scan issues")
            .open(&mut self.show_errors)
            .default_width(650.0)
            .show(ctx, |ui| {
                ui.label("Some entries could not be inspected. Results include every accessible entry found.");
                ui.add_space(8.0);
                let errors = self
                    .scan
                    .as_ref()
                    .and_then(|scan| scan.tree.try_read().ok())
                    .map_or_else(Vec::new, |tree| {
                        tree.errors
                            .iter()
                            .take(100)
                            .map(|error| format!("{} — {}", error.path.display(), error.message))
                            .collect()
                    });
                egui::ScrollArea::vertical().max_height(380.0).show(ui, |ui| {
                    for error in errors {
                        ui.label(RichText::new(error).size(12.0).color(MUTED));
                        ui.separator();
                    }
                });
                ui.label(RichText::new("Showing up to 100 recorded issues.").size(11.0).color(MUTED));
            });
        self.finish_pending_settings_on_close(ctx);
    }
}

impl Drop for SpaceWizApp {
    fn drop(&mut self) {
        self.retire_scan();
    }
}

fn sort_entries(entries: &mut [Entry]) {
    entries.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
}

fn volume_group<T>(
    ui: &mut egui::Ui,
    id: &str,
    cards: impl IntoIterator<Item = T>,
    mut add_card: impl FnMut(&mut egui::Ui, T, f32),
) {
    const MIN_CARD_WIDTH: f32 = 150.0;
    const MAX_CARD_WIDTH: f32 = 224.0;

    let available = ui.available_width();
    let gap = ui.spacing().item_spacing.x;
    let columns = (((available + gap) / (MIN_CARD_WIDTH + gap)) as usize).max(1);
    let width = ((available + gap) / columns as f32 - gap)
        .min(MAX_CARD_WIDTH)
        .floor();
    ui.push_id(id, |ui| {
        ui.horizontal_wrapped(|ui| {
            for (index, card) in cards.into_iter().enumerate() {
                if index > 0 && index.is_multiple_of(columns) {
                    ui.end_row();
                }
                add_card(ui, card, width);
            }
        });
    });
}

fn volume_matches(volume: &Volume, path: &Path) -> bool {
    same_location(&volume.path, path)
        || volume
            .network_path
            .as_deref()
            .is_some_and(|target| same_location(target, path))
}

fn remove_shortcut_menu(response: &egui::Response, path: &Path, removed: &mut Option<PathBuf>) {
    response.context_menu(|ui| {
        if ui.button("Remove saved shortcut").clicked() {
            *removed = Some(path.to_owned());
            ui.close();
        }
    });
}

fn volume_card(ui: &mut egui::Ui, volume: &Volume, width: f32) -> egui::Response {
    let height = if volume.is_network { 78.0 } else { 96.0 };
    let (_, rect) = ui.allocate_space(Vec2::new(width, height));
    let response = ui.interact(
        rect,
        ui.make_persistent_id(&volume.path),
        egui::Sense::click(),
    );
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let painter = ui.painter().with_clip_rect(rect.shrink(8.0));
    let outline = if response.hovered() || response.has_focus() {
        ACCENT
    } else {
        LINE
    };
    ui.painter().rect(
        rect,
        10,
        PANEL,
        Stroke::new(1.0_f32, outline),
        egui::StrokeKind::Inside,
    );
    icons::draw(
        &painter,
        egui::Rect::from_min_size(rect.min + Vec2::new(16.0, 17.0), Vec2::splat(24.0)),
        if volume.is_network {
            Icon::Network
        } else {
            Icon::Drive
        },
        ACCENT,
    );
    let label = if volume.label.ends_with(':') {
        volume.path.to_string_lossy().into_owned()
    } else {
        volume.label.clone()
    };
    let draw_line = |text: &str, x: f32, y: f32, size, color| {
        let mut job = egui::text::LayoutJob::simple(
            text.to_owned(),
            FontId::proportional(size),
            color,
            (rect.width() - x - 16.0).max(0.0),
        );
        job.wrap.max_rows = 1;
        painter.galley(rect.min + Vec2::new(x, y), painter.layout_job(job), color);
    };
    draw_line(&label, 52.0, 19.0, 17.0, TEXT);
    let capacity = volume.capacity.filter(|_| !volume.is_network);
    let capacity_text = capacity.map(|capacity| {
        format!(
            "{} free of {}",
            format_bytes(capacity.free),
            format_bytes(capacity.total)
        )
    });
    if let Some((capacity, capacity_text)) = capacity.zip(capacity_text.as_deref()) {
        draw_line(capacity_text, 16.0, 54.0, 12.0, MUTED);
        let bar = egui::Rect::from_min_size(
            rect.min + Vec2::new(16.0, 80.0),
            Vec2::new((rect.width() - 32.0).max(0.0), 5.0),
        );
        painter.rect_filled(bar, 3, LINE);
        let used = 1.0 - capacity.free as f64 / capacity.total.max(1) as f64;
        let fill = egui::Rect::from_min_size(
            bar.min,
            Vec2::new(bar.width() * used.clamp(0.0, 1.0) as f32, bar.height()),
        );
        painter.rect_filled(fill, 3, ACCENT);
    } else if volume.is_network {
        let target = volume.network_path.as_deref().unwrap_or(&volume.path);
        draw_line(&target.to_string_lossy(), 16.0, 49.0, 12.0, MUTED);
    } else {
        draw_line("Scan volume", 16.0, 64.0, 12.0, ACCENT);
    }
    let description = format!(
        "{label}\nScan {} {}{}",
        if volume.is_network {
            "network location"
        } else {
            "entire volume"
        },
        volume.path.display(),
        volume
            .network_path
            .as_ref()
            .map(|path| format!(" · {}", path.display()))
            .or_else(|| capacity_text.map(|text| format!(" · {text}")))
            .unwrap_or_default(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), &description)
    });
    response.on_hover_text(description)
}

fn tab_button(ui: &mut egui::Ui, selected: bool, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .color(if selected { ACCENT } else { MUTED })
                .strong(),
        )
        .fill(if selected {
            ACCENT.gamma_multiply(0.12)
        } else {
            Color32::TRANSPARENT
        })
        .stroke(Stroke::NONE)
        .corner_radius(8)
        .min_size(Vec2::new(54.0, CONTROL_HEIGHT)),
    )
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
    let typography = tile_typography(rect, false);
    let fill = tint(BG, color, if directory { 0.25 } else { 0.50 });
    ui.painter().rect_filled(rect, 5.0, fill);
    if directory && rect.height() > typography.header {
        let header = egui::Rect::from_min_max(
            rect.min,
            egui::pos2(rect.right(), rect.top() + typography.header - 4.0),
        );
        ui.painter().rect_filled(header, 5.0, tint(BG, color, 0.34));
    }
    ui.painter().rect_stroke(
        rect,
        5.0,
        Stroke::new(
            if selected { 2.0_f32 } else { 1.0_f32 },
            if selected {
                ACCENT
            } else {
                tint(BG, color, 0.64)
            },
        ),
        egui::StrokeKind::Inside,
    );
    if rect.width() < 44.0 || rect.height() < 24.0 {
        return;
    }
    let icon = crate::icons::for_entry(
        name,
        if directory {
            NodeKind::Directory
        } else {
            NodeKind::File
        },
    );
    let title_y = rect.top() + typography.padding;
    crate::icons::draw(
        ui.painter(),
        egui::Rect::from_min_size(
            egui::pos2(rect.left() + typography.padding, title_y),
            Vec2::splat(typography.icon),
        ),
        icon,
        color,
    );
    map_label(
        ui,
        egui::Rect::from_min_max(
            egui::pos2(
                rect.left() + typography.padding + typography.icon + 8.0,
                title_y,
            ),
            egui::pos2(
                rect.right() - typography.padding,
                title_y + typography.icon + 2.0,
            ),
        ),
        name,
        typography.name,
        TEXT,
    );
    if rect.width() > 70.0 && rect.height() >= typography.header - 3.0 {
        map_label(
            ui,
            egui::Rect::from_min_max(
                rect.min
                    + Vec2::new(
                        typography.padding + 1.0,
                        typography.padding + typography.icon + 5.0,
                    ),
                egui::pos2(
                    rect.right() - typography.padding,
                    rect.top() + typography.header - 4.0,
                ),
            ),
            &format_bytes(bytes),
            typography.metric,
            tint(TEXT, color, 0.16),
        );
    }
}

struct TileTypography {
    padding: f32,
    icon: f32,
    name: f32,
    metric: f32,
    header: f32,
}

fn tile_typography(rect: egui::Rect, preview: bool) -> TileTypography {
    let (padding, icon, name, metric, header) = if preview {
        if rect.width() >= 150.0 && rect.height() >= 65.0 {
            (9.0, 17.0, 13.0, 11.5, 51.0)
        } else if rect.width() >= 75.0 && rect.height() >= 38.0 {
            (6.0, 15.0, 12.0, 11.0, 43.0)
        } else {
            (4.0, 12.0, 10.5, 10.0, 28.0)
        }
    } else if rect.width() >= 180.0 && rect.height() >= 90.0 {
        (14.0, 22.0, 16.0, 13.0, 65.0)
    } else if rect.width() >= 95.0 && rect.height() >= 55.0 {
        (10.0, 18.0, 13.0, 12.0, 55.0)
    } else {
        (7.0, 14.0, 11.5, 10.5, 43.0)
    };
    TileTypography {
        padding,
        icon,
        name,
        metric,
        header,
    }
}

fn tint(base: Color32, color: Color32, amount: f32) -> Color32 {
    let mix = |a: u8, b: u8| (f32::from(a) * (1.0 - amount) + f32::from(b) * amount) as u8;
    Color32::from_rgb(
        mix(base.r(), color.r()),
        mix(base.g(), color.g()),
        mix(base.b(), color.b()),
    )
}

fn map_label(ui: &egui::Ui, rect: egui::Rect, text: &str, size: f32, color: Color32) {
    if rect.width() < 8.0 || rect.height() < 8.0 {
        return;
    }
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.to_owned(),
        FontId::proportional(size),
        color,
    );
    job.wrap.max_width = rect.width();
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
    ui.painter()
        .with_clip_rect(rect.intersect(ui.clip_rect()))
        .galley(rect.min, galley, color);
}

fn paint_preview(ui: &egui::Ui, tile: &PreviewTile) {
    let folder = tile.kind == NodeKind::Directory;
    let color = tile.color;
    let typography = tile_typography(tile.bounds, true);
    ui.painter().rect_filled(
        tile.bounds,
        3.0,
        tint(BG, color, if folder { 0.29 } else { 0.56 }),
    );
    ui.painter().rect_stroke(
        tile.bounds,
        3.0,
        Stroke::new(0.8_f32, tint(BG, color, 0.66)),
        egui::StrokeKind::Inside,
    );
    if tile.bounds.width() < 38.0 || tile.bounds.height() < 18.0 {
        return;
    }
    let icon = crate::icons::for_entry(&tile.label, tile.kind);
    crate::icons::draw(
        ui.painter(),
        egui::Rect::from_min_size(
            tile.bounds.min + Vec2::splat(typography.padding),
            Vec2::splat(typography.icon),
        ),
        icon,
        color,
    );
    map_label(
        ui,
        egui::Rect::from_min_max(
            tile.bounds.min
                + Vec2::new(
                    typography.padding + typography.icon + 5.0,
                    typography.padding,
                ),
            egui::pos2(
                tile.bounds.right() - typography.padding,
                tile.bounds.top() + typography.padding + typography.icon + 2.0,
            ),
        ),
        &tile.label,
        typography.name,
        TEXT,
    );
    if tile.bounds.width() >= 78.0
        && typography.header >= 38.0
        && tile.bounds.height() >= typography.header - 3.0
    {
        map_label(
            ui,
            egui::Rect::from_min_max(
                tile.bounds.min
                    + Vec2::new(
                        typography.padding + 1.0,
                        typography.padding + typography.icon + 4.0,
                    ),
                egui::pos2(
                    tile.bounds.right() - typography.padding,
                    tile.bounds.top() + typography.header - 3.0,
                ),
            ),
            &format_bytes(tile.bytes),
            typography.metric,
            tint(TEXT, color, 0.18),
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
    if depth == 0 || *budget == 0 || bounds.width() < 50.0 || bounds.height() < 27.0 {
        return;
    }

    let small;
    let sizes = if let Some(wide) = tree.wide_folders.get(&folder) {
        wide
    } else {
        let mut sizes = ChildSizes::default();
        for &id in &tree.nodes[folder].children {
            sizes.increase(id, 0, tree.nodes[id].bytes);
        }
        small = sizes;
        &small
    };
    let slots = ((bounds.area() / 2600.0) as usize)
        .clamp(2, 14)
        .min(*budget);
    let tiles = treemap::layout_ranked(
        sizes.largest.iter().copied(),
        sizes.nonempty,
        sizes.total,
        bounds,
        slots,
    );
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
                color: MUTED,
                kind: NodeKind::Other,
                bytes: tile.bytes,
            });
            continue;
        }
        let node = &tree.nodes[tile.id];
        let label = node.name.to_string_lossy().into_owned();
        let color = entry_color(&label, node.kind);
        output.push(PreviewTile {
            bounds,
            label,
            color,
            kind: node.kind,
            bytes: tile.bytes,
        });
        if node.is_dir() {
            collect_previews(
                tree,
                tile.id,
                preview_bounds(bounds, tile_typography(bounds, true).header),
                depth - 1,
                budget,
                output,
            );
        }
    }
}

fn entry_color(name: &str, kind: NodeKind) -> Color32 {
    use crate::icons::Icon;
    match crate::icons::for_entry(name, kind) {
        Icon::Folder => Color32::from_rgb(111, 226, 189),
        Icon::Image => Color32::from_rgb(97, 174, 241),
        Icon::Video => Color32::from_rgb(191, 157, 231),
        Icon::Audio => Color32::from_rgb(227, 151, 185),
        Icon::Archive => Color32::from_rgb(230, 181, 111),
        Icon::Code => Color32::from_rgb(86, 211, 199),
        Icon::Application => Color32::from_rgb(232, 153, 123),
        Icon::Document => Color32::from_rgb(190, 202, 139),
        Icon::Link => Color32::from_rgb(179, 157, 226),
        Icon::Warning => Color32::from_rgb(237, 162, 132),
        _ => Color32::from_rgb(151, 169, 190),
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

fn file_count(count: u64) -> String {
    format!(
        "{} {}",
        format_count(count),
        if count == 1 { "file" } else { "files" }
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

#[cfg(test)]
mod control_tests {
    use super::*;

    #[test]
    fn text_edit_pads_the_visible_text_within_the_interactive_frame() {
        let ctx = egui::Context::default();
        let mut style = (*ctx.global_style()).clone();
        style
            .text_styles
            .insert(egui::TextStyle::Body, FontId::proportional(14.0));
        ctx.set_global_style(style);
        let mut text = "A path or filename long enough to reach both sides of the field".to_owned();
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            let edit = control_text_edit(ui, &mut text)
                .desired_width(145.0)
                .show(ui);
            let frame = edit.response.response.rect;
            let content = edit.text_clip_rect;
            assert!((frame.height() - CONTROL_HEIGHT).abs() <= 0.5);
            assert_eq!(content.left() - frame.left(), 10.0);
            assert_eq!(frame.right() - content.right(), 10.0);
            assert!((5.0..=8.0).contains(&(content.top() - frame.top())));
            assert!((5.0..=8.0).contains(&(frame.bottom() - content.bottom())));
        });
    }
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
            assert!(map.height() > 400.0);
            assert!((map.max.y - 600.0).abs() < 2.0);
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
        app.go_back();
        assert_eq!(location(&app), inner);
        app.go_forward();
        assert_eq!(location(&app), outer);
        let file_id = app
            .scan
            .as_ref()
            .unwrap()
            .tree
            .read()
            .unwrap()
            .nodes
            .iter()
            .position(|node| node.name == "file.bin")
            .unwrap();
        app.jump_to_result(file_id);
        assert_eq!(location(&app), inner);
        assert_eq!(app.selected_entry().unwrap().1, file);
        assert!(!app.show_map);
        assert_eq!(app.filter, "file.bin");
        app.show_map = false;
        draw(&mut app, 4.0, Vec::new());
        assert!(app.map_cache.is_none());
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::*;

    #[test]
    fn finished_scan_refreshes_on_return_to_explorer() {
        let ctx = egui::Context::default();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let scan = ScanHandle::start(path.clone(), Default::default());
        scan.wait();
        let mut app = SpaceWizApp::new(&ctx, Some((path, scan)));
        app.view = View::default();
        app.last_progress = None;
        let previous_refresh = app.last_refresh;

        for workspace in [Workspace::Cleaner, Workspace::Apps] {
            app.workspace = workspace;
            app.update_scan_view(&ctx, true);
            assert!(app.view.entries.is_empty());
            assert!(app.last_progress.is_none());
            assert_eq!(app.last_refresh, previous_refresh);
        }

        app.workspace = Workspace::Explorer;
        app.update_scan_view(&ctx, true);
        assert_eq!(app.view.entries.len(), 1);
        assert!(app.last_progress.is_some_and(|progress| progress.finished));
    }

    #[test]
    fn live_scan_retains_explorer_navigation_until_the_current_folder_is_removed() {
        let ctx = egui::Context::default();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "spacewiz-live-navigation-{}-{unique}",
            std::process::id()
        ));
        let folder = root.join("folder");
        let path = folder.join("keep.txt");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&path, "before").unwrap();

        let mut app = SpaceWizApp::new(&ctx, None);
        app.begin_scan(root.clone());
        app.scan.as_ref().unwrap().wait();
        app.update_scan_view(&ctx, false);
        let folder_id = app.view.entries[0].id;
        app.enter(folder_id);
        let item_id = app.view.entries[0].id;
        app.selected = Some(item_id);
        app.filter = "keep".to_owned();
        app.apply_filter();
        std::fs::write(&path, "after").unwrap();
        app.rescan();

        fn update_until(
            app: &mut SpaceWizApp,
            ctx: &egui::Context,
            ready: impl Fn(&SpaceWizApp) -> bool,
        ) {
            let deadline = Instant::now() + Duration::from_secs(12);
            while !ready(app) {
                app.update_watch();
                app.update_scan_view(ctx, false);
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for Explorer update"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        update_until(&mut app, &ctx, |app| app.view.bytes == 5);
        assert_eq!(app.current, folder_id);
        assert_eq!(app.selected, Some(item_id));
        assert_eq!(app.filter, "keep");
        assert_eq!(app.navigation.locations, [0, folder_id]);

        std::fs::remove_dir_all(&folder).unwrap();
        update_until(&mut app, &ctx, |app| app.current == 0);
        assert!(app.selected.is_none());
        assert_eq!(app.navigation.locations, [0]);
        drop(app);
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn file_list_keeps_selection_on_idle_and_moves_it_with_navigation_keys() {
        let ctx = egui::Context::default();
        let mut app = SpaceWizApp::new(&ctx, None);
        app.view.entries = Arc::new(
            (0..5)
                .map(|id| Entry {
                    id,
                    name: format!("File {id}"),
                    kind: if id == 1 || id == 4 {
                        NodeKind::Directory
                    } else {
                        NodeKind::File
                    },
                    bytes: 42,
                    files: 1,
                })
                .collect(),
        );
        app.filtered = FilterRows {
            matches: Some(vec![0, 2, 4]),
            count: 3,
            ..Default::default()
        };
        app.selected = Some(2);
        let draw = |app: &mut SpaceWizApp, key: Option<egui::Key>| {
            let events = key
                .into_iter()
                .map(|key| egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                })
                .collect();
            let _output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(900.0, 600.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| app.file_list(ui, &ctx),
            );
        };
        for (key, selected) in [
            (None, 2),
            (Some(egui::Key::ArrowDown), 4),
            (Some(egui::Key::ArrowUp), 2),
            (Some(egui::Key::Home), 0),
            (Some(egui::Key::End), 4),
        ] {
            draw(&mut app, key);
            assert_eq!(app.selected, Some(selected));
        }
        app.selected = Some(1);
        draw(&mut app, Some(egui::Key::Enter));
        assert_eq!(
            app.current, 0,
            "Enter must ignore a folder hidden by the filter"
        );
        app.selected = Some(4);
        draw(&mut app, Some(egui::Key::Enter));
        assert_eq!(app.current, 4);
    }

    #[test]
    fn wide_folder_navigation_and_filtering_discard_superseded_work() {
        let ctx = egui::Context::default();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let scan = ScanHandle::start(path.clone(), Default::default());
        scan.wait();
        let count = WIDE_VIEW + 1;
        {
            let mut tree = scan.tree.write().unwrap();
            tree.nodes[0].kind = NodeKind::Directory;
            tree.nodes[0].files = count as u64;
            tree.nodes[0].bytes = count as u64;
            tree.nodes[0].children = vec![1];
            tree.nodes.push(crate::scanner::Node {
                name: "wide".into(),
                parent: Some(0),
                children: (2..2 + count).collect(),
                kind: NodeKind::Directory,
                bytes: count as u64,
                files: count as u64,
            });
            tree.nodes.extend((0..count).map(|id| crate::scanner::Node {
                name: format!("item-{id:04}").into(),
                parent: Some(1),
                children: Vec::new(),
                kind: NodeKind::File,
                bytes: 1,
                files: 1,
            }));
        }
        let mut app = SpaceWizApp::new(&ctx, Some((path, scan)));
        app.enter(1);
        assert!(app.view_job.is_some());
        assert_eq!(app.view.crumbs.last().unwrap().1, "wide");
        app.go_back();
        assert_eq!(app.filtered.count, 1);
        assert!(app.view_job.is_none());
        app.go_forward();
        let poll = |app: &mut SpaceWizApp| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.view_job.is_some() || app.filter_job.is_some() {
                app.update_scan_view(&ctx, false);
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
        };
        poll(&mut app);
        assert_eq!(
            (app.filtered.count, app.filtered.weight),
            (count, count as u128)
        );
        let initial_entries = Arc::clone(&app.view.entries);
        // Progress in the parent folder does not invalidate this folder.
        app.scan.as_ref().unwrap().tree.write().unwrap().nodes[0].files += 1;
        app.update_scan_view(&ctx, false);
        assert!(app.view_job.is_none());
        assert!(Arc::ptr_eq(&initial_entries, &app.view.entries));
        app.filter = "item-0".into();
        app.apply_filter();
        assert!(app.filter_job.is_some());
        app.filter = format!("ITEM-{WIDE_VIEW:04}");
        app.apply_filter();
        poll(&mut app);
        assert_eq!(
            (
                app.filtered.count,
                app.filtered.positive,
                app.filtered.weight
            ),
            (1, 1, 1)
        );
        assert_eq!(
            app.view.entries[app.filtered.index(0)].name,
            format!("item-{WIDE_VIEW:04}")
        );
        app.filter = "another query".into();
        app.apply_filter();
        app.go_back();
        assert!(app.filter_job.is_none());
        assert_eq!(app.view.entries[app.filtered.index(0)].name, "wide");
    }

    #[test]
    fn a_single_file_scan_lands_on_the_actual_file() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let scan = ScanHandle::start(path.clone(), Default::default());
        scan.wait();
        let app = SpaceWizApp::new(&egui::Context::default(), Some((path.clone(), scan)));
        assert!(!app.show_map);
        assert_eq!(app.view.entries.len(), 1);
        let (entry, selected_path) = app.selected_entry().unwrap();
        assert_eq!(entry.kind, NodeKind::File);
        assert_eq!(selected_path, path);
    }

    #[test]
    fn location_chooser_shortcut_opens_and_escape_closes_at_compact_width() {
        let ctx = egui::Context::default();
        let mut app = SpaceWizApp::new(&ctx, None);
        let mut frame = eframe::Frame::_new_kittest();
        let mut draw = |app: &mut SpaceWizApp, key, modifiers| {
            let _output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(640.0, 480.0),
                    )),
                    modifiers,
                    events: vec![egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    }],
                    ..Default::default()
                },
                |ui| eframe::App::ui(app, ui, &mut frame),
            );
        };
        draw(&mut app, egui::Key::O, egui::Modifiers::COMMAND);
        assert!(app.show_scan_dialog);
        draw(&mut app, egui::Key::Escape, egui::Modifiers::NONE);
        assert!(!app.show_scan_dialog);
    }

    #[test]
    fn new_visit_after_back_replaces_forward_history() {
        let mut navigation = Navigation::default();
        navigation.visit(4);
        navigation.visit(9);
        assert_eq!(navigation.back(), Some(4));
        assert_eq!(navigation.forward(), Some(9));
        assert_eq!(navigation.back(), Some(4));
        navigation.visit(12);
        assert_eq!(navigation.forward(), None);
        assert_eq!(navigation.back(), Some(4));
        assert_eq!(navigation.back(), Some(0));
        assert_eq!(navigation.back(), None);
    }

    #[test]
    fn revisiting_current_location_does_not_duplicate_history() {
        let mut navigation = Navigation::default();
        navigation.visit(0);
        navigation.visit(4);
        navigation.visit(4);
        assert_eq!(navigation.back(), Some(0));
        assert_eq!(navigation.back(), None);
        assert_eq!(navigation.forward(), Some(4));
        assert_eq!(navigation.forward(), None);
    }
}

#[cfg(test)]
mod volume_card_tests {
    use super::*;

    fn draw(
        ctx: &egui::Context,
        volume: &Volume,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, egui::Rect, bool) {
        let mut rect = egui::Rect::NOTHING;
        let mut clicked = false;
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(260.0, 180.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                let response = volume_card(ui, volume, 224.0);
                rect = response.rect;
                clicked = response.clicked();
            },
        );
        (output, rect, clicked)
    }

    fn has_text(output: &egui::FullOutput, text: &str) -> bool {
        output.shapes.iter().any(|shape| matches!(&shape.shape, egui::epaint::Shape::Text(shape) if shape.galley.text() == text))
    }

    fn visible_label(output: &egui::FullOutput, text: &str) -> Option<egui::Pos2> {
        output.shapes.iter().find_map(|shape| {
            let egui::epaint::Shape::Text(label) = &shape.shape else {
                return None;
            };
            let center = label.pos + label.galley.rect.center().to_vec2();
            (label.galley.text() == text && shape.clip_rect.contains(center)).then_some(center)
        })
    }

    fn pointer_click(pos: egui::Pos2, pressed: bool) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    fn compact_input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(790.0, 540.0),
            )),
            events,
            ..Default::default()
        }
    }

    #[test]
    fn compact_picker_keeps_network_add_available_with_many_drives() {
        let ctx = egui::Context::default();
        let mut app = SpaceWizApp::new(&ctx, None);
        app.volume_discovery = None;
        app.show_scan_dialog = true;
        app.volumes = (0..20)
            .map(|index| Volume {
                label: format!("A long drive label extending beyond its card {index}"),
                path: PathBuf::from(format!("fixture-drive-{index}")),
                capacity: None,
                is_network: index >= 10,
                network_path: None,
            })
            .collect();
        app.refresh_network_drives();
        let draw = |app: &mut SpaceWizApp, events| {
            ctx.run_ui(compact_input(events), |_| {
                app.scan_dialog(&ctx);
                app.network_location_dialog(&ctx);
            })
        };
        draw(&mut app, Vec::new());
        let output = draw(&mut app, Vec::new());
        let local = visible_label(&output, "Drives and volumes").unwrap();
        let network = visible_label(&output, "Network drives").unwrap();
        let add = visible_label(&output, "Add network location").unwrap();
        assert!(local.y < network.y);
        assert!((network.y - add.y).abs() <= 2.0);
        assert!(add.x < 790.0 && add.y < 540.0);
        for pressed in [true, false] {
            draw(&mut app, pointer_click(add, pressed));
        }
        assert!(app.show_scan_dialog);
        assert!(app.network_draft.is_some());
        assert!(app.scan.is_none());
    }

    #[test]
    fn location_cards_wrap_and_share_the_parent_scroll_area() {
        let ctx = egui::Context::default();
        ctx.global_style_mut(|style| {
            style.interaction.tooltip_delay = 0.0;
            style.interaction.show_tooltips_only_when_still = false;
        });
        let path = PathBuf::from("a-network-path".repeat(12));
        let volumes = (0..20)
            .map(|index| Volume {
                label: "A drive label that is too long to fit even on the widest card".to_owned(),
                path: path.join(index.to_string()),
                capacity: None,
                is_network: true,
                network_path: None,
            })
            .collect::<Vec<_>>();
        let draw = |width, events| {
            let mut cards = Vec::new();
            let mut scroll = None;
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 220.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    cards.clear();
                    scroll = Some(egui::ScrollArea::vertical().animated(false).show(ui, |ui| {
                        volume_group(ui, "test_drives", &volumes, |ui, volume, width| {
                            cards.push(volume_card(ui, volume, width));
                        });
                    }));
                },
            );
            (output, cards, scroll.unwrap())
        };
        for (window_width, columns) in [(640.0, 4), (320.0, 2), (128.0, 1)] {
            let (output, cards, scroll) = draw(window_width, Vec::new());
            assert_eq!(cards.len(), volumes.len());
            assert!(scroll.content_size.x <= scroll.inner_rect.width());
            assert!(scroll.content_size.y > scroll.inner_rect.height());
            let first = cards[0].rect;
            for (index, card) in cards.iter().enumerate() {
                let column = index % columns;
                let row = index / columns;
                assert_eq!(card.rect.width(), first.width());
                assert_eq!(card.rect.left(), cards[column].rect.left());
                assert_eq!(card.rect.top(), cards[row * columns].rect.top());
                assert!(card.rect.right() <= scroll.inner_rect.right());
            }
            assert!(cards[columns].rect.top() > first.bottom());
            assert!(output.shapes.iter().any(|shape| matches!(
                &shape.shape, egui::epaint::Shape::Text(text) if text.galley.elided
            )));
        }
        let (_, cards, _) = draw(640.0, Vec::new());
        draw(
            640.0,
            vec![egui::Event::PointerMoved(cards[0].rect.center())],
        );
        let (output, _, _) = draw(640.0, Vec::new());
        assert!(output.shapes.iter().any(|shape| matches!(
            &shape.shape,
            egui::epaint::Shape::Text(text)
                if !text.galley.elided
                    && text.galley.text().contains(&volumes[0].label)
                    && text.galley.text().contains(volumes[0].path.to_str().unwrap())
        )));
        draw(128.0, vec![egui::Event::PointerGone]);
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        for index in 0..5 {
            let (_, cards, _) = draw(128.0, vec![key(egui::Key::Tab)]);
            assert!(cards[index].has_focus(), "focus should follow card order");
        }
        let (_, cards, scroll) = draw(128.0, vec![key(egui::Key::Enter)]);
        assert!(scroll.state.offset.y > 0.0);
        assert!(scroll.inner_rect.contains(cards[4].rect.center()));
        assert!(cards[4].clicked());
    }

    #[test]
    fn network_card_scans_its_path_and_manual_smb_urls_show_help() {
        use std::{fs, time::SystemTime};

        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "spacewiz-network-card-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        let ctx = egui::Context::default();
        let mut app = SpaceWizApp::new(&ctx, None);
        app.volume_discovery = None;
        app.path_input = "SMB://nas/photos".to_owned();
        app.scan_entered_path();
        assert!(app.scan.is_none());
        assert!(app.scan_path_error.is_some());
        app.volumes = vec![
            Volume {
                label: "Photos fixture".to_owned(),
                path: path.clone(),
                capacity: None,
                is_network: true,
                network_path: None,
            },
            Volume {
                label: "Local disk fixture".to_owned(),
                path: path.join("unused"),
                capacity: None,
                is_network: false,
                network_path: None,
            },
        ];
        app.refresh_network_drives();
        let draw = |app: &mut SpaceWizApp, events| {
            ctx.run_ui(compact_input(events), |ui| app.volume_buttons(ui))
        };
        let output = draw(&mut app, Vec::new());
        let local = visible_label(&output, "Local disk fixture").unwrap();
        let network = visible_label(&output, "Photos fixture").unwrap();
        assert!(local.y < network.y);
        for pressed in [true, false] {
            draw(&mut app, pointer_click(network, pressed));
        }
        let scan = app.scan.as_ref().unwrap();
        scan.wait();
        assert!(same_location(&scan.tree.read().unwrap().root, &path));
        assert!(app.scan_path_error.is_none());
        fs::remove_dir(&path).unwrap();
    }

    #[test]
    fn saved_location_adds_without_scanning_and_merges_with_a_mapped_drive() {
        use std::{fs, time::SystemTime};

        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let settings = std::env::temp_dir().join(format!(
            "spacewiz-network-setting-{}-{unique}",
            std::process::id()
        ));
        let ctx = egui::Context::default();
        let mut app = SpaceWizApp::new(&ctx, None);
        app.volume_discovery = None;
        app.volumes.clear();
        app.network_locations = NetworkLocations::from_settings_directory(settings.clone());
        app.refresh_network_drives();
        let draw = |app: &mut SpaceWizApp, events| {
            ctx.run_ui(compact_input(events), |ui| {
                app.volume_buttons(ui);
                app.network_location_dialog(&ctx);
            })
        };
        let output = draw(&mut app, Vec::new());
        let add = visible_label(&output, "Add network location").unwrap();
        for pressed in [true, false] {
            draw(&mut app, pointer_click(add, pressed));
        }
        let path = if cfg!(target_os = "windows") {
            r"\\FixtureNas\Photos"
        } else {
            "/mnt/fixture-nas/photos"
        };
        let output = draw(&mut app, vec![egui::Event::Text(path.to_owned())]);
        let save = visible_label(&output, "Save location").unwrap();
        for pressed in [true, false] {
            draw(&mut app, pointer_click(save, pressed));
        }
        assert!(app.network_draft.is_none());
        assert!(app.scan.is_none());
        let [saved] = app.network_locations.locations() else {
            panic!("expected one saved path");
        };
        assert!(same_location(saved, Path::new(path)));
        assert_eq!(app.network_drives.len(), 1);
        app.volumes.push(Volume {
            label: "Mapped photos fixture".to_owned(),
            path: PathBuf::from("fixture-mapped-drive"),
            capacity: None,
            is_network: true,
            network_path: Some(saved.clone()),
        });
        app.refresh_network_drives();
        assert_eq!(app.network_drives.len(), 1);
        let output = draw(&mut app, Vec::new());
        let mapped = visible_label(&output, "Mapped photos fixture").unwrap();
        for pressed in [true, false] {
            draw(
                &mut app,
                vec![
                    egui::Event::PointerMoved(mapped),
                    egui::Event::PointerButton {
                        pos: mapped,
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        let output = draw(&mut app, Vec::new());
        let remove = visible_label(&output, "Remove saved shortcut").unwrap();
        for pressed in [true, false] {
            draw(&mut app, pointer_click(remove, pressed));
        }
        assert!(app.network_locations.locations().is_empty());
        assert!(app.network_drives[0].saved_shortcut.is_none());
        assert_eq!(app.network_drives.len(), 1);
        assert!(app.scan.is_none());
        for file in fs::read_dir(&settings).unwrap() {
            fs::remove_file(file.unwrap().path()).unwrap();
        }
        fs::remove_dir(&settings).unwrap();
    }

    #[test]
    fn volume_discovery_sends_one_inventory_then_small_local_updates() {
        let known = Capacity { total: 32, free: 8 };
        let volumes = (0..1000)
            .map(|id| Volume {
                path: PathBuf::from(id.to_string()),
                label: id.to_string(),
                capacity: (id == 0).then_some(known),
                is_network: id % 2 == 1,
                network_path: None,
            })
            .collect();
        let mut queried = Vec::new();
        let mut updates = Vec::new();
        stream_volumes(
            volumes,
            |path| {
                queried.push(path.to_owned());
                Some(known)
            },
            |update| {
                updates.push(update);
                true
            },
        );
        assert!(matches!(&updates[0], VolumeUpdate::Roots(roots) if roots.len() == 1000));
        assert_eq!(queried.len(), 499);
        assert_eq!(updates.len(), 500);
        for (i, update) in updates[1..].iter().enumerate() {
            let expected = 2 * (i + 1);
            assert_eq!(queried[i], PathBuf::from(expected.to_string()));
            assert!(
                matches!(update, VolumeUpdate::Capacity { index, capacity } if *index == expected && *capacity == known)
            );
        }
    }

    #[test]
    fn drive_card_is_selectable_before_and_after_capacity_arrives() {
        let ctx = egui::Context::default();
        let mut volume = Volume {
            label: "C:".into(),
            path: PathBuf::from("C:\\"),
            capacity: None,
            is_network: false,
            network_path: None,
        };
        let (output, initial_rect, _) = draw(&ctx, &volume, Vec::new());
        assert!(has_text(&output, "C:\\"));
        assert!(has_text(&output, "Scan volume"));
        for capacity in [
            None,
            Some(volumes::Capacity {
                total: 1_000_000_000,
                free: 250_000_000,
            }),
        ] {
            volume.capacity = capacity;
            let (output, rect, _) = draw(&ctx, &volume, Vec::new());
            assert_eq!(rect, initial_rect);
            if let Some(capacity) = capacity {
                assert!(has_text(
                    &output,
                    &format!(
                        "{} free of {}",
                        format_bytes(capacity.free),
                        format_bytes(capacity.total)
                    )
                ));
            }
            for pressed in [true, false] {
                let (_, _, clicked) = draw(
                    &ctx,
                    &volume,
                    vec![
                        egui::Event::PointerMoved(rect.center()),
                        egui::Event::PointerButton {
                            pos: rect.center(),
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
                if !pressed {
                    assert!(clicked);
                }
            }
        }
    }
}
