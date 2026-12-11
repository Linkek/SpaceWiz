use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, SystemTime};

use eframe::egui::{self, Color32, RichText, Vec2};

use crate::app::{CONTROL_HEIGHT, control_text_edit, format_bytes};
use crate::cache_catalog::TargetKind;
use crate::cleaner::{self, CleanupPreview, CleanupReport, CleanupTarget};
use crate::icons::{self, Icon};

const PANEL: Color32 = Color32::from_rgb(23, 28, 37);
const SURFACE: Color32 = Color32::from_rgb(30, 36, 47);
const MUTED: Color32 = Color32::from_rgb(142, 154, 171);
const TEAL: Color32 = Color32::from_rgb(111, 226, 189);
const AMBER: Color32 = Color32::from_rgb(246, 180, 95);
const ROW_HEIGHT: f32 = 40.0;
const ROW_GAP: f32 = 4.0;
const GUTTER: f32 = 10.0;
const FOOTER_HEIGHT: f32 = CONTROL_HEIGHT + 16.0;
const WIDE_REVIEW: f32 = 840.0;

enum JobResult {
    Preview(Box<Review>),
    Clean(CleanupReport),
}

struct PreviewGroup {
    name: String,
    path: PathBuf,
    kind: TargetKind,
    entries: Vec<usize>,
    bytes: u128,
    age_days: Option<(u64, u64)>,
    partial: bool,
}

struct Review {
    preview: CleanupPreview,
    groups: Vec<PreviewGroup>,
    entry_groups: Vec<Option<usize>>,
    file_search: Vec<String>,
    source_search: Vec<String>,
    total_bytes: u128,
    selection: Selection,
    active_group: Option<usize>,
    filter: String,
    source_filter: String,
    visible: Vec<usize>,
    visible_groups: Vec<usize>,
    reset_file_scroll: bool,
    reset_source_scroll: bool,
    show_details: bool,
    confirmation: Option<Confirmation>,
}

#[derive(Default)]
struct Selection {
    indices: HashSet<usize>,
    bytes: u128,
    group_counts: Vec<usize>,
}

struct Confirmation {
    indices: Vec<usize>,
    kinds: Vec<TargetKind>,
}

const KINDS: [TargetKind; 5] = [
    TargetKind::Temporary,
    TargetKind::BrowserCache,
    TargetKind::AppCache,
    TargetKind::ShaderCache,
    TargetKind::BuildCache,
];

struct Job {
    receiver: Receiver<JobResult>,
    cancelled: Arc<AtomicBool>,
    deleting: bool,
}

#[derive(Default)]
pub struct CleanerUi {
    targets: Option<Vec<CleanupTarget>>,
    discovery: Option<Receiver<Vec<CleanupTarget>>>,
    sources_open: bool,
    chosen_targets: HashSet<usize>,
    review: Option<Box<Review>>,
    job: Option<Job>,
    report: Option<CleanupReport>,
    error: Option<String>,
    reveal_job: Option<Receiver<Result<(), String>>>,
}

impl CleanerUi {
    pub fn show(&mut self, ui: &mut egui::Ui) {
        self.poll();
        if self.targets.is_none() && self.discovery.is_none() {
            self.discover(ui.ctx());
        }
        if !self.sources_open
            && self.job.is_none()
            && let Some(review) = &mut self.review
        {
            let action = review.show(ui, self.error.as_deref());
            match action {
                ReviewAction::KeepReviewing => {}
                ReviewAction::ChangeLocations => self.sources_open = true,
                ReviewAction::Delete(indices) => self.start_clean(ui.ctx(), &indices),
            }
        } else {
            self.setup(ui);
        }
    }

    fn setup(&mut self, ui: &mut egui::Ui) {
        let busy = self.job.is_some();
        egui::ScrollArea::vertical()
            .id_salt("cleaner_page")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let column_width = (ui.available_width() - 48.0).clamp(0.0, 880.0);
                ui.horizontal(|ui| {
                ui.add_space(((ui.available_width() - column_width) * 0.5).max(0.0));
                ui.vertical(|ui| {
                ui.set_width(column_width);
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    icons::ui(ui, Icon::Cleaner, 26.0, AMBER);
                    ui.label(RichText::new("Cache cleanup").size(28.0).strong());
                });
                ui.label(RichText::new("Preview files modified over 7 days ago in recognized temporary and cache locations. Choose what to remove after the preview. Links and hard-linked files are excluded, and folders are kept.").color(MUTED));
                ui.add_space(10.0);

                if !busy {
                    self.target_picker(ui);
                }
                if let Some(job) = &self.job {
                    ui.add_space(12.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spinner();
                        ui.label(if job.deleting { "Removing selected files…" } else { "Checking selected locations…" });
                        if ui.button("Cancel").clicked() {
                            job.cancelled.store(true, Ordering::Relaxed);
                        }
                        if job.cancelled.load(Ordering::Relaxed) {
                            ui.label(RichText::new("Stopping after the current file…").color(MUTED));
                        }
                    });
                    if job.deleting {
                        ui.label(RichText::new("Files already removed stay deleted if you cancel.").small().color(MUTED));
                    }
                    ui.ctx().request_repaint_after(Duration::from_millis(100));
                }

                if let Some(error) = &self.error {
                    ui.add_space(10.0);
                    ui.colored_label(AMBER, error);
                }
                if let Some(report) = &self.report {
                    let mut reveal_path = None;
                    ui.add_space(14.0);
                    egui::Frame::new().fill(SURFACE).corner_radius(10).inner_margin(16).show(ui, |ui| {
                        ui.label(RichText::new(if report.cancelled || !report.retained_files.is_empty() { "Cleanup stopped" } else { "Cleanup finished" }).size(20.0).strong());
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(format!("{} of logical data removed", format_bytes(report.freed_bytes))).color(TEAL).strong());
                            ui.label(format!("{} files deleted", report.deleted_files));
                            ui.label(RichText::new(format!("{} files skipped", report.skipped_files)).color(MUTED));
                        });
                        ui.label(RichText::new("Preview again to see what remains. Changed or unsafe files are skipped.").color(MUTED));
                        if !report.retained_files.is_empty() {
                            ui.add_space(8.0);
                            ui.label(RichText::new("A changed file was preserved for recovery. Cleanup stopped.").color(AMBER).strong());
                            for path in &report.retained_files {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new(path.to_string_lossy()).small());
                                    ui.add_enabled_ui(self.reveal_job.is_none(), |ui| {
                                        if icons::button(ui, Icon::Open, "Show preserved file in its folder").clicked() {
                                            reveal_path = Some(path.clone());
                                        }
                                    });
                                    if icons::button(ui, Icon::Copy, "Copy preserved file path").clicked() {
                                        ui.ctx().copy_text(path.to_string_lossy().into_owned());
                                    }
                                });
                            }
                        }
                        issues(ui, "Cleanup details", &report.issues);
                    });
                    if let Some(path) = reveal_path {
                        let (sender, receiver) = mpsc::channel();
                        let ctx = ui.ctx().clone();
                        std::thread::spawn(move || {
                            let _ = sender.send(crate::file_manager::reveal(&path, false));
                            ctx.request_repaint();
                        });
                        self.reveal_job = Some(receiver);
                    }
                }
                ui.add_space(24.0);
                });
                });
            });
    }

    fn target_picker(&mut self, ui: &mut egui::Ui) {
        if self.discovery.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Finding recognized cache locations…");
            });
            ui.ctx().request_repaint_after(Duration::from_millis(100));
            return;
        }
        let targets = self.targets.as_deref().unwrap_or_default();
        if targets.is_empty() {
            ui.label(
                RichText::new(
                    "No supported temporary or cache locations were found for this account.",
                )
                .color(MUTED),
            );
            if ui.button("Refresh locations").clicked() {
                self.discover(ui.ctx());
            }
            return;
        }
        let mut changed = false;
        let mut preview_clicked = false;
        let mut refresh_clicked = false;
        if targets.iter().any(|target| target.discovery_limited) {
            ui.colored_label(
                AMBER,
                "Location discovery reached its limit. The source list is incomplete.",
            );
        }
        egui::Frame::new().fill(PANEL).corner_radius(12).inner_margin(16).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                icons::ui(ui, Icon::Folder, 22.0, AMBER);
                let source_label = if self.review.is_some() && self.sources_open {
                    "Back to review".into()
                } else {
                    format!("Locations ({}/{})", self.chosen_targets.len(), targets.len())
                };
                ui.toggle_value(&mut self.sources_open, source_label);
                let preview_label = if self.chosen_targets.len() == 1 { "Preview 1 location".into() } else { format!("Preview {} locations", self.chosen_targets.len()) };
                let button = egui::Button::new(RichText::new(preview_label).color(Color32::from_rgb(17, 30, 27)).strong()).fill(TEAL).min_size(Vec2::new(158.0, CONTROL_HEIGHT));
                preview_clicked = ui.add_enabled(!self.chosen_targets.is_empty(), button).clicked();
                refresh_clicked = ui.button("Refresh locations").clicked();
                #[cfg(windows)]
                if ui.link("Windows storage settings").on_hover_text("Review Windows-managed temporary files and cleanup recommendations").clicked() {
                    let (sender, receiver) = mpsc::channel();
                    let ctx = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let _ = sender.send(crate::file_manager::open_storage_settings());
                        ctx.request_repaint();
                    });
                    self.reveal_job = Some(receiver);
                }
            });
            if self.sources_open {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Include all caches").clicked() {
                        self.chosen_targets = (0..targets.len()).collect();
                        changed = true;
                    }
                    if ui.button("Temporary only").clicked() {
                        self.chosen_targets = targets.iter().enumerate().filter(|(_, target)| target.kind == TargetKind::Temporary).map(|(index, _)| index).collect();
                        changed = true;
                    }
                    ui.label(RichText::new("Optional caches require opting in.").small().color(MUTED));
                });
                ui.add_space(6.0);
                let maximum_height = (ui.ctx().content_rect().height() * 0.43).clamp(200.0, 340.0);
                let source_height = (targets.len() as f32 * 54.0 + 50.0).clamp(110.0, maximum_height);
                egui::ScrollArea::vertical().id_salt("cleaner_sources").min_scrolled_height(source_height).max_height(source_height).auto_shrink([false, false]).show(ui, |ui| {
                    for kind in KINDS {
                        let indices: Vec<_> = targets.iter().enumerate().filter(|(_, target)| target.kind == kind).map(|(index, _)| index).collect();
                        if indices.is_empty() { continue; }
                        let any = indices.iter().any(|index| self.chosen_targets.contains(index));
                        let mut all = indices.iter().all(|index| self.chosen_targets.contains(index));
                        let mixed = any && !all;
                        let mut expand = false;
                        let mut header = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), ui.make_persistent_id(("cleaner_kind", kind_name(kind))), kind == TargetKind::Temporary).show_header(ui, |ui| {
                            let checkbox = ui.add(egui::Checkbox::new(&mut all, format!("{} ({})", kind_name(kind), indices.len())).indeterminate(mixed));
                            #[cfg(test)]
                            ui.ctx().data_mut(|data| data.insert_temp(egui::Id::new(("cleaner_kind", kind_name(kind))), checkbox.rect));
                            if checkbox.changed() {
                                for index in &indices { if all { self.chosen_targets.insert(*index); } else { self.chosen_targets.remove(index); } }
                                changed = true;
                                expand = all;
                            }
                        });
                        if expand { header.set_open(true); }
                        header.body(|ui| {
                            ui.label(RichText::new(kind_help(kind)).small().color(MUTED));
                            for index in &indices {
                                let target = &targets[*index];
                                ui.push_id(*index, |ui| {
                                    let mut selected = self.chosen_targets.contains(index);
                                    let friendly_name = if target.name == target.path.to_string_lossy() { "Temporary folder" } else { &target.name };
                                    let checkbox = ui.checkbox(&mut selected, RichText::new(friendly_name).strong());
                                    checkbox.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), selected, format!("Include {}", target.path.display())));
                                    #[cfg(test)]
                                    ui.ctx().data_mut(|data| data.insert_temp(egui::Id::new(("cleaner_target", *index)), checkbox.rect));
                                    if checkbox.changed() {
                                        changed = true;
                                        if selected { self.chosen_targets.insert(*index); } else { self.chosen_targets.remove(index); }
                                    }
                                    let scope = if target.recursive { "Includes subfolders" } else { "Direct files only" };
                                    ui.add(egui::Label::new(RichText::new(format!("{} · {scope}", target.path.display())).small().color(MUTED)).truncate()).on_hover_text(target.path.to_string_lossy());
                                });
                            }
                        });
                    }
                });
            }
        });
        if changed {
            self.review = None;
        }
        if refresh_clicked {
            self.discover(ui.ctx());
        } else if preview_clicked {
            self.start_preview(ui.ctx());
        }
    }

    fn discover(&mut self, ctx: &egui::Context) {
        self.review = None;
        self.error = None;
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(cleaner::discover_targets());
            ctx.request_repaint();
        });
        self.discovery = Some(receiver);
    }

    fn start_preview(&mut self, ctx: &egui::Context) {
        let targets: Vec<_> = self
            .targets
            .as_deref()
            .unwrap_or_default()
            .iter()
            .enumerate()
            .filter(|(index, _)| self.chosen_targets.contains(index))
            .map(|(_, target)| target.clone())
            .collect();
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let preview = cleaner::preview(&targets, &flag);
            let _ = sender.send(JobResult::Preview(Box::new(Review::new(&targets, preview))));
            ctx.request_repaint();
        });
        self.review = None;
        self.report = None;
        self.error = None;
        self.job = Some(Job {
            receiver,
            cancelled,
            deleting: false,
        });
    }

    fn start_clean(&mut self, ctx: &egui::Context, indices: &[usize]) {
        let Some(review) = &self.review else {
            return;
        };
        let selected: Vec<_> = indices
            .iter()
            .map(|&index| review.preview.entries[index].clone())
            .collect();
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = cleaner::clean(&selected, &flag);
            let _ = sender.send(JobResult::Clean(result));
            ctx.request_repaint();
        });
        self.error = None;
        self.job = Some(Job {
            receiver,
            cancelled,
            deleting: true,
        });
    }

    fn poll(&mut self) {
        if let Some(receiver) = &self.discovery {
            match receiver.try_recv() {
                Ok(targets) => {
                    let previous: HashMap<_, _> = self
                        .targets
                        .iter()
                        .flatten()
                        .enumerate()
                        .map(|(index, target)| {
                            (target.path.as_path(), self.chosen_targets.contains(&index))
                        })
                        .collect();
                    self.chosen_targets = targets
                        .iter()
                        .enumerate()
                        .filter(|(_, target)| {
                            previous
                                .get(target.path.as_path())
                                .copied()
                                .unwrap_or(target.default_selected)
                        })
                        .map(|(index, _)| index)
                        .collect();
                    self.targets = Some(targets);
                    self.sources_open = true;
                    self.discovery = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.targets = Some(Vec::new());
                    self.error = Some("Cache location discovery stopped unexpectedly.".into());
                    self.discovery = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(receiver) = &self.reveal_job {
            match receiver.try_recv() {
                Ok(result) => {
                    self.error = result.err();
                    self.reveal_job = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("The file manager request stopped unexpectedly.".into());
                    self.reveal_job = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let Some(job) = &self.job else {
            return;
        };
        match job.receiver.try_recv() {
            Ok(JobResult::Preview(review)) => {
                self.review = Some(review);
                self.sources_open = false;
                self.job = None;
            }
            Ok(JobResult::Clean(report)) => {
                self.report = Some(report);
                self.review = None;
                self.job = None;
            }
            Err(TryRecvError::Disconnected) => {
                self.error = Some(
                    "The cleanup worker stopped unexpectedly. Preview again before continuing."
                        .into(),
                );
                self.review = None;
                self.job = None;
            }
            Err(TryRecvError::Empty) => {}
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

enum ReviewAction {
    KeepReviewing,
    ChangeLocations,
    Delete(Vec<usize>),
}

impl Review {
    fn new(targets: &[CleanupTarget], preview: CleanupPreview) -> Self {
        let incomplete: HashSet<_> = preview
            .incomplete_targets
            .iter()
            .map(PathBuf::as_path)
            .collect();
        let mut groups: Vec<_> = targets
            .iter()
            .map(|target| PreviewGroup {
                name: target.name.clone(),
                path: target.path.clone(),
                kind: target.kind,
                entries: Vec::new(),
                bytes: 0,
                age_days: None,
                partial: incomplete.contains(target.path.as_path()),
            })
            .collect();
        let targets_by_path: HashMap<_, _> = targets
            .iter()
            .enumerate()
            .map(|(index, target)| (target.path.as_path(), index))
            .collect();
        let now = SystemTime::now();
        let mut total_bytes = 0;
        for (index, entry) in preview.entries.iter().enumerate() {
            let bytes = u128::from(entry.bytes);
            total_bytes += bytes;
            if let Some(&group_index) = targets_by_path.get(entry.source_path()) {
                let group = &mut groups[group_index];
                group.entries.push(index);
                group.bytes += bytes;
                let age = days_old(now, entry.modified);
                group.age_days = Some(group.age_days.map_or((age, age), |(youngest, oldest)| {
                    (youngest.min(age), oldest.max(age))
                }));
            }
        }
        groups.sort_by(|left, right| {
            right
                .bytes
                .cmp(&left.bytes)
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.path.cmp(&right.path))
        });
        let mut entry_groups = vec![None; preview.entries.len()];
        for (group_index, group) in groups.iter().enumerate() {
            for &index in &group.entries {
                entry_groups[index] = Some(group_index);
            }
        }
        let visible = (0..preview.entries.len()).collect();
        let visible_groups = (0..groups.len()).collect();
        let file_search = preview
            .entries
            .iter()
            .map(|entry| format!("{}\n{}", entry.path.display(), entry.target_name).to_lowercase())
            .collect();
        let source_search = groups
            .iter()
            .map(|group| format!("{}\n{}", group.name, group.path.display()).to_lowercase())
            .collect();
        let selection = Selection {
            group_counts: vec![0; groups.len()],
            ..Default::default()
        };
        Self {
            preview,
            groups,
            entry_groups,
            file_search,
            source_search,
            total_bytes,
            selection,
            visible,
            visible_groups,
            active_group: None,
            filter: String::new(),
            source_filter: String::new(),
            reset_file_scroll: true,
            reset_source_scroll: true,
            show_details: false,
            confirmation: None,
        }
    }

    fn show(&mut self, ui: &mut egui::Ui, error: Option<&str>) -> ReviewAction {
        let mut change_locations = false;
        let partial = self.preview.cancelled
            || self.preview.truncated
            || !self.preview.incomplete_targets.is_empty();
        ui.horizontal(|ui| {
            icons::ui(ui, Icon::Cleaner, 24.0, AMBER);
            ui.label(RichText::new("Cache cleanup").size(23.0).strong());
            ui.label(
                RichText::new(format!(
                    "{} candidates · {} eligible",
                    self.preview.entries.len(),
                    review_bytes(self.total_bytes)
                ))
                .color(MUTED),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                change_locations = ui.add(control_button("Change locations")).clicked();
                if partial || !self.preview.issues.is_empty() {
                    let label = if partial {
                        "Partial preview"
                    } else {
                        "Preview details"
                    };
                    if ui
                        .add(control_button(RichText::new(label).color(AMBER)))
                        .clicked()
                    {
                        self.show_details = true;
                    }
                }
            });
        });
        if let Some(error) = error {
            ui.colored_label(AMBER, error);
        }

        let full = ui.available_rect_before_wrap();
        let footer_rect = egui::Rect::from_min_max(
            egui::pos2(full.left(), (full.bottom() - FOOTER_HEIGHT).max(full.top())),
            full.max,
        );
        let body_rect = egui::Rect::from_min_max(
            full.min,
            egui::pos2(full.right(), (footer_rect.top() - GUTTER).max(full.top())),
        );
        ui.allocate_rect(full, egui::Sense::hover());
        let wide = body_rect.width() >= WIDE_REVIEW;
        let mut files_rect = body_rect;
        if wide {
            let mut sources_rect = body_rect;
            sources_rect.max.x =
                sources_rect.left() + (body_rect.width() * 0.26).clamp(244.0, 305.0);
            files_rect.min.x = sources_rect.right() + GUTTER;
            let mut sources = pane_ui(ui, "review_sources", sources_rect);
            review_frame().show(&mut sources, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Sources").size(16.0).strong());
                    ui.label(
                        RichText::new(self.groups.len().to_string())
                            .small()
                            .color(MUTED),
                    );
                });
                self.source_picker(ui, ui.available_height());
            });
        }
        let mut files = pane_ui(ui, "review_files", files_rect);
        review_frame().show(&mut files, |ui| self.files(ui, wide));
        self.footer(ui, footer_rect);

        if self.show_details {
            self.details(ui.ctx());
        }
        if let Some(indices) = self.confirm(ui.ctx()) {
            return ReviewAction::Delete(indices);
        }
        if change_locations {
            ReviewAction::ChangeLocations
        } else {
            ReviewAction::KeepReviewing
        }
    }

    fn source_picker(&mut self, ui: &mut egui::Ui, max_height: f32) -> bool {
        let choose_all = ui
            .add(control_button("All sources").selected(self.active_group.is_none()))
            .clicked();
        let mut new_active = if choose_all { None } else { self.active_group };
        if self.groups.len() >= 8 {
            let search = control_text_edit(ui, &mut self.source_filter).hint_text("Find a source");
            if ui.add(search.desired_width(f32::INFINITY)).changed() {
                let filter = self.source_filter.to_lowercase();
                self.visible_groups = self
                    .source_search
                    .iter()
                    .enumerate()
                    .filter(|(_, key)| key.contains(&filter))
                    .map(|(index, _)| index)
                    .collect();
                self.reset_source_scroll = true;
            }
        }
        let height = ui.available_height().min(max_height).max(0.0);
        if self.visible_groups.is_empty() {
            ui.label(
                RichText::new(if self.groups.is_empty() {
                    "No scanned sources."
                } else {
                    "No sources match."
                })
                .color(MUTED),
            );
        } else {
            new_active = self.source_rows(ui, height, new_active);
        }
        let active_changed = new_active != self.active_group;
        if active_changed {
            self.active_group = new_active;
            self.refresh_visible();
        }
        active_changed || choose_all
    }

    fn source_rows(
        &mut self,
        ui: &mut egui::Ui,
        height: f32,
        mut new_active: Option<usize>,
    ) -> Option<usize> {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = ROW_GAP;
            let mut list = egui::ScrollArea::vertical()
                .id_salt("preview_source_rows")
                .max_height(height)
                .min_scrolled_height(height)
                .auto_shrink([false, false]);
            if std::mem::take(&mut self.reset_source_scroll) {
                list = list.vertical_scroll_offset(0.0);
            }
            // Draw only the visible subset even when the preview spans hundreds of roots.
            #[cfg(test)]
            let mut rendered_rows = Vec::new();
            let output = list.show_rows(ui, ROW_HEIGHT, self.visible_groups.len(), |ui, rows| {
                for row in rows {
                    let index = self.visible_groups[row];
                    let group = &self.groups[index];
                    let selected_count = self.selection.group_counts[index];
                    let mut all =
                        !group.entries.is_empty() && selected_count == group.entries.len();
                    let mixed = selected_count > 0 && !all;
                    let active = self.active_group == Some(index);
                    let row = ui.push_id(index, |ui| {
                        review_row(ui, |ui| {
                            let checkbox = ui.add_enabled(
                                !group.entries.is_empty(),
                                egui::Checkbox::new(&mut all, "").indeterminate(mixed),
                            );
                            checkbox.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::Checkbox,
                                    ui.is_enabled() && !group.entries.is_empty(),
                                    all,
                                    format!(
                                        "Select all {} listed files from {}",
                                        group.entries.len(),
                                        group.name
                                    ),
                                )
                            });
                            #[cfg(test)]
                            record_rect(ui.ctx(), "cleaner_group", index, checkbox.rect);
                            if checkbox.changed() {
                                for &entry in &group.entries {
                                    self.selection.set(
                                        entry,
                                        all,
                                        &self.preview,
                                        &self.entry_groups,
                                    );
                                }
                            }
                            ui.vertical(|ui| {
                                ui.set_width(ui.available_width());
                                let title = RichText::new(&group.name).strong().color(if active {
                                    TEAL
                                } else {
                                    ui.visuals().text_color()
                                });
                                let choose = ui.add(
                                    egui::Label::new(title)
                                        .truncate()
                                        .sense(egui::Sense::click()),
                                );
                                choose.widget_info(|| {
                                    egui::WidgetInfo::selected(
                                        egui::WidgetType::SelectableLabel,
                                        ui.is_enabled(),
                                        active,
                                        &group.name,
                                    )
                                });
                                if choose
                                    .on_hover_text(format!(
                                        "{}\n{}",
                                        group.path.display(),
                                        kind_help(group.kind)
                                    ))
                                    .clicked()
                                {
                                    new_active = if active { None } else { Some(index) };
                                }
                                let details = group_description(group);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&details).small().color(if group.partial {
                                            AMBER
                                        } else {
                                            MUTED
                                        }),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(details);
                            });
                        })
                    });
                    #[cfg(test)]
                    rendered_rows.push((index, row.inner.rect));
                    line_after(ui, row.inner.rect);
                }
            });
            #[cfg(test)]
            record_viewport(
                ui.ctx(),
                "cleaner_source_list",
                output.inner_rect,
                rendered_rows,
            );
            #[cfg(not(test))]
            let _ = output;
        });
        new_active
    }

    fn files(&mut self, ui: &mut egui::Ui, wide: bool) {
        let mut filter_changed = false;
        let mut select_visible = false;
        ui.horizontal(|ui| {
            if wide {
                ui.label(RichText::new("Review files").size(16.0).strong());
            } else {
                let label = self
                    .active_group
                    .map_or("All sources", |index| self.groups[index].name.as_str());
                let menu = ui
                    .add_sized(
                        egui::vec2(166.0, CONTROL_HEIGHT),
                        control_button(label).right_text("▾").truncate(),
                    )
                    .on_hover_text(label);
                egui::Popup::menu(&menu)
                    .width(300.0)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        let limit = (ui.ctx().content_rect().height() * 0.45).min(320.0);
                        if self.source_picker(ui, limit) {
                            ui.close();
                        }
                    });
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                select_visible = ui
                    .add_enabled(!self.visible.is_empty(), control_button("Select visible"))
                    .on_hover_text("Select every file matching the chosen source and filter.")
                    .clicked();
                ui.label(
                    RichText::new(format!("{} shown", self.visible.len()))
                        .small()
                        .color(MUTED),
                );
                let width = ui.available_width().clamp(0.0, 380.0);
                let search = control_text_edit(ui, &mut self.filter)
                    .desired_width(width)
                    .hint_text("Filter by filename, path or source");
                filter_changed = ui.add(search).changed();
            });
        });
        if filter_changed {
            self.refresh_visible();
        }
        if select_visible {
            for &index in &self.visible {
                self.selection
                    .set(index, true, &self.preview, &self.entry_groups);
            }
        }
        if self.visible.is_empty() {
            ui.label(RichText::new(self.empty_message()).color(MUTED));
            ui.set_min_height(ui.available_height());
            return;
        }
        let height = ui.available_height().max(0.0);
        ui.spacing_mut().item_spacing.y = ROW_GAP;
        let mut list = egui::ScrollArea::vertical()
            .id_salt("cleanup_candidates")
            .max_height(height)
            .min_scrolled_height(height)
            .auto_shrink([false, false]);
        if std::mem::take(&mut self.reset_file_scroll) {
            list = list.vertical_scroll_offset(0.0);
        }
        let now = SystemTime::now();
        #[cfg(test)]
        let mut rendered_rows = Vec::new();
        let output = list.show_rows(ui, ROW_HEIGHT, self.visible.len(), |ui, rows| {
            for row in rows {
                let index = self.visible[row];
                let entry = &self.preview.entries[index];
                let was_selected = self.selection.indices.contains(&index);
                let mut selected = was_selected;
                let response = ui.push_id(index, |ui| {
                    review_row(ui, |ui| {
                        let checkbox = ui.checkbox(&mut selected, "");
                        checkbox.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Checkbox,
                                ui.is_enabled(),
                                selected,
                                format!("Select {}", entry.path.display()),
                            )
                        });
                        #[cfg(test)]
                        record_rect(ui.ctx(), "cleaner_entry", index, checkbox.rect);
                        let (left, right) = (ui.available_width() - 100.0, 91.0);
                        ui.vertical(|ui| {
                            ui.set_width(left.max(0.0));
                            let name = entry
                                .path
                                .file_name()
                                .unwrap_or(entry.path.as_os_str())
                                .to_string_lossy();
                            if ui
                                .add(
                                    egui::Label::new(RichText::new(name).strong())
                                        .truncate()
                                        .sense(egui::Sense::click()),
                                )
                                .on_hover_text(entry.path.to_string_lossy())
                                .clicked()
                            {
                                selected = !selected;
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(entry.path.to_string_lossy())
                                        .small()
                                        .color(MUTED),
                                )
                                .truncate(),
                            )
                            .on_hover_text(entry.path.to_string_lossy());
                        });
                        ui.vertical(|ui| {
                            ui.set_width(right);
                            ui.label(RichText::new(format_bytes(entry.bytes)));
                            ui.label(
                                RichText::new(format!(
                                    "{} days old",
                                    days_old(now, entry.modified)
                                ))
                                .small()
                                .color(MUTED),
                            );
                        });
                    })
                });
                if selected != was_selected {
                    self.selection
                        .set(index, selected, &self.preview, &self.entry_groups);
                }
                #[cfg(test)]
                rendered_rows.push((index, response.inner.rect));
                line_after(ui, response.inner.rect);
            }
        });
        #[cfg(test)]
        record_viewport(
            ui.ctx(),
            "cleaner_file_list",
            output.inner_rect,
            rendered_rows,
        );
        #[cfg(not(test))]
        let _ = output;
    }

    fn empty_message(&self) -> &'static str {
        if self.preview.entries.is_empty() {
            "No eligible files were listed in these locations."
        } else if self.filter.is_empty() {
            "No eligible files were listed for this source."
        } else {
            "No files match this filter."
        }
    }

    fn refresh_visible(&mut self) {
        let filter = self.filter.to_lowercase();
        let matches = |index: &usize| self.file_search[*index].contains(&filter);
        self.visible = if let Some(group) = self.active_group {
            self.groups[group]
                .entries
                .iter()
                .copied()
                .filter(matches)
                .collect()
        } else {
            (0..self.preview.entries.len()).filter(matches).collect()
        };
        self.reset_file_scroll = true;
    }

    fn footer(&mut self, ui: &mut egui::Ui, rect: egui::Rect) {
        ui.painter().rect_filled(rect, 9.0, SURFACE);
        let mut footer = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("review_footer")
                .max_rect(rect.shrink2(egui::vec2(12.0, 8.0)))
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        {
            let ui = &mut footer;
            let has_selection = !self.selection.indices.is_empty();
            let review = control_button(RichText::new("Review deletion…").strong().color(AMBER));
            if ui.add_enabled(has_selection, review).clicked() {
                let mut indices: Vec<_> = self.selection.indices.iter().copied().collect();
                indices.sort_unstable();
                let kinds = KINDS
                    .into_iter()
                    .skip(1)
                    .filter(|kind| {
                        indices
                            .iter()
                            .any(|&index| self.preview.entries[index].kind == *kind)
                    })
                    .collect();
                self.confirmation = Some(Confirmation { indices, kinds });
            }
            if ui
                .add_enabled(has_selection, control_button("Clear selection"))
                .clicked()
            {
                self.selection.indices.clear();
                self.selection.bytes = 0;
                self.selection.group_counts.fill(0);
                ui.ctx().request_repaint();
            }
        }
        footer.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(format!(
                    "{} selected · {}",
                    self.selection.indices.len(),
                    review_bytes(self.selection.bytes)
                ))
                .strong(),
            );
        });
    }

    fn details(&mut self, ctx: &egui::Context) {
        egui::Window::new("Preview details")
            .open(&mut self.show_details)
            .default_width(500.0)
            .show(ctx, |ui| {
                if self.preview.cancelled {
                    ui.colored_label(AMBER, "The scan was cancelled. The preview is partial.");
                }
                if self.preview.truncated {
                    ui.colored_label(
                        AMBER,
                        "The preview reached its limit. You can select the files listed.",
                    );
                }
                if !self.preview.incomplete_targets.is_empty() {
                    ui.label(format!(
                        "{} sources have partial results.",
                        self.preview.incomplete_targets.len()
                    ));
                }
                if !self.preview.issues.is_empty() {
                    ui.label(format!(
                        "{} files or folders could not be checked.",
                        self.preview.issues.len()
                    ));
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .show(ui, |ui| {
                            for issue in &self.preview.issues {
                                ui.label(RichText::new(issue).small().color(MUTED));
                            }
                        });
                }
            });
    }

    fn confirm(&mut self, ctx: &egui::Context) -> Option<Vec<usize>> {
        let confirmation = self.confirmation.as_ref()?;
        let count = confirmation.indices.len();
        let mut delete = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("confirm_cleanup")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 64.0).clamp(280.0, 580.0));
            ui.label(RichText::new("Permanently delete selected files?").size(23.0).strong());
            ui.label(RichText::new(format!("{count} files · {} of logical file data", review_bytes(self.selection.bytes))).color(AMBER));
            ui.label("These files will be removed directly. They will bypass the Recycle Bin and Trash. The cleaner rechecks each file and skips files that changed or became unsafe.");
            if !confirmation.kinds.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("Close the affected applications before deleting their caches.").color(AMBER));
                egui::ScrollArea::vertical().id_salt("cleanup_effects").max_height(90.0).show(ui, |ui| {
                    for &kind in &confirmation.kinds { ui.label(RichText::new(kind_help(kind)).small().color(MUTED)); }
                });
            }
            ui.add_space(8.0);
            egui::ScrollArea::vertical().id_salt("cleanup_confirmation_files")
                .max_height((ctx.content_rect().height() * 0.22).clamp(80.0, 190.0))
                .show_rows(ui, 22.0, count, |ui, rows| {
                    for row in rows {
                        let entry = &self.preview.entries[confirmation.indices[row]];
                        ui.add_sized(egui::vec2(ui.available_width(), 22.0), egui::Label::new(RichText::new(entry.path.to_string_lossy()).small()).truncate())
                            .on_hover_text(entry.path.to_string_lossy());
                    }
                });
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                cancel = ui.add(control_button("Keep files")).clicked();
                delete = ui.add_enabled(count > 0, control_button(RichText::new(format!("Delete {count} files permanently"))
                    .color(Color32::from_rgb(45, 28, 9)).strong()).fill(AMBER)).clicked();
            });
        });
        if delete {
            return self
                .confirmation
                .take()
                .map(|confirmation| confirmation.indices);
        }
        if cancel || modal.should_close() {
            self.confirmation = None;
        }
        None
    }
}

impl Selection {
    fn set(
        &mut self,
        index: usize,
        selected: bool,
        preview: &CleanupPreview,
        groups: &[Option<usize>],
    ) {
        let bytes = u128::from(preview.entries[index].bytes);
        if selected && self.indices.insert(index) {
            self.bytes += bytes;
            if let Some(group) = groups[index] {
                self.group_counts[group] += 1;
            }
        } else if !selected && self.indices.remove(&index) {
            self.bytes -= bytes;
            if let Some(group) = groups[index] {
                self.group_counts[group] -= 1;
            }
        }
    }
}

fn control_button(text: impl Into<egui::WidgetText>) -> egui::Button<'static> {
    egui::Button::new(text).min_size(egui::vec2(0.0, CONTROL_HEIGHT))
}

fn review_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(PANEL)
        .corner_radius(10)
        .inner_margin(10)
}

fn pane_ui(parent: &mut egui::Ui, id: &str, rect: egui::Rect) -> egui::Ui {
    let mut child = parent.new_child(
        egui::UiBuilder::new()
            .id_salt(id)
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(parent.clip_rect().intersect(rect));
    child
}

fn review_row(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) -> egui::Response {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), ROW_HEIGHT),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_height(ROW_HEIGHT);
            ui.spacing_mut().item_spacing.y = 2.0;
            contents(ui);
        },
    )
    .response
}

fn line_after(ui: &egui::Ui, row: egui::Rect) {
    ui.painter().hline(
        row.x_range(),
        row.bottom() + ROW_GAP * 0.5,
        egui::Stroke::new(1.0_f32, SURFACE),
    );
}

fn days_old(now: SystemTime, modified: SystemTime) -> u64 {
    now.duration_since(modified).unwrap_or_default().as_secs() / 86_400
}

fn review_bytes(bytes: u128) -> String {
    format_bytes(bytes.min(u128::from(u64::MAX)) as u64)
}

fn group_description(group: &PreviewGroup) -> String {
    let age = match group.age_days {
        Some((youngest, oldest)) if youngest == oldest => format!(" · {youngest} days old"),
        Some((youngest, oldest)) => format!(" · {youngest}–{oldest} days old"),
        None => String::new(),
    };
    let partial = if group.partial { " · partial" } else { "" };
    format!(
        "{} listed files · {}{partial}{age}",
        group.entries.len(),
        review_bytes(group.bytes)
    )
}

#[cfg(test)]
fn record_rect(ctx: &egui::Context, kind: &str, index: usize, rect: egui::Rect) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::new((kind, index)), rect));
}

#[cfg(test)]
fn record_viewport(
    ctx: &egui::Context,
    kind: &str,
    rect: egui::Rect,
    rows: Vec<(usize, egui::Rect)>,
) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::new(kind), (rect, rows)));
}

fn kind_name(kind: TargetKind) -> &'static str {
    match kind {
        TargetKind::Temporary => "Temporary files",
        TargetKind::BrowserCache => "Browser caches",
        TargetKind::AppCache => "Application caches",
        TargetKind::ShaderCache => "Shader caches",
        TargetKind::BuildCache => "Build and package caches",
    }
}

fn kind_help(kind: TargetKind) -> &'static str {
    match kind {
        TargetKind::Temporary => {
            "Only .tmp, .temp and .dmp files directly inside the folder are considered."
        }
        TargetKind::BrowserCache => {
            "Close the browser first. Cached website files and compiled scripts are downloaded or regenerated. First loads may be slower and cached pages may be unavailable offline."
        }
        TargetKind::AppCache => {
            "Close affected applications first. Cached assets and generated data may be downloaded or recreated. Some cached content may be unavailable offline."
        }
        TargetKind::ShaderCache => {
            "Close games and graphics applications first. Shaders are compiled again as needed, which can cause initial rendering delays or stutter."
        }
        TargetKind::BuildCache => {
            "Close build tools first. Dependencies may need downloading again and generated artifacts need rebuilding. Later builds can take longer and need network access."
        }
    }
}

fn issues(ui: &mut egui::Ui, title: &str, entries: &[String]) {
    if entries.is_empty() {
        return;
    }
    ui.collapsing(format!("{title} ({})", entries.len()), |ui| {
        egui::ScrollArea::vertical()
            .max_height(150.0)
            .show(ui, |ui| {
                for entry in entries {
                    ui.label(RichText::new(entry).small().color(MUTED));
                }
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    const WIDE: Vec2 = Vec2::new(1073.0, 707.0);
    const COMPACT: Vec2 = Vec2::new(790.0, 540.0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "spacewiz-cleaner-ui-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn state(&self) -> CleanerUi {
            let targets = vec![cleaner::fixture_target(self.0.clone())];
            let preview = CleanupPreview {
                entries: vec![
                    cleaner::fixture_entry(self.0.join("first.tmp"), 1024),
                    cleaner::fixture_entry(self.0.join("second.tmp"), 2048),
                ],
                ..Default::default()
            };
            make_state(targets, preview)
        }

        fn large_state(&self) -> CleanerUi {
            let mut targets = Vec::new();
            let mut entries = Vec::new();
            for index in 0..250 {
                let name = format!("Fixture cache {index:03}");
                let path = self.0.join(format!("source-{index:03}"));
                std::fs::create_dir(&path).unwrap();
                let mut target = cleaner::fixture_target(path.clone());
                target.name = name.clone();
                target.kind = TargetKind::BrowserCache;
                let mut template = cleaner::fixture_entry(path.join("template.tmp"), 1024);
                template.target_name = name;
                template.kind = target.kind;
                for file in 0..80 {
                    let mut entry = template.clone();
                    entry.path = path.join(format!("file-{file:03}.tmp"));
                    entries.push(entry);
                }
                targets.push(target);
            }
            make_state(
                targets,
                CleanupPreview {
                    entries,
                    ..Default::default()
                },
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn make_state(targets: Vec<CleanupTarget>, preview: CleanupPreview) -> CleanerUi {
        CleanerUi {
            chosen_targets: (0..targets.len()).collect(),
            review: Some(Box::new(Review::new(&targets, preview))),
            targets: Some(targets),
            ..Default::default()
        }
    }

    #[test]
    fn refreshing_locations_preserves_opt_ins_by_path() {
        let first = Fixture::new();
        let second = Fixture::new();
        let mut state = first.state();
        let original = state.targets.as_ref().unwrap()[0].clone();
        let mut new_cache = cleaner::fixture_target(second.0.clone());
        new_cache.default_selected = false;
        // Discovery can reorder its results or acquire a new handle for a
        // browser cache that was recreated in the same location.
        let (sender, receiver) = mpsc::channel();
        state.discovery = Some(receiver);
        sender.send(vec![new_cache, original]).unwrap();
        state.poll();
        assert_eq!(state.chosen_targets, HashSet::from([1]));
    }

    fn context() -> egui::Context {
        let ctx = egui::Context::default();
        ctx.global_style_mut(|style| {
            style.animation_time = 0.0;
            style.spacing.item_spacing = Vec2::new(9.0, 9.0);
            style.spacing.interact_size.y = CONTROL_HEIGHT;
            style.spacing.button_padding = Vec2::new(12.0, 7.0);
            style
                .text_styles
                .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
            style
                .text_styles
                .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
            style
                .text_styles
                .insert(egui::TextStyle::Small, egui::FontId::proportional(12.0));
        });
        ctx
    }

    fn draw_at(
        ctx: &egui::Context,
        cleaner: &mut CleanerUi,
        size: Vec2,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            },
            |ui| {
                egui::Panel::top("fixture_commands")
                    .exact_size(58.0)
                    .show_inside(ui, |_| {});
                egui::Panel::bottom("fixture_status")
                    .exact_size(40.0)
                    .show_inside(ui, |_| {});
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(20, 10)))
                    .show_inside(ui, |ui| cleaner.show(ui));
            },
        )
    }

    fn draw(
        ctx: &egui::Context,
        cleaner: &mut CleanerUi,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        draw_at(ctx, cleaner, WIDE, events)
    }

    fn click_at(
        ctx: &egui::Context,
        cleaner: &mut CleanerUi,
        size: Vec2,
        position: egui::Pos2,
    ) -> egui::FullOutput {
        let mut output = None;
        for pressed in [true, false] {
            output = Some(draw_at(
                ctx,
                cleaner,
                size,
                vec![
                    egui::Event::PointerMoved(position),
                    egui::Event::PointerButton {
                        pos: position,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            ));
        }
        output.unwrap()
    }

    fn click(
        ctx: &egui::Context,
        cleaner: &mut CleanerUi,
        position: egui::Pos2,
    ) -> egui::FullOutput {
        click_at(ctx, cleaner, WIDE, position)
    }

    fn recorded_checkbox(ctx: &egui::Context, kind: &str, index: usize) -> egui::Pos2 {
        ctx.data(|data| data.get_temp::<egui::Rect>(egui::Id::new((kind, index))))
            .unwrap()
            .center()
    }

    fn text_position(output: &egui::FullOutput, text: &str) -> egui::Pos2 {
        output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(shape) if shape.galley.text() == text => {
                    Some(shape.visual_bounding_rect().center())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("Missing rendered text {text:?}"))
    }

    fn has_text(output: &egui::FullOutput, text: &str) -> bool {
        output.shapes.iter().any(|shape| matches!(&shape.shape, egui::epaint::Shape::Text(shape) if shape.galley.text() == text))
    }

    type Viewport = (egui::Rect, Vec<(usize, egui::Rect)>);

    fn viewport(ctx: &egui::Context, id: &str) -> Viewport {
        ctx.data(|data| data.get_temp(egui::Id::new(id))).unwrap()
    }

    #[test]
    fn checkbox_updates_total_immediately_and_modal_cancel_allows_reselection() {
        let fixture = Fixture::new();
        let mut cleaner = fixture.state();
        let ctx = context();
        draw(&ctx, &mut cleaner, Vec::new());
        assert!(
            cleaner
                .review
                .as_ref()
                .unwrap()
                .selection
                .indices
                .is_empty()
        );
        let first = recorded_checkbox(&ctx, "cleaner_entry", 0);
        let output = click(&ctx, &mut cleaner, first);
        let review = cleaner.review.as_ref().unwrap();
        assert_eq!(review.selection.indices, HashSet::from([0]));
        assert_eq!(review.selection.group_counts, vec![1]);
        assert!(has_text(
            &output,
            &format!("1 selected · {}", format_bytes(1024))
        ));

        let review = text_position(&output, "Review deletion…");
        click(&ctx, &mut cleaner, review);
        assert!(cleaner.review.as_ref().unwrap().confirmation.is_some());
        let output = draw(&ctx, &mut cleaner, Vec::new());
        assert!(has_text(&output, "Permanently delete selected files?"));
        let keep = text_position(&output, "Keep files");
        click(&ctx, &mut cleaner, keep);
        assert!(cleaner.review.as_ref().unwrap().confirmation.is_none());
        assert!(cleaner.job.is_none());
        draw(&ctx, &mut cleaner, Vec::new());
        click(&ctx, &mut cleaner, first);
        assert!(
            cleaner
                .review
                .as_ref()
                .unwrap()
                .selection
                .indices
                .is_empty()
        );
        let second = recorded_checkbox(&ctx, "cleaner_entry", 1);
        let output = click(&ctx, &mut cleaner, second);
        assert_eq!(
            cleaner.review.as_ref().unwrap().selection.indices,
            HashSet::from([1])
        );
        assert!(has_text(
            &output,
            &format!("1 selected · {}", format_bytes(2048))
        ));
        let clear = text_position(&output, "Clear selection");
        let output = click(&ctx, &mut cleaner, clear);
        let selection = &cleaner.review.as_ref().unwrap().selection;
        assert!(selection.indices.is_empty());
        assert_eq!(selection.group_counts, vec![0]);
        assert!(has_text(&output, "0 selected · 0 B"));
        assert!(cleaner.job.is_none());
        assert!(std::fs::read_dir(&fixture.0).unwrap().next().is_none());
    }

    #[test]
    fn changing_locations_invalidates_preview_only_when_selection_changes() {
        let fixture = Fixture::new();
        let mut cleaner = fixture.state();
        let ctx = context();
        let output = draw(&ctx, &mut cleaner, Vec::new());
        let locations = text_position(&output, "Change locations");
        click(&ctx, &mut cleaner, locations);
        let output = draw(&ctx, &mut cleaner, Vec::new());
        assert!(cleaner.review.is_some());
        assert!(cleaner.sources_open);

        let back = text_position(&output, "Back to review");
        click(&ctx, &mut cleaner, back);
        let output = draw(&ctx, &mut cleaner, Vec::new());
        assert!(cleaner.review.is_some());
        assert!(!cleaner.sources_open);

        let locations = text_position(&output, "Change locations");
        click(&ctx, &mut cleaner, locations);
        draw(&ctx, &mut cleaner, Vec::new());
        let target = recorded_checkbox(&ctx, "cleaner_target", 0);
        click(&ctx, &mut cleaner, target);
        assert!(cleaner.chosen_targets.is_empty());
        assert!(cleaner.review.is_none());
        click(&ctx, &mut cleaner, target);
        assert_eq!(cleaner.chosen_targets, HashSet::from([0]));
        assert!(cleaner.review.is_none());
        assert!(cleaner.job.is_none());
    }

    #[test]
    fn preserved_replacement_is_visible_with_its_recovery_path() {
        let fixture = Fixture::new();
        let path = fixture.0.join("preserved-change.tmp");
        let mut cleaner = fixture.state();
        cleaner.review = None;
        cleaner.report = Some(CleanupReport {
            retained_files: vec![path.clone()],
            ..Default::default()
        });
        let output = draw(&context(), &mut cleaner, Vec::new());
        assert!(has_text(&output, "Cleanup stopped"));
        assert!(has_text(
            &output,
            "A changed file was preserved for recovery. Cleanup stopped."
        ));
        assert!(has_text(&output, &path.to_string_lossy()));
        assert!(cleaner.job.is_none());
        assert!(cleaner.reveal_job.is_none());
    }

    #[test]
    fn optional_cache_sources_and_group_selection_require_explicit_actions() {
        let fixture = Fixture::new();
        let cache_dir = Fixture::new();
        let temporary = cleaner::fixture_target(fixture.0.clone());
        let mut cache = cleaner::fixture_target(cache_dir.0.clone());
        cache.name = "Chrome code cache".into();
        cache.kind = TargetKind::BrowserCache;
        cache.recursive = true;
        cache.default_selected = false;
        let targets = vec![temporary, cache.clone()];
        let first = cleaner::fixture_entry(fixture.0.join("first.tmp"), 1024);
        let mut second = cleaner::fixture_entry(cache_dir.0.join("second.cache"), 2048);
        second.target_name = cache.name.clone();
        second.kind = TargetKind::BrowserCache;
        let mut review = Review::new(
            &targets,
            CleanupPreview {
                entries: vec![first, second],
                ..Default::default()
            },
        );
        assert_eq!(review.groups[0].name, cache.name);
        assert_eq!(review.groups[0].bytes, 2048);
        assert_eq!(review.groups[0].entries, vec![1]);
        review.filter = "CHROME CODE".into();
        review.refresh_visible();
        assert_eq!(review.visible, vec![1]);
        review.filter.clear();
        review.refresh_visible();

        let ctx = context();
        let (sender, receiver) = mpsc::channel();
        let mut cleaner = CleanerUi {
            discovery: Some(receiver),
            ..Default::default()
        };
        sender.send(targets).unwrap();
        draw(&ctx, &mut cleaner, Vec::new());
        assert_eq!(cleaner.chosen_targets, HashSet::from([0]));
        assert!(cleaner.review.is_none());
        let cache_category = ctx
            .data(|data| {
                data.get_temp::<egui::Rect>(egui::Id::new(("cleaner_kind", "Browser caches")))
            })
            .unwrap()
            .center();
        click(&ctx, &mut cleaner, cache_category);
        assert_eq!(cleaner.chosen_targets, HashSet::from([0, 1]));

        let (sender, receiver) = mpsc::channel();
        cleaner.job = Some(Job {
            receiver,
            cancelled: Arc::new(AtomicBool::new(false)),
            deleting: false,
        });
        sender
            .send(JobResult::Preview(Box::new(review)))
            .ok()
            .unwrap();
        draw(&ctx, &mut cleaner, Vec::new());
        assert!(!cleaner.sources_open);
        assert!(
            cleaner
                .review
                .as_ref()
                .unwrap()
                .selection
                .indices
                .is_empty()
        );
        let cache_files = recorded_checkbox(&ctx, "cleaner_group", 0);
        let output = click(&ctx, &mut cleaner, cache_files);
        assert_eq!(
            cleaner.review.as_ref().unwrap().selection.indices,
            HashSet::from([1])
        );
        assert!(has_text(
            &output,
            &format!("1 selected · {}", format_bytes(2048))
        ));
        let cache_name = text_position(&output, &cache.name);
        click(&ctx, &mut cleaner, cache_name);
        assert_eq!(cleaner.review.as_ref().unwrap().visible, vec![1]);
        let output = draw(&ctx, &mut cleaner, Vec::new());
        let review = text_position(&output, "Review deletion…");
        click(&ctx, &mut cleaner, review);
        let output = draw(&ctx, &mut cleaner, Vec::new());
        assert!(has_text(
            &output,
            "Close the affected applications before deleting their caches."
        ));
        let keep = text_position(&output, "Keep files");
        click(&ctx, &mut cleaner, keep);
        assert!(cleaner.job.is_none());
        assert!(std::fs::read_dir(&fixture.0).unwrap().next().is_none());
    }

    #[test]
    fn incomplete_empty_source_and_scan_issues_remain_accessible() {
        let fixture = Fixture::new();
        let target = cleaner::fixture_target(fixture.0.clone());
        let preview = CleanupPreview {
            incomplete_targets: vec![target.path.clone()],
            issues: vec!["Fixture read error".into()],
            ..Default::default()
        };
        let mut cleaner = make_state(vec![target], preview);
        let group = &cleaner.review.as_ref().unwrap().groups[0];
        assert!(group.partial && group.entries.is_empty());
        let ctx = context();
        let output = draw(&ctx, &mut cleaner, Vec::new());
        assert!(has_text(&output, "0 listed files · 0 B · partial"));
        assert!(has_text(
            &output,
            "No eligible files were listed in these locations."
        ));
        let details = text_position(&output, "Partial preview");
        click(&ctx, &mut cleaner, details);
        let output = draw(&ctx, &mut cleaner, Vec::new());
        assert!(has_text(&output, "Fixture read error"));
    }

    #[test]
    fn compact_source_picker_filters_files_and_keeps_review_reachable() {
        let fixture = Fixture::new();
        let mut cleaner = fixture.state();
        let ctx = context();
        let output = draw_at(&ctx, &mut cleaner, COMPACT, Vec::new());
        let menu = text_position(&output, "All sources");
        click_at(&ctx, &mut cleaner, COMPACT, menu);
        let output = draw_at(&ctx, &mut cleaner, COMPACT, Vec::new());
        let group = cleaner.review.as_ref().unwrap().groups[0].name.clone();
        let source = text_position(&output, &group);
        click_at(&ctx, &mut cleaner, COMPACT, source);
        assert_eq!(cleaner.review.as_ref().unwrap().active_group, Some(0));

        let output = draw_at(&ctx, &mut cleaner, COMPACT, Vec::new());
        let filter = text_position(&output, "Filter by filename, path or source");
        click_at(&ctx, &mut cleaner, COMPACT, filter);
        let output = draw_at(
            &ctx,
            &mut cleaner,
            COMPACT,
            vec![egui::Event::Text("SECOND".into())],
        );
        assert_eq!(cleaner.review.as_ref().unwrap().visible, vec![1]);
        let select = text_position(&output, "Select visible");
        let output = click_at(&ctx, &mut cleaner, COMPACT, select);
        assert_eq!(
            cleaner.review.as_ref().unwrap().selection.indices,
            HashSet::from([1])
        );
        let review = text_position(&output, "Review deletion…");
        click_at(&ctx, &mut cleaner, COMPACT, review);
        let output = draw_at(&ctx, &mut cleaner, COMPACT, Vec::new());
        let keep = text_position(&output, "Keep files");
        click_at(&ctx, &mut cleaner, COMPACT, keep);
        assert!(cleaner.review.as_ref().unwrap().confirmation.is_none());
        assert!(cleaner.job.is_none());
    }

    #[test]
    fn nested_sources_only_count_entries_scanned_from_their_root() {
        let fixture = Fixture::new();
        let nested = fixture.0.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let mut outer_target = cleaner::fixture_target(fixture.0.clone());
        let mut inner_target = cleaner::fixture_target(nested.clone());
        outer_target.name = "Same cache name".into();
        inner_target.name = outer_target.name.clone();

        let mut outer_entry = cleaner::fixture_entry(fixture.0.join("outer.tmp"), 1024);
        outer_entry.path = nested.join("outer.tmp");
        outer_entry.target_name = outer_target.name.clone();
        let mut inner_entry = cleaner::fixture_entry(nested.join("inner.tmp"), 2048);
        inner_entry.target_name = inner_target.name.clone();

        let review = Review::new(
            &[outer_target, inner_target],
            CleanupPreview {
                entries: vec![outer_entry, inner_entry],
                ..Default::default()
            },
        );
        assert_eq!(review.groups[0].path, nested);
        assert_eq!(review.groups[0].entries, vec![1]);
        assert_eq!(review.groups[1].entries, vec![0]);
        assert_eq!(review.total_bytes, 3072);
    }

    fn assert_fixed_stride(view: &Viewport, minimum: usize) -> usize {
        let (clip, rows) = view;
        assert!(rows.len() <= 16, "virtualized row count: {}", rows.len());
        let full = rows
            .iter()
            .filter(|(_, row)| clip.expand(0.5).contains_rect(*row))
            .count();
        assert!(
            full >= minimum,
            "only {full} fully visible rows within {clip:?}, rows: {rows:?}"
        );
        for pair in rows.windows(2) {
            let stride = pair[1].1.center().y - pair[0].1.center().y;
            assert!(
                (stride - ROW_HEIGHT - ROW_GAP).abs() <= 0.5,
                "row stride was {stride}"
            );
        }
        full
    }

    fn scroll(
        ctx: &egui::Context,
        cleaner: &mut CleanerUi,
        size: Vec2,
        position: egui::Pos2,
        amount: f32,
    ) {
        draw_at(
            ctx,
            cleaner,
            size,
            vec![
                egui::Event::PointerMoved(position),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -amount),
                    modifiers: egui::Modifiers::NONE,
                    phase: egui::TouchPhase::Move,
                },
            ],
        );
        for _ in 0..20 {
            draw_at(ctx, cleaner, size, Vec::new());
        }
    }

    #[test]
    fn review_uses_remaining_height_and_scrolls_each_virtual_list_independently() {
        let fixture = Fixture::new();
        let mut cleaner = fixture.large_state();
        let ctx = context();
        let output = draw_at(&ctx, &mut cleaner, WIDE, Vec::new());
        let footer = text_position(&output, "Review deletion…");
        let wide_files = viewport(&ctx, "cleaner_file_list");
        let sources = viewport(&ctx, "cleaner_source_list");
        let wide_count = assert_fixed_stride(&wide_files, 8);
        let source_count = assert_fixed_stride(&sources, 6);
        assert!(wide_files.0.width() > sources.0.width() * 2.0);
        assert!(wide_files.0.bottom() < footer.y);
        assert!(wide_files.0.bottom() > footer.y - 60.0);
        assert_eq!(wide_files.1[0].0, 0);
        assert_eq!(sources.1[0].0, 0);

        scroll(&ctx, &mut cleaner, WIDE, sources.0.center(), 6000.0);
        let mid_sources = viewport(&ctx, "cleaner_source_list");
        assert!(mid_sources.1[0].0 > 100 && mid_sources.1[0].0 < 200);
        assert_fixed_stride(&mid_sources, 5);
        assert_eq!(viewport(&ctx, "cleaner_file_list").1[0].0, 0);

        scroll(&ctx, &mut cleaner, WIDE, wide_files.0.center(), 440_000.0);
        let mid_files = viewport(&ctx, "cleaner_file_list");
        assert!(mid_files.1[0].0 > 7_000 && mid_files.1[0].0 < 13_000);
        assert_fixed_stride(&mid_files, 7);
        assert_eq!(
            viewport(&ctx, "cleaner_source_list").1[0].0,
            mid_sources.1[0].0
        );
        let output = draw_at(&ctx, &mut cleaner, WIDE, Vec::new());
        assert_eq!(text_position(&output, "Review deletion…"), footer);
        assert!(
            cleaner
                .review
                .as_ref()
                .unwrap()
                .selection
                .indices
                .is_empty()
        );

        let filter = text_position(&output, "Find a source");
        click_at(&ctx, &mut cleaner, WIDE, filter);
        draw_at(
            &ctx,
            &mut cleaner,
            WIDE,
            vec![egui::Event::Text("SOURCE-249".into())],
        );
        let output = draw_at(&ctx, &mut cleaner, WIDE, Vec::new());
        assert_eq!(cleaner.review.as_ref().unwrap().visible_groups, vec![249]);
        let source = text_position(&output, "Fixture cache 249");
        click_at(&ctx, &mut cleaner, WIDE, source);
        let view = cleaner.review.as_ref().unwrap();
        assert_eq!(view.active_group, Some(249));
        assert_eq!(view.visible, (19_920..20_000).collect::<Vec<_>>());
        assert_eq!(viewport(&ctx, "cleaner_file_list").1[0].0, 19_920);

        let ctx = context();
        let output = draw_at(&ctx, &mut cleaner, COMPACT, Vec::new());
        let compact_files = viewport(&ctx, "cleaner_file_list");
        let compact_count = assert_fixed_stride(&compact_files, 5);
        assert!(compact_files.0.bottom() < text_position(&output, "Review deletion…").y);
        assert!(compact_files.0.width() > 690.0);
        assert!(has_text(&output, "Fixture cache 249"));
        eprintln!(
            "Fully visible rows: {wide_count} wide files, {source_count} wide sources, {compact_count} compact files"
        );
    }
}
