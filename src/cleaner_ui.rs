use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText, Vec2};

use crate::app::format_bytes;
use crate::cache_catalog::TargetKind;
use crate::cleaner::{self, CleanupPreview, CleanupReport, CleanupTarget};
use crate::icons::{self, Icon};

const PANEL: Color32 = Color32::from_rgb(23, 28, 37);
const SURFACE: Color32 = Color32::from_rgb(30, 36, 47);
const MUTED: Color32 = Color32::from_rgb(142, 154, 171);
const TEAL: Color32 = Color32::from_rgb(111, 226, 189);
const AMBER: Color32 = Color32::from_rgb(246, 180, 95);

enum JobResult {
    Preview(CleanupPreview, Vec<PreviewGroup>),
    Clean(CleanupReport),
}

struct PreviewGroup {
    name: String,
    path: PathBuf,
    kind: TargetKind,
    entries: Vec<usize>,
    bytes: u64,
    age_days: Option<(u64, u64)>,
    partial: bool,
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
    preview: Option<CleanupPreview>,
    selected: HashSet<usize>,
    job: Option<Job>,
    report: Option<CleanupReport>,
    error: Option<String>,
    filter: String,
    visible: Vec<usize>,
    groups: Vec<PreviewGroup>,
    active_group: Option<usize>,
    confirmation: bool,
    reveal_job: Option<Receiver<Result<(), String>>>,
}

impl CleanerUi {
    pub fn show(&mut self, ui: &mut egui::Ui) {
        self.poll();
        if self.targets.is_none() && self.discovery.is_none() {
            let (sender, receiver) = mpsc::channel();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let _ = sender.send(cleaner::discover_targets());
                ctx.request_repaint();
            });
            self.discovery = Some(receiver);
        }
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
                ui.add_space(28.0);
                ui.horizontal(|ui| {
                    icons::ui(ui, Icon::Cleaner, 26.0, AMBER);
                    ui.label(RichText::new("Cache cleanup").size(28.0).strong());
                });
                ui.label(RichText::new("Preview files modified over 7 days ago in recognized temporary and cache locations. Choose what to remove after the preview. Links and hard-linked files are excluded, and folders are kept.").color(MUTED));
                ui.add_space(22.0);

                ui.add_enabled_ui(!busy, |ui| self.target_picker(ui));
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
                ui.add_enabled_ui(!busy, |ui| self.preview_panel(ui));
                ui.add_space(24.0);
                });
                });
            });

        if self.confirmation {
            self.confirm(ui.ctx());
        }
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
            return;
        }
        let mut changed = false;
        let mut preview_clicked = false;
        if targets.iter().any(|target| target.discovery_limited) {
            ui.colored_label(
                AMBER,
                "Location discovery reached its limit. The source list is incomplete.",
            );
        }
        egui::Frame::new().fill(PANEL).corner_radius(12).inner_margin(16).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                icons::ui(ui, Icon::Folder, 22.0, AMBER);
                ui.toggle_value(&mut self.sources_open, format!("Sources ({}/{})", self.chosen_targets.len(), targets.len()));
                let preview_label = if self.chosen_targets.len() == 1 { "Preview 1 location".into() } else { format!("Preview {} locations", self.chosen_targets.len()) };
                let button = egui::Button::new(RichText::new(preview_label).color(Color32::from_rgb(17, 30, 27)).strong()).fill(TEAL).min_size(Vec2::new(158.0, 38.0));
                preview_clicked = ui.add_enabled(!self.chosen_targets.is_empty(), button).clicked();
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
            self.invalidate_preview();
        }
        if preview_clicked {
            self.start_preview(ui.ctx());
        }
    }

    fn invalidate_preview(&mut self) {
        self.preview = None;
        self.selected.clear();
        self.visible.clear();
        self.groups.clear();
        self.active_group = None;
        self.confirmation = false;
        self.filter.clear();
    }

    fn source_results(&mut self, ui: &mut egui::Ui) {
        if self.groups.is_empty() {
            return;
        }
        ui.add_space(18.0);
        ui.label(RichText::new("Preview by source").size(19.0).strong());
        ui.label(RichText::new("Checkboxes select each source’s listed files. Click a source name to inspect its files.").small().color(MUTED));
        let mut active_changed = false;
        egui::Frame::new()
            .fill(PANEL)
            .corner_radius(10)
            .inner_margin(10)
            .show(ui, |ui| {
                let height =
                    (self.groups.len() as f32 * (48.0 + ui.spacing().item_spacing.y)).min(172.0);
                egui::ScrollArea::vertical()
                    .id_salt("cleaner_preview_sources")
                    .min_scrolled_height(height)
                    .max_height(height)
                    .auto_shrink([false, true])
                    .show_rows(ui, 48.0, self.groups.len(), |ui, rows| {
                        for index in rows {
                            let group = &self.groups[index];
                            ui.push_id(index, |ui| {
                                ui.horizontal(|ui| {
                                    ui.set_min_height(48.0);
                                    let any = group
                                        .entries
                                        .iter()
                                        .any(|entry| self.selected.contains(entry));
                                    let mut all = !group.entries.is_empty()
                                        && group
                                            .entries
                                            .iter()
                                            .all(|entry| self.selected.contains(entry));
                                    let mixed = any && !all;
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
                                    ui.ctx().data_mut(|data| {
                                        data.insert_temp(
                                            egui::Id::new(("cleaner_group", index)),
                                            checkbox.rect,
                                        )
                                    });
                                    if checkbox.changed() {
                                        for entry in &group.entries {
                                            if all {
                                                self.selected.insert(*entry);
                                            } else {
                                                self.selected.remove(entry);
                                            }
                                        }
                                    }
                                    ui.vertical(|ui| {
                                        let active = self.active_group == Some(index);
                                        if ui
                                            .add(
                                                egui::Button::selectable(
                                                    active,
                                                    RichText::new(&group.name).strong(),
                                                )
                                                .frame(false)
                                                .truncate(),
                                            )
                                            .on_hover_text(kind_help(group.kind))
                                            .clicked()
                                        {
                                            self.active_group =
                                                if active { None } else { Some(index) };
                                            active_changed = true;
                                        }
                                        let age = match group.age_days {
                                            Some((youngest, oldest)) if youngest == oldest => {
                                                format!(" · {youngest} days old")
                                            }
                                            Some((youngest, oldest)) => {
                                                format!(" · {youngest}–{oldest} days old")
                                            }
                                            None => String::new(),
                                        };
                                        let partial =
                                            if group.partial { " · partial" } else { "" };
                                        ui.label(
                                            RichText::new(format!(
                                                "{} listed files · {}{age}{partial}",
                                                group.entries.len(),
                                                format_bytes(group.bytes)
                                            ))
                                            .small()
                                            .color(if group.partial { AMBER } else { MUTED }),
                                        );
                                    });
                                });
                            });
                        }
                    });
            });
        if self.active_group.is_some() && ui.link("Show all sources").clicked() {
            self.active_group = None;
            active_changed = true;
        }
        if active_changed && let Some(preview) = &self.preview {
            self.visible = matching_entries(
                preview,
                &self.filter,
                self.active_group.and_then(|index| self.groups.get(index)),
            );
        }
    }

    fn preview_panel(&mut self, ui: &mut egui::Ui) {
        if self.preview.is_some() {
            self.source_results(ui);
        }
        let Some(preview) = &self.preview else {
            return;
        };
        ui.add_space(18.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Review files").size(20.0).strong());
            let total = preview
                .entries
                .iter()
                .fold(0_u64, |total, entry| total.saturating_add(entry.bytes));
            ui.label(
                RichText::new(format!(
                    "{} candidates · {} eligible in preview",
                    preview.entries.len(),
                    format_bytes(total)
                ))
                .color(MUTED),
            );
            if preview.cancelled {
                ui.colored_label(AMBER, "Partial preview · scan cancelled");
            }
            if preview.truncated {
                ui.colored_label(
                    AMBER,
                    "Preview limit reached · only listed files can be selected",
                );
            }
        });
        issues(ui, "Files that could not be checked", &preview.issues);
        if preview.entries.is_empty() {
            ui.add_space(12.0);
            ui.label(
                RichText::new("No eligible files were listed in these locations.").color(TEAL),
            );
            return;
        }
        ui.add_space(8.0);
        let mut filter_changed = false;
        let mut select_visible = false;
        ui.horizontal_wrapped(|ui| {
            filter_changed = ui
                .add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text("Filter by source, filename or path")
                        .desired_width(260.0),
                )
                .changed();
            select_visible = ui.button("Select visible").clicked();
            if ui.button("Clear selection").clicked() {
                self.selected.clear();
            }
        });
        if filter_changed {
            self.visible = matching_entries(
                preview,
                &self.filter,
                self.active_group.and_then(|index| self.groups.get(index)),
            );
        }
        if select_visible {
            self.selected.extend(self.visible.iter().copied());
        }
        let visible = &self.visible;
        ui.add_space(6.0);
        egui::Frame::new()
            .fill(PANEL)
            .corner_radius(8)
            .inner_margin(8)
            .show(ui, |ui| {
                let height = (visible.len() as f32 * (48.0 + ui.spacing().item_spacing.y))
                    .clamp(48.0, 330.0);
                egui::ScrollArea::vertical()
                    .id_salt("cleanup_candidates")
                    .min_scrolled_height(height)
                    .max_height(height)
                    .auto_shrink([false, true])
                    .show_rows(ui, 48.0, visible.len(), |ui, rows| {
                        for row in rows {
                            let index = visible[row];
                            let entry = &preview.entries[index];
                            let age_days =
                                entry.modified.elapsed().unwrap_or_default().as_secs() / 86_400;
                            let mut selected = self.selected.contains(&index);
                            ui.horizontal(|ui| {
                                ui.set_min_height(48.0);
                                let checkbox = ui.checkbox(&mut selected, "");
                                #[cfg(test)]
                                ui.ctx().data_mut(|data| {
                                    data.insert_temp(
                                        egui::Id::new(("cleaner_entry", index)),
                                        checkbox.rect,
                                    )
                                });
                                checkbox.widget_info(|| {
                                    egui::WidgetInfo::selected(
                                        egui::WidgetType::Checkbox,
                                        ui.is_enabled(),
                                        selected,
                                        format!("Select {}", entry.path.display()),
                                    )
                                });
                                ui.vertical(|ui| {
                                    ui.set_width((ui.available_width() - 115.0).max(100.0));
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
                                if selected {
                                    self.selected.insert(index);
                                } else {
                                    self.selected.remove(&index);
                                }
                                ui.vertical(|ui| {
                                    ui.label(RichText::new(format_bytes(entry.bytes)).color(MUTED));
                                    ui.label(
                                        RichText::new(format!("{age_days} days old"))
                                            .small()
                                            .color(MUTED),
                                    );
                                });
                            });
                        }
                    });
                if visible.is_empty() {
                    ui.label(RichText::new("No files match this filter.").color(MUTED));
                }
            });
        ui.add_space(8.0);
        let selected_bytes = self
            .selected
            .iter()
            .filter_map(|index| preview.entries.get(*index))
            .fold(0_u64, |total, entry| total.saturating_add(entry.bytes));
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!(
                    "{} selected · {}",
                    self.selected.len(),
                    format_bytes(selected_bytes)
                ))
                .strong(),
            );
            let button = egui::Button::new(RichText::new("Review deletion…").color(AMBER))
                .min_size(Vec2::new(160.0, 38.0));
            if ui.add_enabled(!self.selected.is_empty(), button).clicked() {
                self.confirmation = true;
            }
        });
    }

    fn confirm(&mut self, ctx: &egui::Context) {
        let Some(preview) = &self.preview else {
            self.confirmation = false;
            return;
        };
        let selected: Vec<_> = preview
            .entries
            .iter()
            .enumerate()
            .filter(|(index, _)| self.selected.contains(index))
            .map(|(_, entry)| entry)
            .collect();
        let total = selected
            .iter()
            .fold(0_u64, |total, entry| total.saturating_add(entry.bytes));
        let mut delete = false;
        let mut cancel = false;
        let response = egui::Modal::new(egui::Id::new("confirm_cleanup")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 64.0).clamp(280.0, 580.0));
            ui.label(RichText::new("Permanently delete selected files?").size(23.0).strong());
            ui.label(RichText::new(format!("{} files · {} of logical file data", selected.len(), format_bytes(total))).color(AMBER));
            ui.label("These files will be removed directly. They will bypass the Recycle Bin and Trash. The cleaner rechecks each file and skips files that changed or became unsafe.");
            let kinds: Vec<_> = KINDS.into_iter().filter(|kind| *kind != TargetKind::Temporary && selected.iter().any(|entry| entry.kind == *kind)).collect();
            if !kinds.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("Close the affected applications before deleting their caches.").color(AMBER));
                egui::ScrollArea::vertical().id_salt("cleanup_effects").max_height(90.0).show(ui, |ui| {
                    for kind in kinds { ui.label(RichText::new(kind_help(kind)).small().color(MUTED)); }
                });
            }
            ui.add_space(8.0);
            egui::ScrollArea::vertical().id_salt("cleanup_confirmation_files").max_height((ctx.content_rect().height() * 0.22).clamp(80.0, 190.0)).show_rows(ui, 22.0, selected.len(), |ui, rows| {
                for row in rows {
                    let entry = selected[row];
                    ui.add(egui::Label::new(RichText::new(entry.path.to_string_lossy()).small()).truncate()).on_hover_text(entry.path.to_string_lossy());
                }
            });
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                cancel = ui.button("Keep files").clicked();
                delete = ui.add_enabled(!selected.is_empty(), egui::Button::new(RichText::new(format!("Delete {} files permanently", selected.len())).color(Color32::from_rgb(45, 28, 9)).strong()).fill(AMBER)).clicked();
            });
        });
        if cancel || response.should_close() {
            self.confirmation = false;
        }
        if delete {
            self.confirmation = false;
            self.start_clean(ctx);
        }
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
            let result = cleaner::preview(&targets, &flag);
            let groups = preview_groups(&targets, &result);
            let _ = sender.send(JobResult::Preview(result, groups));
            ctx.request_repaint();
        });
        self.invalidate_preview();
        self.report = None;
        self.error = None;
        self.filter.clear();
        self.job = Some(Job {
            receiver,
            cancelled,
            deleting: false,
        });
    }

    fn start_clean(&mut self, ctx: &egui::Context) {
        let Some(preview) = &self.preview else {
            return;
        };
        let selected: Vec<_> = preview
            .entries
            .iter()
            .enumerate()
            .filter(|(index, _)| self.selected.contains(index))
            .map(|(_, entry)| entry.clone())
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
                    self.chosen_targets = targets
                        .iter()
                        .enumerate()
                        .filter(|(_, target)| target.default_selected)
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
            Ok(JobResult::Preview(preview, groups)) => {
                self.visible = (0..preview.entries.len()).collect();
                self.preview = Some(preview);
                self.groups = groups;
                self.active_group = None;
                self.sources_open = false;
                self.job = None;
            }
            Ok(JobResult::Clean(report)) => {
                self.report = Some(report);
                self.invalidate_preview();
                self.job = None;
            }
            Err(TryRecvError::Disconnected) => {
                self.error = Some(
                    "The cleanup worker stopped unexpectedly. Preview again before continuing."
                        .into(),
                );
                self.preview = None;
                self.selected.clear();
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

fn preview_groups(targets: &[CleanupTarget], preview: &CleanupPreview) -> Vec<PreviewGroup> {
    let mut groups: Vec<_> = targets
        .iter()
        .map(|target| {
            let mut group = PreviewGroup {
                name: target.name.clone(),
                path: target.path.clone(),
                kind: target.kind,
                entries: Vec::new(),
                bytes: 0,
                age_days: None,
                partial: preview.incomplete_targets.contains(&target.path),
            };
            for (index, entry) in preview.entries.iter().enumerate() {
                if entry.kind != target.kind
                    || entry.target_name != target.name
                    || !entry.path.starts_with(&target.path)
                {
                    continue;
                }
                group.entries.push(index);
                group.bytes = group.bytes.saturating_add(entry.bytes);
                let age = entry.modified.elapsed().unwrap_or_default().as_secs() / 86_400;
                group.age_days = Some(group.age_days.map_or((age, age), |(youngest, oldest)| {
                    (youngest.min(age), oldest.max(age))
                }));
            }
            group
        })
        .collect();
    groups.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.path.cmp(&right.path))
    });
    groups
}

fn matching_entries(
    preview: &CleanupPreview,
    filter: &str,
    group: Option<&PreviewGroup>,
) -> Vec<usize> {
    let filter = filter.to_lowercase();
    preview
        .entries
        .iter()
        .enumerate()
        .filter(|(index, entry)| {
            group.is_none_or(|group| group.entries.binary_search(index).is_ok())
                && (filter.is_empty()
                    || entry
                        .path
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&filter)
                    || entry.target_name.to_lowercase().contains(&filter))
        })
        .map(|(index, _)| index)
        .collect()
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
    use std::path::PathBuf;
    use std::time::SystemTime;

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
            let groups = preview_groups(&targets, &preview);
            CleanerUi {
                targets: Some(targets),
                chosen_targets: HashSet::from([0]),
                preview: Some(preview),
                visible: vec![0, 1],
                groups,
                sources_open: false,
                ..Default::default()
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir(&self.0).unwrap();
        }
    }

    fn draw(
        ctx: &egui::Context,
        cleaner: &mut CleanerUi,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(1000.0, 900.0),
                )),
                events,
                ..Default::default()
            },
            |ui| cleaner.show(ui),
        )
    }

    fn click(
        ctx: &egui::Context,
        cleaner: &mut CleanerUi,
        position: egui::Pos2,
    ) -> egui::FullOutput {
        let mut output = None;
        for pressed in [true, false] {
            output = Some(draw(
                ctx,
                cleaner,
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

    #[test]
    fn checkbox_updates_total_immediately_and_modal_cancel_allows_reselection() {
        let fixture = Fixture::new();
        let mut cleaner = fixture.state();
        let ctx = egui::Context::default();
        draw(&ctx, &mut cleaner, Vec::new());
        assert!(cleaner.selected.is_empty());
        let first = recorded_checkbox(&ctx, "cleaner_entry", 0);
        let output = click(&ctx, &mut cleaner, first);
        assert_eq!(cleaner.selected, HashSet::from([0]));
        assert!(has_text(
            &output,
            &format!("1 selected · {}", format_bytes(1024))
        ));

        let review = text_position(&output, "Review deletion…");
        click(&ctx, &mut cleaner, review);
        assert!(cleaner.confirmation);
        let output = draw(&ctx, &mut cleaner, Vec::new());
        assert!(has_text(&output, "Permanently delete selected files?"));
        let keep = text_position(&output, "Keep files");
        click(&ctx, &mut cleaner, keep);
        assert!(!cleaner.confirmation);
        assert!(cleaner.job.is_none());
        draw(&ctx, &mut cleaner, Vec::new());
        click(&ctx, &mut cleaner, first);
        assert!(cleaner.selected.is_empty());
        let second = recorded_checkbox(&ctx, "cleaner_entry", 1);
        let output = click(&ctx, &mut cleaner, second);
        assert_eq!(cleaner.selected, HashSet::from([1]));
        assert!(has_text(
            &output,
            &format!("1 selected · {}", format_bytes(2048))
        ));
        assert!(cleaner.job.is_none());
        assert!(std::fs::read_dir(&fixture.0).unwrap().next().is_none());
    }

    #[test]
    fn changing_locations_invalidates_preview_selection_and_confirmation() {
        let fixture = Fixture::new();
        let mut cleaner = fixture.state();
        cleaner.selected.insert(0);
        cleaner.sources_open = true;
        let ctx = egui::Context::default();
        draw(&ctx, &mut cleaner, Vec::new());
        let target = recorded_checkbox(&ctx, "cleaner_target", 0);
        click(&ctx, &mut cleaner, target);
        assert!(cleaner.chosen_targets.is_empty());
        assert!(cleaner.preview.is_none());
        assert!(cleaner.selected.is_empty());
        assert!(!cleaner.confirmation);
        assert!(cleaner.visible.is_empty());
        click(&ctx, &mut cleaner, target);
        assert_eq!(cleaner.chosen_targets, HashSet::from([0]));
        assert!(cleaner.preview.is_none());
        assert!(cleaner.job.is_none());
    }

    #[test]
    fn preserved_replacement_is_visible_with_its_recovery_path() {
        let fixture = Fixture::new();
        let path = fixture.0.join("preserved-change.tmp");
        let mut cleaner = fixture.state();
        cleaner.preview = None;
        cleaner.report = Some(CleanupReport {
            retained_files: vec![path.clone()],
            ..Default::default()
        });
        let ctx = egui::Context::default();
        let output = draw(&ctx, &mut cleaner, Vec::new());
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
        let temporary = cleaner::fixture_target(fixture.0.clone());
        let mut cache = temporary.clone();
        cache.name = "Chrome · Profile 1 · Code cache".into();
        cache.kind = TargetKind::BrowserCache;
        cache.recursive = true;
        cache.default_selected = false;
        let targets = vec![temporary, cache.clone()];
        let mut first = cleaner::fixture_entry(fixture.0.join("first.tmp"), 1024);
        first.target_name = targets[0].name.clone();
        let mut second = cleaner::fixture_entry(fixture.0.join("second.cache"), 2048);
        second.target_name = cache.name.clone();
        second.kind = TargetKind::BrowserCache;
        let preview = CleanupPreview {
            entries: vec![first, second],
            ..Default::default()
        };
        let groups = preview_groups(&targets, &preview);
        assert_eq!(groups[0].name, cache.name);
        assert_eq!(groups[0].bytes, 2048);
        assert_eq!(groups[0].entries, vec![1]);
        assert_eq!(matching_entries(&preview, "Profile 1", None), vec![1]);

        let ctx = egui::Context::default();
        ctx.global_style_mut(|style| style.animation_time = 0.0);
        let (sender, receiver) = mpsc::channel();
        let mut cleaner = CleanerUi {
            discovery: Some(receiver),
            ..Default::default()
        };
        sender.send(targets).unwrap();
        draw(&ctx, &mut cleaner, Vec::new());
        assert_eq!(cleaner.chosen_targets, HashSet::from([0]));
        assert!(cleaner.selected.is_empty());
        let cache_category = ctx
            .data(|data| {
                data.get_temp::<egui::Rect>(egui::Id::new(("cleaner_kind", "Browser caches")))
            })
            .unwrap()
            .center();
        click(&ctx, &mut cleaner, cache_category);
        assert_eq!(
            cleaner.chosen_targets,
            HashSet::from([0, 1]),
            "Cache category position {cache_category:?}"
        );
        assert!(cleaner.selected.is_empty());

        let (sender, receiver) = mpsc::channel();
        cleaner.job = Some(Job {
            receiver,
            cancelled: Arc::new(AtomicBool::new(false)),
            deleting: false,
        });
        sender
            .send(JobResult::Preview(preview, groups))
            .ok()
            .unwrap();
        draw(&ctx, &mut cleaner, Vec::new());
        assert!(!cleaner.sources_open);
        assert!(cleaner.selected.is_empty());
        let cache_files = recorded_checkbox(&ctx, "cleaner_group", 0);
        let output = click(&ctx, &mut cleaner, cache_files);
        assert_eq!(cleaner.selected, HashSet::from([1]));
        assert!(has_text(
            &output,
            &format!("1 selected · {}", format_bytes(2048))
        ));
        let cache_name = text_position(&output, &cache.name);
        click(&ctx, &mut cleaner, cache_name);
        assert_eq!(cleaner.visible, vec![1]);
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
    fn incomplete_empty_source_is_reported_as_partial() {
        let fixture = Fixture::new();
        let target = cleaner::fixture_target(fixture.0.clone());
        let preview = CleanupPreview {
            incomplete_targets: vec![target.path.clone()],
            ..Default::default()
        };
        let groups = preview_groups(&[target], &preview);
        assert!(groups[0].partial);
        assert!(groups[0].entries.is_empty());
        let mut cleaner = fixture.state();
        cleaner.sources_open = false;
        cleaner.preview = Some(preview);
        cleaner.groups = groups;
        let output = draw(&egui::Context::default(), &mut cleaner, Vec::new());
        assert!(has_text(&output, "0 listed files · 0 B · partial"));
    }
}
