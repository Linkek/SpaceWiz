use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText, Vec2};

use crate::app::format_bytes;
use crate::icons::{self, Icon};
use crate::installed::{self, ActionKind, InstalledApp, Inventory, Outcome};

const PANEL: Color32 = Color32::from_rgb(23, 28, 37);
const SURFACE: Color32 = Color32::from_rgb(30, 36, 47);
const MUTED: Color32 = Color32::from_rgb(142, 154, 171);
const ACCENT: Color32 = Color32::from_rgb(111, 226, 189);
const AMBER: Color32 = Color32::from_rgb(246, 180, 95);

trait Backend: Send + Sync {
    fn inventory(&self) -> Result<Inventory, String>;
    fn uninstall(&self, app: &InstalledApp) -> Result<Outcome, String>;
}

struct NativeBackend;

impl Backend for NativeBackend {
    fn inventory(&self) -> Result<Inventory, String> {
        installed::inventory()
    }
    fn uninstall(&self, app: &InstalledApp) -> Result<Outcome, String> {
        installed::uninstall(app)
    }
}

enum JobResult {
    Inventory(Result<Inventory, String>),
    Uninstall(Result<Outcome, String>),
}

struct Job {
    receiver: Receiver<JobResult>,
    uninstalling: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResultKind {
    Removed,
    Unconfirmed,
    Cancelled,
    Failed,
}

struct AppResult {
    app: InstalledApp,
    kind: ResultKind,
    message: String,
}

struct Guide {
    apps: Vec<InstalledApp>,
    next: usize,
    results: Vec<AppResult>,
    external_pending: bool,
    external_finished: bool,
    stop_after_current: bool,
    ended: bool,
}

impl Guide {
    fn can_start(&self) -> bool {
        !self.ended
            && self.next < self.apps.len()
            && (!self.external_pending || self.external_finished)
    }

    fn record(&mut self, outcome: Result<Outcome, String>) {
        let Some(app) = self.apps.get(self.next).cloned() else {
            return;
        };
        let (kind, message) = match outcome {
            Ok(Outcome::Removed(message)) => (ResultKind::Removed, message),
            Ok(Outcome::Launched(message)) => (ResultKind::Unconfirmed, message),
            Ok(Outcome::Cancelled(message)) => (ResultKind::Cancelled, message),
            Err(message) => (ResultKind::Failed, message),
        };
        self.external_pending = kind == ResultKind::Unconfirmed;
        self.external_finished = false;
        self.results.push(AppResult { app, kind, message });
        self.next += 1;
        self.ended = self.stop_after_current;
    }
}

pub struct InstalledAppsUi {
    backend: Arc<dyn Backend>,
    inventory: Option<Inventory>,
    loaded: bool,
    job: Option<Job>,
    error: Option<String>,
    query: String,
    source: Option<String>,
    scope: Option<String>,
    largest_first: bool,
    visible: Vec<usize>,
    selected: HashSet<String>,
    review: Option<Vec<InstalledApp>>,
    guide: Option<Guide>,
}

impl Default for InstalledAppsUi {
    fn default() -> Self {
        Self {
            backend: Arc::new(NativeBackend),
            inventory: None,
            loaded: false,
            job: None,
            error: None,
            query: String::new(),
            source: None,
            scope: None,
            largest_first: false,
            visible: Vec::new(),
            selected: HashSet::new(),
            review: None,
            guide: None,
        }
    }
}

impl InstalledAppsUi {
    pub fn show(&mut self, ui: &mut egui::Ui) {
        self.poll();
        if !self.loaded {
            self.refresh(ui.ctx());
        }
        let busy = self.job.is_some();
        let session_active = self.guide.as_ref().is_some_and(|guide| !guide.ended);
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            icons::ui(ui, Icon::Application, 28.0, ACCENT);
            ui.label(RichText::new("Installed apps").size(28.0).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(!busy && !session_active, egui::Button::new("Refresh"))
                    .clicked()
                {
                    self.refresh(ui.ctx());
                }
            });
        });
        ui.label(RichText::new("Select apps, review their uninstall actions, then work through them one at a time.").color(MUTED));
        ui.add_space(14.0);

        if let Some(error) = &self.error {
            ui.colored_label(AMBER, error);
        }
        if self.job.as_ref().is_some_and(|job| !job.uninstalling) {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading installed apps…");
            });
        }
        self.guide_panel(ui);

        if let Some(inventory) = &self.inventory
            && !inventory.warnings.is_empty()
        {
            egui::CollapsingHeader::new(format!("{} inventory notes", inventory.warnings.len()))
                .show(ui, |ui| {
                    for warning in &inventory.warnings {
                        ui.label(RichText::new(warning).small().color(AMBER));
                    }
                });
            ui.add_space(6.0);
        }
        ui.add_enabled_ui(!busy && !session_active && self.review.is_none(), |ui| {
            self.filters(ui);
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                let total = self
                    .inventory
                    .as_ref()
                    .map_or(0, |inventory| inventory.apps.len());
                ui.label(
                    RichText::new(format!("{} of {} apps", self.visible.len(), total))
                        .size(12.0)
                        .color(MUTED),
                );
                if !self.selected.is_empty() {
                    ui.label(RichText::new(format!("{} selected", self.selected.len())).strong());
                    if ui.small_button("Clear selection").clicked() {
                        self.selected.clear();
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Review selected…")
                                    .color(Color32::from_rgb(17, 21, 28))
                                    .strong(),
                            )
                            .fill(ACCENT),
                        )
                        .clicked()
                    {
                        self.prepare_review();
                    }
                }
            });
            ui.add_space(8.0);
            self.app_list(ui);
        });
        if busy {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        self.review_dialog(ui.ctx());
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        if self.job.is_some() || self.guide.as_ref().is_some_and(|guide| !guide.ended) {
            return;
        }
        self.loaded = true;
        self.error = None;
        self.review = None;
        let (sender, receiver) = mpsc::channel();
        self.job = Some(Job {
            receiver,
            uninstalling: false,
        });
        let backend = self.backend.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(JobResult::Inventory(backend.inventory()));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) {
        let Some(job) = &self.job else {
            return;
        };
        let result = match job.receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                let uninstalling = job.uninstalling;
                self.job = None;
                let message =
                    "The background operation ended before reporting its result.".to_owned();
                if uninstalling {
                    if let Some(guide) = &mut self.guide {
                        guide.record(Ok(Outcome::Launched(format!("{message} Check any opened system dialog before continuing. Removal is unconfirmed."))));
                    }
                } else {
                    self.error = Some(message);
                }
                return;
            }
        };
        self.job = None;
        match result {
            JobResult::Inventory(Ok(inventory)) => {
                self.selected.retain(|id| {
                    inventory
                        .apps
                        .iter()
                        .any(|app| &app.id == id && app.action != ActionKind::Unavailable)
                });
                self.inventory = Some(inventory);
                self.filter_apps();
            }
            JobResult::Inventory(Err(message)) => self.error = Some(message),
            JobResult::Uninstall(result) => {
                if let Some(guide) = &mut self.guide {
                    guide.record(result);
                }
            }
        }
    }

    fn filter_apps(&mut self) {
        self.visible.clear();
        let Some(inventory) = &self.inventory else {
            return;
        };
        let query = self.query.to_lowercase();
        self.visible = inventory
            .apps
            .iter()
            .enumerate()
            .filter(|(_, app)| {
                self.source
                    .as_ref()
                    .is_none_or(|source| source == &app.source)
                    && self.scope.as_ref().is_none_or(|scope| scope == &app.scope)
                    && (query.is_empty()
                        || format!("{} {} {}", app.name, app.publisher, app.version)
                            .to_lowercase()
                            .contains(&query))
            })
            .map(|(index, _)| index)
            .collect();
        self.visible.sort_unstable_by(|&a, &b| {
            let a = &inventory.apps[a];
            let b = &inventory.apps[b];
            if self.largest_first {
                b.size_bytes
                    .cmp(&a.size_bytes)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            } else {
                a.name
                    .to_lowercase()
                    .cmp(&b.name.to_lowercase())
                    .then_with(|| a.id.cmp(&b.id))
            }
        });
    }

    fn prepare_review(&mut self) {
        let apps: Vec<_> = self
            .inventory
            .as_ref()
            .into_iter()
            .flat_map(|inventory| &inventory.apps)
            .filter(|app| self.selected.contains(&app.id) && app.action != ActionKind::Unavailable)
            .cloned()
            .collect();
        if !apps.is_empty() {
            self.review = Some(apps);
        }
    }

    fn start_reviewed(&mut self, ctx: &egui::Context) {
        let Some(apps) = self.review.take() else {
            return;
        };
        if apps.is_empty() || self.job.is_some() {
            return;
        }
        self.guide = Some(Guide {
            apps,
            next: 0,
            results: Vec::new(),
            external_pending: false,
            external_finished: false,
            stop_after_current: false,
            ended: false,
        });
        self.start_next(ctx);
    }

    fn start_next(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            return;
        }
        let Some(guide) = &mut self.guide else {
            return;
        };
        if !guide.can_start() {
            return;
        }
        let app = guide.apps[guide.next].clone();
        guide.external_pending = false;
        guide.external_finished = false;
        let (sender, receiver) = mpsc::channel();
        self.job = Some(Job {
            receiver,
            uninstalling: true,
        });
        let backend = self.backend.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(JobResult::Uninstall(backend.uninstall(&app)));
            ctx.request_repaint();
        });
    }

    fn filters(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width();
        let wide = width >= 820.0;
        let search_width = if wide {
            (width - 506.0).clamp(220.0, 420.0)
        } else {
            width
        };
        let (search_row, _) = ui.allocate_exact_size(Vec2::new(width, 34.0), egui::Sense::hover());
        let search_rect = egui::Rect::from_min_size(search_row.min, Vec2::new(search_width, 34.0));
        let mut changed = false;
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(search_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.spacing_mut().interact_size.y = 32.0;
                icons::ui(ui, Icon::Search, 18.0, MUTED);
                let clear_width = if self.query.is_empty() { 0.0 } else { 41.0 };
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.query)
                        .hint_text("Search apps or publishers")
                        .desired_width((search_width - 30.0 - clear_width).max(70.0)),
                );
                changed |= response.changed();
                #[cfg(test)]
                ui.ctx().data_mut(|data| {
                    data.insert_temp(egui::Id::new("installed_search_control"), response.rect)
                });
                if !self.query.is_empty()
                    && icons::button(ui, Icon::Close, "Clear search").clicked()
                {
                    self.query.clear();
                    changed = true;
                }
            },
        );
        let controls = if wide {
            egui::Rect::from_min_max(
                search_row.min + Vec2::new(search_width + 16.0, 0.0),
                search_row.max,
            )
        } else {
            ui.allocate_exact_size(Vec2::new(width, 34.0), egui::Sense::hover())
                .0
        };
        let column_width = ((controls.width() - 20.0) / 3.0).min(160.0);
        for column in 0..3 {
            let rect = egui::Rect::from_min_size(
                controls.min + Vec2::new(column as f32 * (column_width + 10.0), 0.0),
                Vec2::new(column_width, 34.0),
            );
            let _response = ui
                .scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    |ui| {
                        ui.spacing_mut().interact_size.y = 32.0;
                        match column {
                            0 => {
                                let sources: BTreeSet<_> = self
                                    .inventory
                                    .as_ref()
                                    .into_iter()
                                    .flat_map(|inventory| &inventory.apps)
                                    .map(|app| app.source.clone())
                                    .filter(|source| !source.is_empty())
                                    .collect();
                                egui::ComboBox::from_id_salt("apps_source")
                                    .width(column_width)
                                    .truncate()
                                    .selected_text(self.source.as_deref().unwrap_or("All types"))
                                    .show_ui(ui, |ui| {
                                        changed |= ui
                                            .selectable_value(&mut self.source, None, "All types")
                                            .changed();
                                        for source in sources {
                                            changed |= ui
                                                .selectable_value(
                                                    &mut self.source,
                                                    Some(source.clone()),
                                                    source,
                                                )
                                                .changed();
                                        }
                                    })
                                    .response
                            }
                            1 => {
                                let scopes: BTreeSet<_> = self
                                    .inventory
                                    .as_ref()
                                    .into_iter()
                                    .flat_map(|inventory| &inventory.apps)
                                    .map(|app| app.scope.clone())
                                    .filter(|scope| !scope.is_empty())
                                    .collect();
                                egui::ComboBox::from_id_salt("apps_scope")
                                    .width(column_width)
                                    .truncate()
                                    .selected_text(self.scope.as_deref().unwrap_or("All scopes"))
                                    .show_ui(ui, |ui| {
                                        changed |= ui
                                            .selectable_value(&mut self.scope, None, "All scopes")
                                            .changed();
                                        for scope in scopes {
                                            changed |= ui
                                                .selectable_value(
                                                    &mut self.scope,
                                                    Some(scope.clone()),
                                                    scope,
                                                )
                                                .changed();
                                        }
                                    })
                                    .response
                            }
                            _ => {
                                egui::ComboBox::from_id_salt("apps_sort")
                                    .width(column_width)
                                    .truncate()
                                    .selected_text(if self.largest_first {
                                        "Largest first"
                                    } else {
                                        "Name A–Z"
                                    })
                                    .show_ui(ui, |ui| {
                                        changed |= ui
                                            .selectable_value(
                                                &mut self.largest_first,
                                                false,
                                                "Name A–Z",
                                            )
                                            .changed();
                                        changed |= ui
                                            .selectable_value(
                                                &mut self.largest_first,
                                                true,
                                                "Largest first",
                                            )
                                            .changed();
                                    })
                                    .response
                            }
                        }
                    },
                )
                .inner;
            #[cfg(test)]
            ui.ctx().data_mut(|data| {
                data.insert_temp(
                    egui::Id::new(("installed_filter_slot", column)),
                    _response.rect,
                )
            });
        }
        if changed {
            self.filter_apps();
        }
    }

    fn app_list(&mut self, ui: &mut egui::Ui) {
        let Some(inventory) = &self.inventory else {
            return;
        };
        if self.visible.is_empty() {
            ui.add_space(24.0);
            ui.label(
                RichText::new(if inventory.apps.is_empty() {
                    "No installed apps were reported by this system."
                } else {
                    "No apps match these filters."
                })
                .color(MUTED),
            );
            return;
        }
        let table_width = (ui.available_width() - ui.spacing().scroll.allocated_width()).max(0.0);
        let (header, _) =
            ui.allocate_exact_size(Vec2::new(table_width, 24.0), egui::Sense::hover());
        let columns = AppColumns::new(header);
        fixed_label(ui, columns.name, "Application", 11.0, MUTED, false);
        if let Some(source) = columns.source {
            fixed_label(ui, source, "Type / scope", 11.0, MUTED, false);
        }
        fixed_label(
            ui,
            columns.size,
            "Reported size / action",
            11.0,
            MUTED,
            true,
        );
        ui.separator();
        egui::ScrollArea::vertical().id_salt("installed_apps_list").scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible).auto_shrink([false, false]).show_rows(ui, 62.0, self.visible.len(), |ui, range| {
            for row in range {
                let app = &inventory.apps[self.visible[row]];
                let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 62.0), egui::Sense::hover());
                let columns = AppColumns::new(rect);
                let mut selected = self.selected.contains(&app.id);
                ui.painter().rect_filled(rect, 7.0, if selected { ACCENT.gamma_multiply(0.10) } else if row.is_multiple_of(2) { PANEL } else { Color32::TRANSPARENT });
                let checkbox = ui.add_enabled_ui(app.action != ActionKind::Unavailable, |ui| ui.put(columns.checkbox, egui::Checkbox::without_text(&mut selected))).inner;
                checkbox.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled() && app.action != ActionKind::Unavailable, selected, format!("Select {} for review, {}, {}, {}", app.name, app.source, app.scope, app.size_bytes.map(format_bytes).unwrap_or_else(|| "size unknown".to_owned()))));
                #[cfg(test)]
                ui.ctx().data_mut(|data| data.insert_temp(egui::Id::new(("installed_app_checkbox", app.id.clone())), checkbox.rect));
                if checkbox.changed() { if selected { self.selected.insert(app.id.clone()); } else { self.selected.remove(&app.id); } }
                if app.action == ActionKind::Unavailable { checkbox.on_hover_text(&app.review); }
                icons::draw(ui.painter(), columns.icon, Icon::Application, if selected { ACCENT } else { MUTED });
                let name = line_rect(columns.name, 9.0, 21.0);
                fixed_label(ui, name, &app.name, 14.0, ui.visuals().text_color(), false);
                let detail = [&app.publisher, &app.version].into_iter().filter(|part| !part.is_empty()).cloned().collect::<Vec<_>>().join(" · ");
                fixed_label(ui, line_rect(columns.name, 33.0, 18.0), &detail, 11.0, MUTED, false);
                if let Some(source) = columns.source {
                    let _label = fixed_label(ui, line_rect(source, 10.0, 20.0), &app.source, 12.0, ui.visuals().text_color(), false);
                    #[cfg(test)]
                    ui.ctx().data_mut(|data| data.insert_temp(egui::Id::new(("installed_app_source", app.id.clone())), _label.rect));
                    fixed_label(ui, line_rect(source, 34.0, 18.0), &app.scope, 11.0, MUTED, false);
                }
                let size_text = app.size_bytes.map(format_bytes).unwrap_or_else(|| "Size unknown".to_owned());
                let label = fixed_label(ui, line_rect(columns.size, 10.0, 20.0), &size_text, 12.0, ui.visuals().text_color(), true);
                #[cfg(test)]
                ui.ctx().data_mut(|data| data.insert_temp(egui::Id::new(("installed_app_size", app.id.clone())), label.rect));
                label.on_hover_text("Size reported by the native app inventory. Uninstalling may reclaim a different amount.");
                fixed_label(ui, line_rect(columns.size, 34.0, 18.0), if columns.source.is_some() { action_label(app.action) } else { &app.source }, 10.0, MUTED, true).on_hover_text(format!("{} · {}\n{}", app.source, app.scope, app.review));
            }
        });
    }

    fn review_dialog(&mut self, ctx: &egui::Context) {
        let Some(apps) = &self.review else {
            return;
        };
        let mut open = true;
        let mut start = false;
        let mut cancel = false;
        egui::Window::new("Review uninstall actions").open(&mut open).collapsible(false).resizable(true).default_width(620.0).show(ctx, |ui| {
            ui.label(RichText::new(format!("{} selected {}", apps.len(), if apps.len() == 1 { "app" } else { "apps" })).size(21.0).strong());
            let known_size = apps.iter().filter_map(|app| app.size_bytes).fold(0_u64, u64::saturating_add);
            let unknown = apps.iter().filter(|app| app.size_bytes.is_none()).count();
            ui.label(RichText::new(format!("{} reported size · {} with size unknown", format_bytes(known_size), unknown)).size(12.0).color(MUTED));
            ui.add_space(10.0);
            ui.label("Read each action below before continuing. An Uninstall button can remove that app immediately. Some apps open an uninstaller or a system dialog. You choose when to start each next action.");
            ui.add_space(10.0);
            egui::ScrollArea::vertical().id_salt("apps_uninstall_review").max_height(280.0).show(ui, |ui| {
                for app in apps {
                    egui::Frame::new().fill(PANEL).corner_radius(7).inner_margin(12).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(&app.name).strong());
                        ui.label(RichText::new(format!("{} · {} · {}", app.source, app.scope, action_label(app.action))).size(11.0).color(MUTED));
                        ui.label(&app.review);
                    });
                    ui.add_space(6.0);
                }
            });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let label = apps.first().map(action_button_label).unwrap_or_default();
                if ui.button(RichText::new(label).strong()).clicked() { start = true; }
                if ui.button("Back to selection").clicked() { cancel = true; }
            });
        });
        if !open || cancel {
            self.review = None;
        } else if start {
            self.start_reviewed(ctx);
        }
    }

    fn guide_panel(&mut self, ui: &mut egui::Ui) {
        let Some(guide) = &mut self.guide else {
            return;
        };
        let busy = self.job.as_ref().is_some_and(|job| job.uninstalling);
        let mut next = false;
        let mut finish = false;
        let mut refresh = false;
        egui::Frame::new().fill(SURFACE).corner_radius(10).inner_margin(16).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(if guide.ended { "Uninstall session results" } else { "Guided uninstall" }).size(20.0).strong());
            let removed = guide.results.iter().filter(|result| result.kind == ResultKind::Removed).count();
            ui.label(RichText::new(format!("{} of {} actions reviewed · {} removals confirmed", guide.results.len(), guide.apps.len(), removed)).size(12.0).color(MUTED));
            if !guide.results.is_empty() {
                egui::ScrollArea::vertical().id_salt("app_results").max_height(180.0).show(ui, |ui| {
                    for result in &guide.results {
                        ui.add_space(8.0);
                        ui.horizontal_wrapped(|ui| { ui.strong(&result.app.name); ui.colored_label(if result.kind == ResultKind::Removed { ACCENT } else { AMBER }, result_label(result.kind)); });
                        ui.label(RichText::new(&result.message).size(12.0).color(MUTED));
                    }
                });
            }
            if busy {
                ui.add_space(10.0);
                ui.horizontal(|ui| { ui.spinner(); ui.label(format!("Uninstall action · {}", guide.apps[guide.next].name)); });
                ui.label(RichText::new("Follow any system or uninstaller prompts. This app waits for the current action to report a result.").size(12.0).color(MUTED));
                if !guide.stop_after_current && ui.button("Stop after this app").clicked() { guide.stop_after_current = true; }
                if guide.stop_after_current { ui.label(RichText::new("The session will stop when this action returns.").color(AMBER)); }
            } else if !guide.ended {
                if guide.external_pending {
                    ui.add_space(12.0);
                    ui.label(RichText::new("Removal remains unconfirmed. Finish or close the opened system dialog before continuing.").color(AMBER));
                    ui.checkbox(&mut guide.external_finished, "I have finished or closed the system dialog for this app");
                }
                if let Some(app) = guide.apps.get(guide.next) {
                    ui.add_space(12.0);
                    ui.label(RichText::new(format!("Next · {}", app.name)).strong());
                    ui.label(RichText::new(&app.review).size(12.0).color(MUTED));
                    ui.horizontal(|ui| {
                        let label = action_button_label(app);
                        if ui.add_enabled(guide.can_start(), egui::Button::new(label)).clicked() { next = true; }
                        if ui.button("End session").clicked() { finish = true; }
                    });
                } else {
                    ui.add_space(12.0);
                    if ui.add_enabled(!guide.external_pending || guide.external_finished, egui::Button::new("Finish review")).clicked() { finish = true; }
                    if guide.external_pending && !guide.external_finished && ui.button("End session").clicked() { finish = true; }
                }
            } else {
                ui.add_space(10.0);
                if ui.button("Refresh installed apps").clicked() { refresh = true; }
            }
        });
        ui.add_space(14.0);
        if finish {
            guide.ended = true;
            self.selected.clear();
        }
        if next {
            self.start_next(ui.ctx());
        }
        if refresh {
            self.refresh(ui.ctx());
        }
    }
}

struct AppColumns {
    checkbox: egui::Rect,
    icon: egui::Rect,
    name: egui::Rect,
    source: Option<egui::Rect>,
    size: egui::Rect,
}

impl AppColumns {
    fn new(row: egui::Rect) -> Self {
        let wide = row.width() >= 660.0;
        let right = row.right() - 14.0;
        let size_left = right - if wide { 160.0 } else { 110.0 };
        let source_left = size_left - 196.0;
        let name_right = if wide {
            source_left - 24.0
        } else {
            size_left - 16.0
        };
        Self {
            checkbox: egui::Rect::from_center_size(
                egui::pos2(row.left() + 20.0, row.center().y),
                Vec2::splat(22.0),
            ),
            icon: egui::Rect::from_center_size(
                egui::pos2(row.left() + 50.0, row.center().y),
                Vec2::splat(25.0),
            ),
            name: egui::Rect::from_min_max(
                egui::pos2(row.left() + 77.0, row.top()),
                egui::pos2(name_right, row.bottom()),
            ),
            source: wide.then(|| {
                egui::Rect::from_min_max(
                    egui::pos2(source_left, row.top()),
                    egui::pos2(size_left - 24.0, row.bottom()),
                )
            }),
            size: egui::Rect::from_min_max(
                egui::pos2(size_left, row.top()),
                egui::pos2(right, row.bottom()),
            ),
        }
    }
}

fn line_rect(column: egui::Rect, offset: f32, height: f32) -> egui::Rect {
    egui::Rect::from_min_size(
        column.min + Vec2::new(0.0, offset),
        Vec2::new(column.width(), height),
    )
}

fn fixed_label(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    text: &str,
    size: f32,
    color: Color32,
    right_align: bool,
) -> egui::Response {
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(if right_align {
                egui::Align::Max
            } else {
                egui::Align::Min
            })),
        |ui| {
            ui.add(egui::Label::new(RichText::new(text).size(size).color(color)).truncate())
                .on_hover_text(text)
        },
    )
    .inner
}

fn action_label(action: ActionKind) -> &'static str {
    match action {
        ActionKind::Uninstall => "Uninstall",
        ActionKind::Manage => "System app manager",
        ActionKind::Unavailable => "Manual removal",
    }
}

fn result_label(kind: ResultKind) -> &'static str {
    match kind {
        ResultKind::Removed => "Removal confirmed",
        ResultKind::Unconfirmed => "Removal unconfirmed",
        ResultKind::Cancelled => "Cancelled",
        ResultKind::Failed => "Action failed",
    }
}

fn action_button_label(app: &InstalledApp) -> String {
    match app.action {
        ActionKind::Uninstall => format!("Uninstall {}", app.name),
        ActionKind::Manage => format!("Open system manager for {}", app.name),
        ActionKind::Unavailable => "Removal unavailable".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Instant;

    struct FakeBackend {
        apps: Vec<InstalledApp>,
        calls: Mutex<Vec<String>>,
        outcomes: Mutex<VecDeque<Result<Outcome, String>>>,
    }

    impl Backend for FakeBackend {
        fn inventory(&self) -> Result<Inventory, String> {
            Ok(Inventory {
                apps: self.apps.clone(),
                warnings: Vec::new(),
            })
        }

        fn uninstall(&self, app: &InstalledApp) -> Result<Outcome, String> {
            self.calls.lock().unwrap().push(app.id.clone());
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("No fake outcome configured".to_owned()))
        }
    }

    fn app(id: &str, action: ActionKind) -> InstalledApp {
        InstalledApp {
            id: id.to_owned(),
            name: format!("App {id}"),
            version: "1.0".to_owned(),
            publisher: "Example publisher".to_owned(),
            source: "Native package".to_owned(),
            scope: "Current user".to_owned(),
            size_bytes: Some(4096),
            action,
            review: format!("Open the interactive action for App {id}."),
        }
    }

    fn fixture(
        outcomes: Vec<Result<Outcome, String>>,
    ) -> (InstalledAppsUi, Arc<FakeBackend>, egui::Context) {
        let backend = Arc::new(FakeBackend {
            apps: vec![
                app("a", ActionKind::Uninstall),
                app("b", ActionKind::Manage),
                app("c", ActionKind::Unavailable),
            ],
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(outcomes.into()),
        });
        let mut ui = InstalledAppsUi {
            backend: backend.clone(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        ui.refresh(&ctx);
        wait(&mut ui);
        (ui, backend, ctx)
    }

    fn wait(ui: &mut InstalledAppsUi) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while ui.job.is_some() && Instant::now() < deadline {
            ui.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(ui.job.is_none(), "fake background job did not finish");
    }

    #[test]
    fn inventory_and_review_never_select_or_launch_automatically() {
        let (mut ui, backend, _) = fixture(Vec::new());
        assert!(ui.selected.is_empty());
        ui.prepare_review();
        assert!(ui.review.is_none());
        ui.selected.extend(["a".to_owned(), "c".to_owned()]);
        ui.prepare_review();
        assert_eq!(
            ui.review
                .as_ref()
                .unwrap()
                .iter()
                .map(|app| app.id.as_str())
                .collect::<Vec<_>>(),
            ["a"]
        );
        assert!(backend.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn primary_action_names_app_and_distinguishes_direct_uninstall_from_manager() {
        assert_eq!(
            action_button_label(&app("a", ActionKind::Uninstall)),
            "Uninstall App a"
        );
        assert_eq!(
            action_button_label(&app("b", ActionKind::Manage)),
            "Open system manager for App b"
        );
        assert_eq!(action_label(ActionKind::Uninstall), "Uninstall");
    }

    #[test]
    fn unconfirmed_handoff_requires_acknowledgment_and_explicit_next_action() {
        let (mut ui, backend, ctx) = fixture(vec![
            Ok(Outcome::Launched("System app manager opened.".to_owned())),
            Ok(Outcome::Removed(
                "Native inventory confirms removal.".to_owned(),
            )),
        ]);
        ui.selected.extend(["a".to_owned(), "b".to_owned()]);
        ui.prepare_review();
        ui.start_reviewed(&ctx);
        wait(&mut ui);
        assert_eq!(*backend.calls.lock().unwrap(), ["a"]);
        let guide = ui.guide.as_ref().unwrap();
        assert_eq!(guide.results[0].kind, ResultKind::Unconfirmed);
        assert!(!guide.can_start());
        ui.start_next(&ctx);
        assert_eq!(*backend.calls.lock().unwrap(), ["a"]);
        ui.guide.as_mut().unwrap().external_finished = true;
        assert_eq!(*backend.calls.lock().unwrap(), ["a"]);
        ui.start_next(&ctx);
        wait(&mut ui);
        assert_eq!(*backend.calls.lock().unwrap(), ["a", "b"]);
        let guide = ui.guide.as_ref().unwrap();
        assert_eq!(guide.results[0].kind, ResultKind::Unconfirmed);
        assert_eq!(guide.results[1].kind, ResultKind::Removed);
        assert!(!guide.can_start());
    }

    #[test]
    fn cancelled_and_failed_actions_do_not_become_removals_or_start_next_app() {
        let (mut ui, backend, ctx) = fixture(vec![
            Ok(Outcome::Cancelled(
                "User cancelled the installer.".to_owned(),
            )),
            Err("Action failed.".to_owned()),
        ]);
        ui.selected.extend(["a".to_owned(), "b".to_owned()]);
        ui.prepare_review();
        ui.start_reviewed(&ctx);
        wait(&mut ui);
        assert_eq!(
            ui.guide.as_ref().unwrap().results[0].kind,
            ResultKind::Cancelled
        );
        assert_eq!(*backend.calls.lock().unwrap(), ["a"]);
        ui.start_next(&ctx);
        wait(&mut ui);
        assert_eq!(
            ui.guide.as_ref().unwrap().results[1].kind,
            ResultKind::Failed
        );
        assert_eq!(
            ui.guide
                .as_ref()
                .unwrap()
                .results
                .iter()
                .filter(|result| result.kind == ResultKind::Removed)
                .count(),
            0
        );
    }

    #[test]
    fn stopping_after_current_preserves_results_and_prevents_next_launch() {
        let (mut ui, backend, ctx) = fixture(vec![Ok(Outcome::Removed("Removed.".to_owned()))]);
        ui.selected.extend(["a".to_owned(), "b".to_owned()]);
        ui.prepare_review();
        ui.start_reviewed(&ctx);
        ui.guide.as_mut().unwrap().stop_after_current = true;
        wait(&mut ui);
        assert!(ui.guide.as_ref().unwrap().ended);
        ui.start_next(&ctx);
        assert_eq!(*backend.calls.lock().unwrap(), ["a"]);
    }

    #[test]
    fn lost_background_result_stays_unconfirmed_before_any_next_action() {
        let (mut ui, backend, _) = fixture(Vec::new());
        ui.guide = Some(Guide {
            apps: vec![
                app("a", ActionKind::Uninstall),
                app("b", ActionKind::Manage),
            ],
            next: 0,
            results: Vec::new(),
            external_pending: false,
            external_finished: false,
            stop_after_current: false,
            ended: false,
        });
        let (sender, receiver) = mpsc::channel::<JobResult>();
        drop(sender);
        ui.job = Some(Job {
            receiver,
            uninstalling: true,
        });
        ui.poll();
        let guide = ui.guide.as_ref().unwrap();
        assert_eq!(guide.results[0].kind, ResultKind::Unconfirmed);
        assert!(!guide.can_start());
        assert!(backend.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn source_scope_and_text_filters_keep_hidden_selections() {
        let (mut ui, _, _) = fixture(Vec::new());
        ui.selected.insert("b".to_owned());
        ui.query = "App a".to_owned();
        ui.source = Some("Native package".to_owned());
        ui.scope = Some("Current user".to_owned());
        ui.filter_apps();
        assert_eq!(ui.visible, [0]);
        assert!(ui.selected.contains("b"));
        ui.scope = Some("Another scope".to_owned());
        ui.filter_apps();
        assert!(ui.visible.is_empty());
    }

    #[test]
    fn rendered_checkboxes_select_only_clicked_available_apps() {
        let (mut page, backend, ctx) = fixture(Vec::new());
        let draw = |page: &mut InstalledAppsUi, time, events| {
            let _output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(900.0, 600.0),
                    )),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| page.show(ui),
            );
        };
        draw(&mut page, 0.1, Vec::new());
        assert!(page.selected.is_empty());
        let checkbox = ctx
            .data_mut(|data| {
                data.get_temp::<egui::Rect>(egui::Id::new((
                    "installed_app_checkbox",
                    "a".to_owned(),
                )))
            })
            .unwrap();
        for (time, pressed) in [(0.2, true), (0.3, false)] {
            draw(
                &mut page,
                time,
                vec![
                    egui::Event::PointerMoved(checkbox.center()),
                    egui::Event::PointerButton {
                        pos: checkbox.center(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert_eq!(page.selected, HashSet::from(["a".to_owned()]));
        draw(&mut page, 0.35, Vec::new());
        let unavailable = ctx
            .data_mut(|data| {
                data.get_temp::<egui::Rect>(egui::Id::new((
                    "installed_app_checkbox",
                    "c".to_owned(),
                )))
            })
            .unwrap();
        for (time, pressed) in [(0.4, true), (0.5, false)] {
            draw(
                &mut page,
                time,
                vec![
                    egui::Event::PointerMoved(unavailable.center()),
                    egui::Event::PointerButton {
                        pos: unavailable.center(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert_eq!(page.selected, HashSet::from(["a".to_owned()]));
        assert!(backend.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn rendered_columns_and_toolbar_align_independently_of_text_length() {
        let (mut page, _, ctx) = fixture(Vec::new());
        let apps = &mut page.inventory.as_mut().unwrap().apps;
        apps[0].name = "Short".to_owned();
        apps[0].source = "Win32".to_owned();
        apps[0].size_bytes = Some(8);
        apps[1].name = "An application with a much longer display name".to_owned();
        apps[1].source = "Windows Store package".to_owned();
        apps[1].size_bytes = Some(9_000_000_000);
        page.filter_apps();
        let draw = |page: &mut InstalledAppsUi, width| {
            let _output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 800.0),
                    )),
                    ..Default::default()
                },
                |ui| page.show(ui),
            );
        };
        draw(&mut page, 1240.0);
        let row_rect = |column: &str, id: &str| {
            ctx.data_mut(|data| data.get_temp::<egui::Rect>(egui::Id::new((column, id.to_owned()))))
                .unwrap()
        };
        assert!(
            (row_rect("installed_app_source", "a").left()
                - row_rect("installed_app_source", "b").left())
            .abs()
                < 0.5
        );
        let size_a = row_rect("installed_app_size", "a");
        let size_b = row_rect("installed_app_size", "b");
        assert!((size_a.right() - size_b.right()).abs() < 0.5);
        assert!(size_a.right() > 1150.0);
        let search = ctx
            .data_mut(|data| data.get_temp::<egui::Rect>(egui::Id::new("installed_search_control")))
            .unwrap();
        for column in 0..3 {
            let control = ctx
                .data_mut(|data| {
                    data.get_temp::<egui::Rect>(egui::Id::new(("installed_filter_slot", column)))
                })
                .unwrap();
            assert!((control.center().y - search.center().y).abs() < 0.5);
        }
        draw(&mut page, 480.0);
        let size = row_rect("installed_app_size", "a");
        assert!(size.right() <= 480.0);
        assert!(size.left() > 300.0);
        assert!(
            AppColumns::new(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(480.0, 62.0)
            ))
            .source
            .is_none()
        );
    }
}
