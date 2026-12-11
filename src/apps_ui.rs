use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText, Vec2};

use crate::app::{CONTROL_HEIGHT, control_text_edit, format_bytes};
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
    icons: crate::app_icon_cache::AppIconCache,
    backend: Arc<dyn Backend>,
    inventory: Option<Inventory>,
    loaded: bool,
    job: Option<Job>,
    error: Option<String>,
    query: String,
    source: Option<String>,
    scope: Option<String>,
    sources: Vec<String>,
    scopes: Vec<String>,
    largest_first: bool,
    visible: Vec<usize>,
    selected: HashSet<String>,
    review: Option<Vec<InstalledApp>>,
    guide: Option<Guide>,
}

impl Default for InstalledAppsUi {
    fn default() -> Self {
        Self {
            icons: crate::app_icon_cache::AppIconCache::default(),
            backend: Arc::new(NativeBackend),
            inventory: None,
            loaded: false,
            job: None,
            error: None,
            query: String::new(),
            source: None,
            scope: None,
            sources: Vec::new(),
            scopes: Vec::new(),
            largest_first: false,
            visible: Vec::new(),
            selected: HashSet::new(),
            review: None,
            guide: None,
        }
    }
}

fn filter_dropdown(
    ui: &mut egui::Ui,
    id: &str,
    width: f32,
    all_label: &str,
    selected: &mut Option<String>,
    options: &[String],
) -> egui::Response {
    let mut changed = false;
    let mut response = egui::ComboBox::from_id_salt(id)
        .width(width)
        .truncate()
        .selected_text(selected.as_deref().unwrap_or(all_label))
        .show_ui(ui, |ui| {
            changed |= ui.selectable_value(selected, None, all_label).changed();
            for value in options {
                if ui
                    .selectable_label(selected.as_ref() == Some(value), value)
                    .clicked()
                    && selected.as_ref() != Some(value)
                {
                    *selected = Some(value.clone());
                    changed = true;
                }
            }
        })
        .response;
    if changed {
        response.mark_changed();
    }
    response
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
            ui.horizontal(|ui| {
                let total = self
                    .inventory
                    .as_ref()
                    .map_or(0, |inventory| inventory.apps.len());
                let summary = if self.visible.len() == total {
                    format!("{} apps", total)
                } else {
                    format!("{} of {} apps", self.visible.len(), total)
                };
                ui.label(RichText::new(summary).size(12.0).color(MUTED));
                if !self.selected.is_empty() {
                    ui.separator();
                    ui.label(RichText::new(format!("{} selected", self.selected.len())).strong());
                    if ui
                        .button("Clear")
                        .on_hover_text("Clear selection")
                        .clicked()
                    {
                        self.selected.clear();
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !self.selected.is_empty(),
                            egui::Button::new(RichText::new("Review selected…").strong()).fill(
                                if self.selected.is_empty() {
                                    SURFACE
                                } else {
                                    ACCENT.gamma_multiply(0.20)
                                },
                            ),
                        )
                        .clicked()
                    {
                        self.prepare_review();
                    }
                });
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
                self.icons.reset();
                let mut sources = BTreeSet::new();
                let mut scopes = BTreeSet::new();
                for app in &inventory.apps {
                    if !app.source.is_empty() {
                        sources.insert(app.source.as_str());
                    }
                    if !app.scope.is_empty() {
                        scopes.insert(app.scope.as_str());
                    }
                }
                self.sources = sources.into_iter().map(str::to_owned).collect();
                self.scopes = scopes.into_iter().map(str::to_owned).collect();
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
        let search_id = ui.make_persistent_id("installed_apps_search");
        let changed = if width >= 820.0 {
            ui.horizontal(|ui| {
                let search_width = (width - 506.0).clamp(220.0, 420.0);
                let search_changed = self.search_control(ui, search_id, search_width);
                let dropdown_changed = self.filter_controls(ui);
                search_changed || dropdown_changed
            })
            .inner
        } else {
            let search_changed = ui
                .horizontal(|ui| self.search_control(ui, search_id, width))
                .inner;
            let dropdown_changed = ui.horizontal(|ui| self.filter_controls(ui)).inner;
            search_changed || dropdown_changed
        };
        if changed {
            self.filter_apps();
        }
    }

    fn search_control(&mut self, ui: &mut egui::Ui, id: egui::Id, width: f32) -> bool {
        ui.allocate_ui_with_layout(
            Vec2::new(width, CONTROL_HEIGHT),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_width(width);
                icons::ui(ui, Icon::Search, 18.0, MUTED);
                let has_query = !self.query.is_empty();
                let clear_width = if has_query {
                    CONTROL_HEIGHT + ui.spacing().item_spacing.x
                } else {
                    0.0
                };
                let edit = ui.add(
                    control_text_edit(ui, &mut self.query)
                        .id(id)
                        .hint_text("Search apps or publishers")
                        .desired_width(ui.available_width() - clear_width),
                );
                let clear = has_query.then(|| icons::button(ui, Icon::Close, "Clear search"));
                let cleared = clear.as_ref().is_some_and(egui::Response::clicked);
                if cleared {
                    self.query.clear();
                    edit.request_focus();
                }
                #[cfg(test)]
                ui.ctx().data_mut(|data| {
                    data.insert_temp(egui::Id::new("installed_search_control"), edit.rect);
                    data.insert_temp(egui::Id::new("installed_search_id"), edit.id);
                    data.insert_temp(
                        egui::Id::new("installed_search_clear"),
                        clear.map(|clear| clear.rect),
                    );
                });
                edit.changed() || cleared
            },
        )
        .inner
    }

    fn filter_controls(&mut self, ui: &mut egui::Ui) -> bool {
        let column_width =
            ((ui.available_width() - ui.spacing().item_spacing.x * 2.0) / 3.0).min(160.0);
        let mut changed = false;
        for column in 0..3 {
            let response = ui
                .allocate_ui_with_layout(
                    Vec2::new(column_width, CONTROL_HEIGHT),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().interact_size.y = CONTROL_HEIGHT;
                        match column {
                            0 => filter_dropdown(
                                ui,
                                "apps_source",
                                column_width,
                                "All types",
                                &mut self.source,
                                &self.sources,
                            ),
                            1 => filter_dropdown(
                                ui,
                                "apps_scope",
                                column_width,
                                "All scopes",
                                &mut self.scope,
                                &self.scopes,
                            ),
                            _ => {
                                const SORT_OPTIONS: [(bool, &str); 2] =
                                    [(false, "Name A–Z"), (true, "Largest first")];
                                let selected_text = SORT_OPTIONS[usize::from(self.largest_first)].1;
                                egui::ComboBox::from_id_salt("apps_sort")
                                    .width(column_width)
                                    .truncate()
                                    .selected_text(selected_text)
                                    .show_ui(ui, |ui| {
                                        for (largest_first, label) in SORT_OPTIONS {
                                            changed |= ui
                                                .selectable_value(
                                                    &mut self.largest_first,
                                                    largest_first,
                                                    label,
                                                )
                                                .changed();
                                        }
                                    })
                                    .response
                            }
                        }
                    },
                )
                .inner;
            changed |= response.changed();
            #[cfg(test)]
            ui.ctx().data_mut(|data| {
                data.insert_temp(
                    egui::Id::new(("installed_filter_slot", column)),
                    response.rect,
                );
            });
        }
        changed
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
            ui.allocate_exact_size(Vec2::new(table_width, 29.0), egui::Sense::hover());
        let columns = AppColumns::new(header);
        #[cfg(test)]
        ui.ctx().data_mut(|data| {
            data.insert_temp(egui::Id::new("installed_header_row"), header);
            data.insert_temp(egui::Id::new("installed_header_size"), columns.size);
            if let Some(source) = columns.source {
                data.insert_temp(egui::Id::new("installed_header_source"), source);
            }
        });
        fixed_label(ui, columns.name, "Application", 12.0, MUTED, false);
        if let Some(source) = columns.source {
            fixed_label(ui, source, "Installation", 12.0, MUTED, false);
        }
        fixed_label(ui, columns.size, "Reported size", 12.0, MUTED, true);
        if let Some(action) = columns.action {
            fixed_label(ui, action, "Removal", 12.0, MUTED, false);
        }
        ui.separator();
        let row_height = if table_width < 720.0 { 82.0 } else { 74.0 };
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::ScrollArea::vertical()
                .id_salt("installed_apps_list")
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .auto_shrink([false, false])
                .show_rows(ui, row_height, self.visible.len(), |ui, range| {
                    for row in range {
                        let app = &inventory.apps[self.visible[row]];
                        let selected = self.selected.contains(&app.id);
                        if let Some(selected) = draw_app_row(
                            ui,
                            app,
                            inventory.icons.get(&app.id),
                            &mut self.icons,
                            selected,
                            row_height,
                        ) {
                            if selected {
                                self.selected.insert(app.id.clone());
                            } else {
                                self.selected.remove(&app.id);
                            }
                        }
                    }
                });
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

fn draw_app_row(
    ui: &mut egui::Ui,
    app: &InstalledApp,
    icon_source: Option<&crate::installed::IconSource>,
    icon_cache: &mut crate::app_icon_cache::AppIconCache,
    mut selected: bool,
    row_height: f32,
) -> Option<bool> {
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), row_height),
        egui::Sense::hover(),
    );
    // The parent has reserved the complete virtual row. Absolute child widgets
    // can move their own cursor without changing the next row's position.
    let mut row_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("installed_app_row", &app.id))
            .global_scope(true)
            .max_rect(rect),
    );
    let ui = &mut row_ui;
    #[cfg(test)]
    let drawn_at = ui.input(|input| input.time);
    #[cfg(test)]
    ui.ctx().data_mut(|data| {
        data.insert_temp(
            egui::Id::new(("installed_app_row", app.id.clone())),
            (drawn_at, rect),
        );
    });
    let columns = AppColumns::new(rect);
    if selected {
        ui.painter()
            .rect_filled(rect, 0.0, ACCENT.gamma_multiply(0.09));
    } else if response.hovered() {
        ui.painter()
            .rect_filled(rect, 0.0, SURFACE.gamma_multiply(0.55));
    }
    ui.painter().hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        egui::Stroke::new(1.0_f32, Color32::from_rgb(39, 47, 59)),
    );
    let checkbox = ui
        .push_id(("installed_app", &app.id), |ui| {
            ui.add_enabled_ui(app.action != ActionKind::Unavailable, |ui| {
                ui.put(
                    columns.checkbox,
                    egui::Checkbox::without_text(&mut selected),
                )
            })
            .inner
        })
        .inner;
    checkbox.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Checkbox,
            ui.is_enabled() && app.action != ActionKind::Unavailable,
            selected,
            format!(
                "Select {} for review, {}, {}, {}",
                app.name,
                app.source,
                app.scope,
                app.size_bytes
                    .map(format_bytes)
                    .unwrap_or_else(|| "size unknown".to_owned())
            ),
        )
    });
    #[cfg(test)]
    ui.ctx().data_mut(|data| {
        data.insert_temp(
            egui::Id::new(("installed_app_checkbox", app.id.clone())),
            checkbox.rect,
        );
    });
    let changed = checkbox.changed();
    if app.action == ActionKind::Unavailable {
        checkbox.on_hover_text(&app.review);
    }
    icon_cache.paint(ui, &app.id, &app.name, icon_source, columns.icon);
    fixed_label(
        ui,
        line_rect(columns.name, 13.0, 23.0),
        &app.name,
        16.0,
        ui.visuals().text_color(),
        false,
    );
    let detail = [&app.publisher, &app.version]
        .into_iter()
        .filter(|part| !part.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" · ");
    fixed_label(
        ui,
        line_rect(columns.name, 39.0, 19.0),
        &detail,
        12.0,
        MUTED,
        false,
    );
    if let Some(source) = columns.source {
        let _label = fixed_label(
            ui,
            line_rect(source, 15.0, 22.0),
            &app.source,
            13.0,
            ui.visuals().text_color(),
            false,
        );
        #[cfg(test)]
        ui.ctx().data_mut(|data| {
            data.insert_temp(
                egui::Id::new(("installed_app_source", app.id.clone())),
                _label.rect,
            )
        });
        fixed_label(
            ui,
            line_rect(source, 40.0, 19.0),
            &app.scope,
            12.0,
            MUTED,
            false,
        );
    } else {
        let metadata = [
            app.source.as_str(),
            app.scope.as_str(),
            action_label(app.action),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        let meta_rect = egui::Rect::from_min_max(
            egui::pos2(columns.name.left(), rect.top() + 61.0),
            egui::pos2(rect.right() - 18.0, rect.bottom()),
        );
        fixed_label(ui, meta_rect, &metadata, 11.0, MUTED, false).on_hover_text(&app.review);
    }
    let size_text = app
        .size_bytes
        .map(format_bytes)
        .unwrap_or_else(|| "Unknown".to_owned());
    let availability_below_size = columns.source.is_some() && columns.action.is_none();
    let label = fixed_label(
        ui,
        line_rect(
            columns.size,
            if availability_below_size { 14.0 } else { 26.0 },
            23.0,
        ),
        &size_text,
        13.0,
        ui.visuals().text_color(),
        true,
    );
    #[cfg(test)]
    ui.ctx().data_mut(|data| {
        data.insert_temp(
            egui::Id::new(("installed_app_size", app.id.clone())),
            label.rect,
        )
    });
    label.on_hover_text(
        "Size reported by the native app inventory. Uninstalling may reclaim a different amount.",
    );
    if availability_below_size {
        let availability = row_action_label(app.action);
        let _response = fixed_label(
            ui,
            line_rect(columns.size, 41.0, 20.0),
            availability,
            12.0,
            MUTED,
            true,
        )
        .on_hover_text(&app.review);
        #[cfg(test)]
        ui.ctx().data_mut(|data| {
            data.insert_temp(
                egui::Id::new(("installed_app_availability", app.id.clone())),
                (availability.to_owned(), _response.rect),
            );
        });
    }
    if let Some(action) = columns.action {
        fixed_label(
            ui,
            line_rect(action, 27.0, 22.0),
            row_action_label(app.action),
            12.0,
            MUTED,
            false,
        )
        .on_hover_text(&app.review);
    }
    #[cfg(test)]
    ui.ctx().data_mut(|data| {
        data.insert_temp(
            egui::Id::new(("installed_app_icon", app.id.clone())),
            columns.icon,
        );
        if let Some(action) = columns.action {
            data.insert_temp(
                egui::Id::new(("installed_app_action", app.id.clone())),
                action,
            );
        }
    });
    changed.then_some(selected)
}

struct AppColumns {
    checkbox: egui::Rect,
    icon: egui::Rect,
    name: egui::Rect,
    source: Option<egui::Rect>,
    size: egui::Rect,
    action: Option<egui::Rect>,
}

impl AppColumns {
    fn new(row: egui::Rect) -> Self {
        let medium = row.width() >= 720.0;
        let wide = row.width() >= 1020.0;
        let right = row.right() - 18.0;
        let action_width = 148.0;
        let action_left = right - action_width;
        let size_right = if wide { action_left - 28.0 } else { right };
        let size_left = size_right - if medium { 112.0 } else { 94.0 };
        let installation_width = (row.width() * 0.21).clamp(170.0, 270.0);
        let source_right = size_left - 32.0;
        let source_left = source_right - installation_width;
        let name_right = if medium {
            source_left - 28.0
        } else {
            size_left - 18.0
        };
        let column = |left, right| {
            egui::Rect::from_min_max(egui::pos2(left, row.top()), egui::pos2(right, row.bottom()))
        };
        Self {
            checkbox: egui::Rect::from_center_size(
                egui::pos2(row.left() + 18.0, row.center().y),
                Vec2::splat(22.0),
            ),
            icon: egui::Rect::from_center_size(
                egui::pos2(row.left() + 59.0, row.center().y),
                Vec2::splat(38.0),
            ),
            name: column(row.left() + 96.0, name_right),
            source: medium.then(|| column(source_left, source_right)),
            size: column(size_left, size_right),
            action: wide.then(|| column(action_left, right)),
        }
    }
}

fn row_action_label(action: ActionKind) -> &'static str {
    match action {
        ActionKind::Uninstall => "Uninstall",
        ActionKind::Manage => "System manager",
        ActionKind::Unavailable => "Unavailable",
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
    let mut label_ui = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(
        egui::Layout::top_down(if right_align {
            egui::Align::Max
        } else {
            egui::Align::Min
        }),
    ));
    label_ui
        .add(egui::Label::new(RichText::new(text).size(size).color(color)).truncate())
        .on_hover_text(text)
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
                ..Default::default()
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
    fn rendered_columns_align_independently_of_text_length() {
        let (mut page, _, ctx) = fixture(Vec::new());
        let mut style = (*ctx.global_style()).clone();
        style.spacing.scroll = egui::style::ScrollStyle::solid();
        style.animation_time = 0.0;
        ctx.set_global_style(style);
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
                |ui| {
                    egui::Frame::new()
                        .inner_margin(20)
                        .show(ui, |ui| page.show(ui));
                },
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
        let header_size = ctx
            .data_mut(|data| data.get_temp::<egui::Rect>(egui::Id::new("installed_header_size")))
            .unwrap();
        let header_source = ctx
            .data_mut(|data| data.get_temp::<egui::Rect>(egui::Id::new("installed_header_source")))
            .unwrap();
        assert!((header_size.right() - size_a.right()).abs() < 0.5);
        assert!((header_source.left() - row_rect("installed_app_source", "a").left()).abs() < 0.5);
        assert!(size_a.right() > 950.0 && size_a.right() < 1100.0);
        let removal = row_rect("installed_app_action", "a");
        assert!(removal.left() > size_a.right());
        assert!(removal.right() > 1150.0);
        let icon = row_rect("installed_app_icon", "a");
        assert_eq!(icon.size(), Vec2::splat(38.0));
        let columns = AppColumns::new(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            Vec2::new(1240.0, 74.0),
        ));
        assert!(columns.name.width() < 1240.0 * 0.45);
        assert!(columns.source.unwrap().width() > 220.0);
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
        assert!(
            AppColumns::new(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(480.0, 82.0)
            ))
            .action
            .is_none()
        );
    }

    #[test]
    fn medium_rows_show_removal_availability_without_hiding_installation_metadata() {
        let (mut page, _, ctx) = fixture(Vec::new());
        let _output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(900.0, 700.0),
                )),
                ..Default::default()
            },
            |ui| {
                egui::Frame::new()
                    .inner_margin(20)
                    .show(ui, |ui| page.show(ui));
            },
        );
        for (id, expected) in [
            ("a", "Uninstall"),
            ("b", "System manager"),
            ("c", "Unavailable"),
        ] {
            let (text, availability) = ctx
                .data_mut(|data| {
                    data.get_temp::<(String, egui::Rect)>(egui::Id::new((
                        "installed_app_availability",
                        id.to_owned(),
                    )))
                })
                .expect("medium row must visibly describe its removal availability");
            let size = ctx
                .data_mut(|data| {
                    data.get_temp::<egui::Rect>(egui::Id::new((
                        "installed_app_size",
                        id.to_owned(),
                    )))
                })
                .unwrap();
            let source = ctx
                .data_mut(|data| {
                    data.get_temp::<egui::Rect>(egui::Id::new((
                        "installed_app_source",
                        id.to_owned(),
                    )))
                })
                .expect("installation information remains visible at medium width");
            assert_eq!(text, expected);
            assert!(availability.top() > size.bottom());
            assert!((availability.right() - size.right()).abs() < 0.5);
            assert!(availability.right() <= 880.0);
            assert!(source.right() < size.left());
        }
    }

    #[test]
    fn search_and_dropdowns_stay_level_and_clear_returns_keyboard_focus() {
        let (mut page, _, ctx) = fixture(Vec::new());
        let mut style = (*ctx.global_style()).clone();
        style.spacing.interact_size.y = CONTROL_HEIGHT;
        style.spacing.button_padding = Vec2::new(12.0, 7.0);
        style.spacing.item_spacing = Vec2::new(9.0, 9.0);
        for text in [egui::TextStyle::Body, egui::TextStyle::Button] {
            style
                .text_styles
                .insert(text, egui::FontId::proportional(14.0));
        }
        ctx.set_global_style(style);
        let draw = |page: &mut InstalledAppsUi, width, events| {
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 540.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::Frame::new()
                        .inner_margin(20)
                        .show(ui, |ui| page.filters(ui));
                },
            );
        };
        page.query = "App a".to_owned();
        page.filter_apps();
        assert_eq!(page.visible.len(), 1);
        for width in [1240.0, 790.0] {
            draw(&mut page, width, Vec::new());
            let (search, clear, dropdowns) = ctx.data_mut(|data| {
                let search = data
                    .get_temp::<egui::Rect>(egui::Id::new("installed_search_control"))
                    .unwrap();
                let clear = data
                    .get_temp::<Option<egui::Rect>>(egui::Id::new("installed_search_clear"))
                    .unwrap()
                    .unwrap();
                let dropdowns: [egui::Rect; 3] = std::array::from_fn(|column| {
                    data.get_temp(egui::Id::new(("installed_filter_slot", column as i32)))
                        .unwrap()
                });
                (search, clear, dropdowns)
            });
            let [source, scope, sort] = dropdowns;
            for control in [search, clear, source, scope, sort] {
                assert!(
                    (control.height() - CONTROL_HEIGHT).abs() <= 0.5,
                    "{control:?}"
                );
                assert!(control.right() <= width - 20.0);
            }
            assert!((search.center().y - clear.center().y).abs() <= 0.5);
            assert!(search.right() < clear.left());
            assert!(source.right() < scope.left() && scope.right() < sort.left());
            assert!((source.center().y - scope.center().y).abs() <= 0.5);
            assert!((source.center().y - sort.center().y).abs() <= 0.5);
            if width > 820.0 {
                assert!((search.center().y - source.center().y).abs() <= 0.5);
                assert!(clear.right() < source.left());
            } else {
                assert!(search.bottom() < source.top());
            }
        }
        let (clear, search_id) = ctx.data_mut(|data| {
            (
                data.get_temp::<Option<egui::Rect>>(egui::Id::new("installed_search_clear"))
                    .unwrap()
                    .unwrap(),
                data.get_temp::<egui::Id>(egui::Id::new("installed_search_id"))
                    .unwrap(),
            )
        });
        let pos = clear.right_bottom() - Vec2::splat(3.0);
        for pressed in [true, false] {
            draw(
                &mut page,
                790.0,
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
        assert!(page.query.is_empty());
        assert_eq!(page.visible.len(), 3);
        assert!(ctx.memory(|memory| memory.has_focus(search_id)));
        draw(
            &mut page,
            790.0,
            vec![egui::Event::Text("App B".to_owned())],
        );
        assert_eq!(page.query, "App B");
        assert_eq!(page.visible.len(), 1);
        draw(
            &mut page,
            790.0,
            vec![
                egui::Event::Key {
                    key: egui::Key::A,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                },
                egui::Event::Text("App C".to_owned()),
            ],
        );
        assert_eq!(page.query, "App C");
        assert_eq!(page.visible.len(), 1);
    }

    #[test]
    fn virtual_rows_keep_exact_stride_and_checkbox_hits_after_scroll() {
        for (width, stride) in [(1240.0, 74.0), (480.0, 82.0)] {
            let (mut page, backend, ctx) = fixture(Vec::new());
            page.inventory.as_mut().unwrap().apps = (0..30)
                .map(|index| app(&format!("row-{index:02}"), ActionKind::Uninstall))
                .collect();
            page.filter_apps();
            let mut style = (*ctx.global_style()).clone();
            style.animation_time = 0.0;
            ctx.set_global_style(style);
            let draw = |page: &mut InstalledAppsUi, time, events| {
                let _output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(width, 620.0),
                        )),
                        time: Some(time),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        egui::Frame::new()
                            .inner_margin(20)
                            .show(ui, |ui| page.show(ui));
                    },
                );
            };
            let rows_at = |time| {
                (0..30)
                    .filter_map(|index| {
                        let id = format!("row-{index:02}");
                        let drawn = ctx.data_mut(|data| {
                            data.get_temp::<(f64, egui::Rect)>(egui::Id::new((
                                "installed_app_row",
                                id.clone(),
                            )))
                        });
                        drawn
                            .filter(|(drawn_at, _)| *drawn_at == time)
                            .map(|(_, rect)| (id, rect))
                    })
                    .collect::<Vec<_>>()
            };
            let check_rows = |rows: &[(String, egui::Rect)]| {
                assert!(rows.len() >= 2);
                for pair in rows.windows(2) {
                    assert!((pair[1].1.top() - pair[0].1.top() - stride).abs() < 0.5);
                    assert!((pair[0].1.height() - stride).abs() < 0.5);
                    assert!(pair[0].1.bottom() <= pair[1].1.top() + 0.5);
                }
                for (id, row) in rows {
                    let checkbox = ctx
                        .data_mut(|data| {
                            data.get_temp::<egui::Rect>(egui::Id::new((
                                "installed_app_checkbox",
                                id.clone(),
                            )))
                        })
                        .unwrap();
                    assert!(row.contains_rect(checkbox));
                }
            };
            draw(&mut page, 0.0, Vec::new());
            draw(&mut page, 0.1, Vec::new());
            let initial_rows = rows_at(0.1);
            check_rows(&initial_rows);
            let header = ctx
                .data_mut(|data| data.get_temp::<egui::Rect>(egui::Id::new("installed_header_row")))
                .unwrap();
            assert!(initial_rows[0].1.top() >= header.bottom());
            let header_click = egui::pos2(initial_rows[0].1.left() + 18.0, header.center().y);
            for (time, pressed) in [(0.2, true), (0.3, false)] {
                draw(
                    &mut page,
                    time,
                    vec![
                        egui::Event::PointerMoved(header_click),
                        egui::Event::PointerButton {
                            pos: header_click,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            assert!(page.selected.is_empty());
            draw(
                &mut page,
                0.4,
                vec![
                    egui::Event::PointerMoved(egui::pos2(width * 0.5, 550.0)),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: Vec2::new(0.0, -600.0),
                        phase: egui::TouchPhase::Move,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            for step in 1..=16 {
                draw(&mut page, 0.4 + f64::from(step) * 0.1, Vec::new());
            }
            let scrolled_rows = rows_at(2.0);
            check_rows(&scrolled_rows);
            assert_ne!(scrolled_rows[0].0, "row-00");
            let target = scrolled_rows
                .iter()
                .find(|(_, rect)| rect.top() > header.bottom() + 30.0 && rect.bottom() < 580.0)
                .unwrap()
                .0
                .clone();
            let checkbox = ctx
                .data_mut(|data| {
                    data.get_temp::<egui::Rect>(egui::Id::new((
                        "installed_app_checkbox",
                        target.clone(),
                    )))
                })
                .unwrap();
            draw(
                &mut page,
                2.05,
                vec![egui::Event::PointerMoved(checkbox.center())],
            );
            for (time, pressed) in [(2.1, true), (2.2, false)] {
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
            assert_eq!(page.selected, HashSet::from([target]));
            assert!(backend.calls.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn inventory_replacement_refreshes_distinct_sorted_filter_options() {
        let (mut page, _, _) = fixture(Vec::new());
        assert_eq!(page.sources.len(), 1);
        assert_eq!(page.scopes, ["Current user"]);
        let mut inventory = page.inventory.take().unwrap();
        inventory.apps[0].source = "Zeta".to_owned();
        inventory.apps[1].source = "Alpha".to_owned();
        inventory.apps[2].source = "Alpha".to_owned();
        inventory.apps[0].scope = "System".to_owned();
        inventory.apps[1].scope.clear();
        let (sender, receiver) = mpsc::channel();
        sender.send(JobResult::Inventory(Ok(inventory))).unwrap();
        page.job = Some(Job {
            receiver,
            uninstalling: false,
        });
        page.poll();
        assert_eq!(page.sources, ["Alpha", "Zeta"]);
        assert_eq!(page.scopes, ["Current user", "System"]);
    }
}
