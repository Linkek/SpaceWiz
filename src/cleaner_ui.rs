use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText, Vec2};

use crate::app::format_bytes;
use crate::cleaner::{self, CleanupPreview, CleanupReport, CleanupTarget};
use crate::icons::{self, Icon};

const PANEL: Color32 = Color32::from_rgb(23, 28, 37);
const SURFACE: Color32 = Color32::from_rgb(30, 36, 47);
const MUTED: Color32 = Color32::from_rgb(142, 154, 171);
const TEAL: Color32 = Color32::from_rgb(111, 226, 189);
const AMBER: Color32 = Color32::from_rgb(246, 180, 95);

enum JobResult {
    Preview(CleanupPreview),
    Clean(CleanupReport),
}

struct Job {
    receiver: Receiver<JobResult>,
    cancelled: Arc<AtomicBool>,
    deleting: bool,
}

#[derive(Default)]
pub struct CleanerUi {
    targets: Option<Vec<CleanupTarget>>,
    chosen_targets: HashSet<usize>,
    preview: Option<CleanupPreview>,
    selected: HashSet<usize>,
    job: Option<Job>,
    report: Option<CleanupReport>,
    error: Option<String>,
    filter: String,
    visible: Vec<usize>,
    confirmation: bool,
    reveal_job: Option<Receiver<Result<(), String>>>,
}

impl CleanerUi {
    pub fn show(&mut self, ui: &mut egui::Ui) {
        self.poll();
        if self.targets.is_none() {
            let targets = cleaner::discover_targets();
            self.chosen_targets = (0..targets.len()).collect();
            self.targets = Some(targets);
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
                    ui.label(RichText::new("Temporary files").size(28.0).strong());
                });
                ui.label(RichText::new("Preview .tmp, .temp and .dmp files modified over 7 days ago, directly inside the selected locations. Folders, links and hard-linked files are excluded.").color(MUTED));
                ui.add_space(22.0);

                ui.add_enabled_ui(!busy, |ui| self.target_picker(ui));
                if let Some(job) = &self.job {
                    ui.add_space(12.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spinner();
                        ui.label(if job.deleting { "Removing selected files…" } else { "Checking temporary files…" });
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
        let targets = self.targets.as_deref().unwrap_or_default();
        if targets.is_empty() {
            ui.label(
                RichText::new("No supported temporary-file locations were found for this account.")
                    .color(MUTED),
            );
            return;
        }
        let mut changed = false;
        let mut preview_clicked = false;
        egui::Frame::new()
            .fill(PANEL)
            .corner_radius(12)
            .inner_margin(18)
            .show(ui, |ui| {
                let wide = ui.available_width() >= 640.0;
                let source_width = if wide {
                    ui.available_width() - 176.0
                } else {
                    ui.available_width()
                };
                let layout = if wide {
                    egui::Layout::left_to_right(egui::Align::Center)
                } else {
                    egui::Layout::top_down(egui::Align::Min)
                };
                ui.with_layout(layout, |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(source_width);
                        for (index, target) in targets.iter().enumerate() {
                            ui.horizontal_top(|ui| {
                                icons::ui(ui, Icon::Folder, 24.0, AMBER);
                                ui.vertical(|ui| {
                                    let mut selected = self.chosen_targets.contains(&index);
                                    let friendly_name =
                                        if target.name == target.path.to_string_lossy() {
                                            "Temporary folder"
                                        } else {
                                            &target.name
                                        };
                                    let checkbox = ui.checkbox(
                                        &mut selected,
                                        RichText::new(friendly_name).strong(),
                                    );
                                    checkbox.widget_info(|| {
                                        egui::WidgetInfo::selected(
                                            egui::WidgetType::Checkbox,
                                            ui.is_enabled(),
                                            selected,
                                            format!("Include {}", target.path.display()),
                                        )
                                    });
                                    #[cfg(test)]
                                    ui.ctx().data_mut(|data| {
                                        data.insert_temp(
                                            egui::Id::new(("cleaner_target", index)),
                                            checkbox.rect,
                                        )
                                    });
                                    if checkbox.changed() {
                                        changed = true;
                                        if selected {
                                            self.chosen_targets.insert(index);
                                        } else {
                                            self.chosen_targets.remove(&index);
                                        }
                                    }
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(target.path.to_string_lossy())
                                                .small()
                                                .color(MUTED),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(target.path.to_string_lossy());
                                });
                            });
                        }
                    });
                    let button = egui::Button::new(
                        RichText::new("Preview files")
                            .color(Color32::from_rgb(17, 30, 27))
                            .strong(),
                    )
                    .fill(TEAL)
                    .min_size(Vec2::new(148.0, 40.0));
                    preview_clicked = ui
                        .add_enabled(!self.chosen_targets.is_empty(), button)
                        .clicked();
                });
            });
        if changed {
            self.preview = None;
            self.selected.clear();
            self.visible.clear();
            self.confirmation = false;
            self.filter.clear();
        }
        if preview_clicked {
            self.start_preview(ui.ctx());
        }
    }

    fn preview_panel(&mut self, ui: &mut egui::Ui) {
        let Some(preview) = &self.preview else {
            return;
        };
        ui.add_space(18.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Review files").size(20.0).strong());
            ui.label(RichText::new(format!("{} candidates", preview.entries.len())).color(MUTED));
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
            ui.label(RichText::new("No matching old temporary files found.").color(TEAL));
            return;
        }
        ui.add_space(8.0);
        let mut filter_changed = false;
        let mut select_visible = false;
        ui.horizontal_wrapped(|ui| {
            filter_changed = ui
                .add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text("Filter by filename or path")
                        .desired_width(260.0),
                )
                .changed();
            select_visible = ui.button("Select visible").clicked();
            if ui.button("Clear selection").clicked() {
                self.selected.clear();
            }
        });
        if filter_changed {
            let filter = self.filter.to_lowercase();
            self.visible = preview
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| {
                    filter.is_empty()
                        || entry
                            .path
                            .to_string_lossy()
                            .to_lowercase()
                            .contains(&filter)
                })
                .map(|(index, _)| index)
                .collect();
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
                egui::ScrollArea::vertical()
                    .id_salt("cleanup_candidates")
                    .max_height(330.0)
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
            ui.add_space(8.0);
            egui::ScrollArea::vertical().id_salt("cleanup_confirmation_files").max_height(190.0).show_rows(ui, 22.0, selected.len(), |ui, rows| {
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
            let _ = sender.send(JobResult::Preview(result));
            ctx.request_repaint();
        });
        self.preview = None;
        self.selected.clear();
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
            Ok(JobResult::Preview(preview)) => {
                self.visible = (0..preview.entries.len()).collect();
                self.preview = Some(preview);
                self.job = None;
            }
            Ok(JobResult::Clean(report)) => {
                self.report = Some(report);
                self.preview = None;
                self.selected.clear();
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

impl Drop for CleanerUi {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.cancelled.store(true, Ordering::Relaxed);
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
            CleanerUi {
                targets: Some(vec![cleaner::fixture_target(self.0.clone())]),
                chosen_targets: HashSet::from([0]),
                preview: Some(CleanupPreview {
                    entries: vec![
                        cleaner::fixture_entry(self.0.join("first.tmp"), 1024),
                        cleaner::fixture_entry(self.0.join("second.tmp"), 2048),
                    ],
                    ..Default::default()
                }),
                visible: vec![0, 1],
                selected: HashSet::new(),
                job: None,
                report: None,
                error: None,
                filter: String::new(),
                confirmation: false,
                reveal_job: None,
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
}
