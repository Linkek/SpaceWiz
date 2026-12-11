use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText, Vec2};

use crate::app::{CONTROL_HEIGHT, control_text_edit, format_bytes};
use crate::icons::{self, Icon};
use crate::installed::{self, ActionKind, InstalledApp, Inventory, Outcome, PendingStatus};

const PANEL: Color32 = Color32::from_rgb(23, 28, 37);
const SURFACE: Color32 = Color32::from_rgb(30, 36, 47);
const MUTED: Color32 = Color32::from_rgb(142, 154, 171);
const ACCENT: Color32 = Color32::from_rgb(111, 226, 189);
const AMBER: Color32 = Color32::from_rgb(246, 180, 95);
const REMOVAL_CHECK_INTERVAL: Duration = Duration::from_secs(3);
const MAX_CHECK_RETRY_INTERVAL: Duration = Duration::from_secs(60);

trait Backend: Send + Sync {
    fn inventory(&self) -> Result<Inventory, String>;
    fn uninstall(&self, app: &InstalledApp) -> Result<Outcome, String>;
    fn check_pending(
        &self,
        app: &InstalledApp,
        operation: Option<&str>,
    ) -> Result<PendingStatus, String>;
}

struct NativeBackend;

impl Backend for NativeBackend {
    fn inventory(&self) -> Result<Inventory, String> {
        installed::inventory()
    }
    fn uninstall(&self, app: &InstalledApp) -> Result<Outcome, String> {
        installed::uninstall(app)
    }
    fn check_pending(
        &self,
        app: &InstalledApp,
        operation: Option<&str>,
    ) -> Result<PendingStatus, String> {
        installed::check_pending(app, operation)
    }
}

enum JobResult {
    Inventory(Result<(Inventory, AppIndex), String>),
    Uninstall(Result<Outcome, String>),
    CheckRemoval(Result<PendingStatus, String>),
}

#[derive(Default)]
struct AppIndex {
    search_text: Vec<String>,
    by_name: Vec<usize>,
    by_size: Vec<usize>,
}

impl AppIndex {
    fn new(apps: &[InstalledApp]) -> Self {
        let names: Vec<_> = apps.iter().map(|app| app.name.to_lowercase()).collect();
        let search_text = apps
            .iter()
            .map(|app| format!("{} {} {}", app.name, app.publisher, app.version).to_lowercase())
            .collect();
        let mut by_name: Vec<_> = (0..apps.len()).collect();
        by_name.sort_unstable_by(|&a, &b| {
            names[a]
                .cmp(&names[b])
                .then_with(|| apps[a].id.cmp(&apps[b].id))
        });
        let mut by_size = by_name.clone();
        by_size.sort_by_key(|&index| std::cmp::Reverse(apps[index].size_bytes));
        Self {
            search_text,
            by_name,
            by_size,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Inventory,
    Uninstall,
    CheckRemoval,
}

struct Job {
    receiver: Receiver<JobResult>,
    kind: JobKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResultKind {
    Removed,
    Launched,
    Unconfirmed,
    Cancelled,
    Failed,
}

struct AppResult {
    app: InstalledApp,
    kind: ResultKind,
    message: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GuideStage {
    Running,
    Stopping,
    WaitingAfterStop,
    Paused,
    Ended,
}

struct Guide {
    apps: Vec<InstalledApp>,
    next: usize,
    results: Vec<AppResult>,
    stage: GuideStage,
    external_closed: bool,
    next_check: Option<Instant>,
    check_error: Option<(String, Duration)>,
    operation: Option<String>,
}

impl Guide {
    fn new(apps: Vec<InstalledApp>) -> Self {
        Self {
            apps,
            next: 0,
            results: Vec::new(),
            stage: GuideStage::Running,
            external_closed: false,
            next_check: None,
            check_error: None,
            operation: None,
        }
    }

    fn is_active(&self) -> bool {
        self.stage != GuideStage::Ended
    }

    fn external_pending(&self) -> bool {
        self.results.last().is_some_and(|result| {
            matches!(result.kind, ResultKind::Launched | ResultKind::Unconfirmed)
        })
    }

    fn can_continue(&self) -> bool {
        self.stage == GuideStage::Paused
            && self.next < self.apps.len()
            && (!self.external_pending() || self.external_closed)
    }

    fn record(&mut self, outcome: Result<Outcome, String>) {
        let (kind, message) = match outcome {
            Ok(Outcome::Removed(message)) => (ResultKind::Removed, message),
            Ok(Outcome::Launched { message, operation }) => {
                self.operation = operation;
                (ResultKind::Launched, message)
            }
            Ok(Outcome::Cancelled(message)) => (ResultKind::Cancelled, message),
            Err(message) => (ResultKind::Failed, message),
        };
        self.record_result(kind, message);
    }

    fn record_result(&mut self, kind: ResultKind, message: String) {
        let Some(app) = self.apps.get(self.next).cloned() else {
            return;
        };
        self.external_closed = false;
        self.check_error = None;
        self.results.push(AppResult { app, kind, message });
        self.next += 1;
        self.stage = if self.stage == GuideStage::Stopping && self.external_pending() {
            GuideStage::WaitingAfterStop
        } else if self.stage == GuideStage::Stopping
            || (kind == ResultKind::Removed && self.next == self.apps.len())
        {
            GuideStage::Ended
        } else if kind == ResultKind::Removed {
            GuideStage::Running
        } else {
            GuideStage::Paused
        };
        self.next_check =
            (kind == ResultKind::Launched).then(|| Instant::now() + REMOVAL_CHECK_INTERVAL);
    }
}

pub struct InstalledAppsUi {
    icons: crate::app_icon_cache::AppIconCache,
    backend: Arc<dyn Backend>,
    inventory: Option<Inventory>,
    index: AppIndex,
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
            index: AppIndex::default(),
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
        if !self.loaded {
            self.refresh(ui.ctx());
        }
        let busy = self.job.is_some();
        let session_active = self.guide.as_ref().is_some_and(Guide::is_active);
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
        ui.label(
            RichText::new("Select apps to review and uninstall them one at a time.").color(MUTED),
        );
        ui.add_space(14.0);

        if let Some(error) = &self.error {
            ui.colored_label(AMBER, error);
        }
        if self
            .job
            .as_ref()
            .is_some_and(|job| job.kind == JobKind::Inventory)
        {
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
        self.review_dialog(ui.ctx());
        self.update_hidden(ui.ctx());
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        if self.job.is_some() || self.guide.as_ref().is_some_and(Guide::is_active) {
            return;
        }
        self.loaded = true;
        self.error = None;
        self.review = None;
        let (sender, receiver) = mpsc::channel();
        self.job = Some(Job {
            receiver,
            kind: JobKind::Inventory,
        });
        let backend = self.backend.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = backend.inventory().map(|inventory| {
                let index = AppIndex::new(&inventory.apps);
                (inventory, index)
            });
            let _ = sender.send(JobResult::Inventory(result));
            ctx.request_repaint();
        });
    }

    pub(crate) fn update_hidden(&mut self, ctx: &egui::Context) {
        self.poll(ctx);
        self.start_next(ctx);
        if self.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else if let Some(deadline) = self.guide.as_ref().and_then(|guide| guide.next_check) {
            let wait = deadline.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                self.check_removal(ctx);
            } else {
                ctx.request_repaint_after(wait);
            }
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.job else {
            return;
        };
        let result = match job.receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                let kind = job.kind;
                self.job = None;
                let message =
                    "The background operation ended before reporting its result.".to_owned();
                match kind {
                    JobKind::Inventory => self.error = Some(message),
                    JobKind::Uninstall => {
                        if let Some(guide) = &mut self.guide {
                            guide.record_result(ResultKind::Unconfirmed, message);
                            if !guide.is_active() {
                                self.finish_uninstall(ctx);
                            }
                        }
                    }
                    JobKind::CheckRemoval => self.record_check(Err(message), ctx),
                }
                ctx.request_repaint();
                return;
            }
        };
        self.job = None;
        match result {
            JobResult::Inventory(Ok((inventory, index))) => {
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
                if !self.selected.is_empty() {
                    self.selected = inventory
                        .apps
                        .iter()
                        .filter(|app| {
                            app.action == ActionKind::Uninstall && self.selected.contains(&app.id)
                        })
                        .map(|app| app.id.clone())
                        .collect();
                }
                self.index = index;
                self.inventory = Some(inventory);
                self.filter_apps();
            }
            JobResult::Inventory(Err(message)) => self.error = Some(message),
            JobResult::Uninstall(result) => self.record_uninstall(result, ctx),
            JobResult::CheckRemoval(result) => self.record_check(result, ctx),
        }
        ctx.request_repaint();
    }

    fn record_uninstall(&mut self, result: Result<Outcome, String>, ctx: &egui::Context) {
        if let Some(guide) = &mut self.guide {
            guide.record(result);
            if !guide.is_active() {
                self.finish_uninstall(ctx);
            }
        }
    }

    fn record_check(&mut self, result: Result<PendingStatus, String>, ctx: &egui::Context) {
        let Some(guide) = &mut self.guide else {
            return;
        };
        let Some(last) = guide.results.last_mut() else {
            return;
        };
        match &result {
            Ok(PendingStatus::Removed) => {
                last.kind = ResultKind::Removed;
                last.message = "The platform confirmed removal.".to_owned();
            }
            Ok(PendingStatus::Failed(message)) => {
                last.kind = ResultKind::Failed;
                last.message = message.clone();
            }
            _ => {}
        }
        if !guide.is_active() {
            self.refresh(ctx);
            return;
        }
        let previous_error = guide.check_error.take();
        match result {
            Ok(PendingStatus::Removed) => {
                if guide.stage == GuideStage::Paused && guide.next < guide.apps.len() {
                    guide.stage = GuideStage::Running;
                } else {
                    self.finish_uninstall(ctx);
                }
            }
            Ok(PendingStatus::Waiting) => {
                guide.next_check = Some(Instant::now() + REMOVAL_CHECK_INTERVAL)
            }
            Ok(PendingStatus::Failed(_)) => {
                if guide.stage == GuideStage::WaitingAfterStop {
                    self.finish_uninstall(ctx);
                }
            }
            Err(error) => {
                let retry = previous_error
                    .map_or(REMOVAL_CHECK_INTERVAL * 2, |(_, delay)| delay * 2)
                    .min(MAX_CHECK_RETRY_INTERVAL);
                guide.check_error = Some((error, retry));
                guide.next_check = Some(Instant::now() + retry);
            }
        }
    }

    fn check_removal(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            return;
        }
        let Some(guide) = &mut self.guide else {
            return;
        };
        let Some(last) = guide.results.last().filter(|last| {
            matches!(
                guide.stage,
                GuideStage::Paused | GuideStage::WaitingAfterStop
            ) && last.kind == ResultKind::Launched
        }) else {
            return;
        };
        let app = last.app.clone();
        let operation = guide.operation.clone();
        guide.next_check = None;
        let (sender, receiver) = mpsc::channel();
        self.job = Some(Job {
            receiver,
            kind: JobKind::CheckRemoval,
        });
        let backend = self.backend.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(JobResult::CheckRemoval(
                backend.check_pending(&app, operation.as_deref()),
            ));
            ctx.request_repaint();
        });
    }

    fn filter_apps(&mut self) {
        self.visible.clear();
        let Some(inventory) = &self.inventory else {
            return;
        };
        let query = self.query.to_lowercase();
        let order = if self.largest_first {
            &self.index.by_size
        } else {
            &self.index.by_name
        };
        self.visible.extend(order.iter().copied().filter(|&index| {
            let app = &inventory.apps[index];
            self.source
                .as_ref()
                .is_none_or(|source| source == &app.source)
                && self.scope.as_ref().is_none_or(|scope| scope == &app.scope)
                && (query.is_empty() || self.index.search_text[index].contains(&query))
        }));
    }

    fn prepare_review(&mut self) {
        let mut reviewed = HashSet::new();
        let apps: Vec<_> = self
            .inventory
            .as_ref()
            .into_iter()
            .flat_map(|inventory| &inventory.apps)
            .filter(|app| {
                app.action == ActionKind::Uninstall
                    && self.selected.contains(&app.id)
                    && reviewed.insert(app.id.as_str())
            })
            .cloned()
            .collect();
        if !apps.is_empty() {
            self.review = Some(apps);
        }
    }

    fn start_reviewed(&mut self, ctx: &egui::Context) {
        if self.job.is_some() || self.guide.as_ref().is_some_and(Guide::is_active) {
            return;
        }
        let Some(apps) = self.review.take() else {
            return;
        };
        if apps.is_empty() {
            return;
        }
        self.guide = Some(Guide::new(apps));
        self.start_next(ctx);
    }

    fn start_next(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            return;
        }
        let Some(guide) = &mut self.guide else {
            return;
        };
        if guide.stage != GuideStage::Running {
            return;
        }
        let Some(app) = guide.apps.get(guide.next).cloned() else {
            return;
        };
        let (sender, receiver) = mpsc::channel();
        self.job = Some(Job {
            receiver,
            kind: JobKind::Uninstall,
        });
        let backend = self.backend.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(JobResult::Uninstall(backend.uninstall(&app)));
            ctx.request_repaint();
        });
    }

    fn continue_uninstall(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            return;
        }
        if let Some(guide) = &mut self.guide
            && guide.can_continue()
        {
            guide.stage = GuideStage::Running;
            guide.next_check = None;
            self.start_next(ctx);
        }
    }

    fn stop_uninstall(&mut self, ctx: &egui::Context) {
        if self
            .job
            .as_ref()
            .is_some_and(|job| job.kind == JobKind::Uninstall)
        {
            if let Some(guide) = &mut self.guide {
                guide.stage = GuideStage::Stopping;
            }
        } else {
            self.finish_uninstall(ctx);
        }
    }

    fn finish_uninstall(&mut self, ctx: &egui::Context) {
        if let Some(guide) = &mut self.guide {
            guide.stage = GuideStage::Ended;
            guide.next_check = None;
            self.selected.clear();
            self.refresh(ctx);
        }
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
        let modal = egui::Modal::new(egui::Id::new("review_app_uninstalls")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 64.0).clamp(240.0, 620.0));
            ui.heading("Review uninstall");
            let count = apps.len();
            let noun = if count == 1 { "app" } else { "apps" };
            let known_size = apps
                .iter()
                .filter_map(|app| app.size_bytes)
                .fold(0_u64, u64::saturating_add);
            let unknown = apps.iter().filter(|app| app.size_bytes.is_none()).count();
            let mut size_summary =
                format!("{count} selected {noun} · {} reported size", format_bytes(known_size));
            if unknown > 0 {
                size_summary.push_str(&format!(" · {unknown} size unknown"));
            }
            ui.weak(size_summary);
            ui.label("SpaceWiz runs these uninstallers one at a time. Follow any system prompts. The queue pauses if a removal fails, is cancelled, or remains unconfirmed.");
            ui.add_space(8.0);
            egui::ScrollArea::vertical()
                .id_salt("apps_uninstall_review")
                .max_height((ctx.content_rect().height() - 250.0).clamp(100.0, 290.0))
                .show(ui, |ui| {
                    for app in apps {
                        egui::Frame::new()
                            .fill(PANEL)
                            .corner_radius(7)
                            .inner_margin(10)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.strong(&app.name);
                                ui.label(RichText::new(format!(
                                    "{} · {} · {}", app.source, app.scope, app.version
                                )).size(12.0).color(MUTED));
                                ui.label(&app.review);
                            });
                    }
                });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let start = ui
                    .add(egui::Button::new(RichText::new(format!("Uninstall {count} {noun}")).strong())
                        .fill(AMBER.gamma_multiply(0.20)))
                    .clicked();
                let cancel = ui.button("Back to selection").clicked();
                (start, cancel)
            })
            .inner
        });
        let (start, cancel) = modal.inner;
        if cancel || modal.should_close() {
            self.review = None;
        } else if start {
            self.start_reviewed(ctx);
        }
    }

    fn guide_panel(&mut self, ui: &mut egui::Ui) {
        let Some(guide) = &mut self.guide else {
            return;
        };
        let kind = self.job.as_ref().map(|job| job.kind);
        let mut stop = false;
        let mut advance = false;
        let mut check = false;
        let mut refresh = false;
        egui::Frame::new()
            .fill(SURFACE)
            .corner_radius(10)
            .inner_margin(16)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let title = match guide.stage {
                    GuideStage::Paused => "Uninstall paused",
                    GuideStage::WaitingAfterStop => "Queue stopped after the current app",
                    GuideStage::Ended => "Uninstall session results",
                    GuideStage::Running | GuideStage::Stopping => "Guided uninstall",
                };
                ui.label(RichText::new(title).size(20.0).strong());
                let removed = guide
                    .results
                    .iter()
                    .filter(|result| result.kind == ResultKind::Removed)
                    .count();
                ui.weak(format!(
                    "{} of {} attempted · {removed} removals confirmed",
                    guide.results.len(),
                    guide.apps.len()
                ));

                match guide.stage {
                    GuideStage::Running | GuideStage::Stopping => {
                        if let Some(app) = guide.apps.get(guide.next) {
                            ui.horizontal_wrapped(|ui| {
                                ui.spinner();
                                let action = if kind == Some(JobKind::Uninstall) {
                                    "Uninstalling"
                                } else {
                                    "Next"
                                };
                                ui.label(format!("{action} · {}", app.name));
                            });
                        }
                        if guide.stage == GuideStage::Stopping {
                            ui.colored_label(
                                AMBER,
                                "Stopping when the current uninstaller returns.",
                            );
                        } else {
                            ui.weak("Follow any prompts from the uninstaller.");
                            let label = if kind == Some(JobKind::Uninstall) {
                                "Stop after this app"
                            } else {
                                "Stop queue"
                            };
                            stop = ui.button(label).clicked();
                        }
                    }
                    GuideStage::Paused | GuideStage::WaitingAfterStop => {
                        let has_next =
                            guide.stage == GuideStage::Paused && guide.next < guide.apps.len();
                        if guide.external_pending() {
                            ui.colored_label(
                                AMBER,
                                "Removal is unconfirmed. Finish or close any open uninstaller.",
                            );
                            if has_next {
                                ui.checkbox(
                                    &mut guide.external_closed,
                                    "I’ve finished or closed the uninstaller",
                                );
                            }
                        }
                        if has_next {
                            ui.weak(format!("Next · {}", guide.apps[guide.next].name));
                        }
                        if let Some((message, delay)) = &guide.check_error {
                            ui.colored_label(AMBER, format!("Could not check removal. {message}"));
                            if kind.is_none() {
                                ui.weak(format!(
                                    "Retrying automatically in {} seconds or less.",
                                    delay.as_secs()
                                ));
                            }
                        }
                        let launched = guide
                            .results
                            .last()
                            .is_some_and(|last| last.kind == ResultKind::Launched);
                        ui.horizontal_wrapped(|ui| {
                            if kind == Some(JobKind::CheckRemoval) {
                                ui.spinner();
                                ui.weak("Checking removal…");
                            } else if launched {
                                check = ui.button("Check removal").clicked();
                            }
                            if has_next {
                                advance = ui
                                    .add_enabled(
                                        kind.is_none() && guide.can_continue(),
                                        egui::Button::new("Continue"),
                                    )
                                    .clicked();
                            }
                            stop = ui.button("End session").clicked();
                        });
                    }
                    GuideStage::Ended => {
                        refresh = ui
                            .add_enabled(
                                kind.is_none(),
                                egui::Button::new("Refresh installed apps"),
                            )
                            .clicked();
                    }
                }

                if !guide.results.is_empty() {
                    let max_height = (ui.ctx().content_rect().height() * 0.22).clamp(90.0, 180.0);
                    egui::ScrollArea::vertical()
                        .id_salt("app_results")
                        .max_height(max_height)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for result in &guide.results {
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.strong(&result.app.name);
                                    let color = if result.kind == ResultKind::Removed {
                                        ACCENT
                                    } else {
                                        AMBER
                                    };
                                    ui.colored_label(color, result_label(result.kind));
                                });
                                ui.weak(&result.message);
                            }
                        });
                }
            });
        ui.add_space(14.0);
        if stop {
            self.stop_uninstall(ui.ctx());
        } else if advance {
            self.continue_uninstall(ui.ctx());
        } else if check {
            self.check_removal(ui.ctx());
        } else if refresh {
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
            ui.add_enabled_ui(app.action == ActionKind::Uninstall, |ui| {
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
            ui.is_enabled() && app.action == ActionKind::Uninstall,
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
    if app.action != ActionKind::Uninstall {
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
            row_action_label(app.action),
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
    if action == ActionKind::Uninstall {
        "Uninstall"
    } else {
        "Unavailable"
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

fn result_label(kind: ResultKind) -> &'static str {
    match kind {
        ResultKind::Removed => "Removal confirmed",
        ResultKind::Launched | ResultKind::Unconfirmed => "Removal unconfirmed",
        ResultKind::Cancelled => "Cancelled",
        ResultKind::Failed => "Action failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeBackend {
        apps: Vec<InstalledApp>,
        calls: Mutex<Vec<String>>,
        outcomes: Mutex<VecDeque<Result<Outcome, String>>>,
        checks: Mutex<Vec<String>>,
        confirmations: Mutex<VecDeque<Result<PendingStatus, String>>>,
        operations: Mutex<Vec<Option<String>>>,
        removed: Mutex<HashSet<String>>,
        inventories: AtomicUsize,
    }

    impl Backend for FakeBackend {
        fn inventory(&self) -> Result<Inventory, String> {
            self.inventories.fetch_add(1, Ordering::Relaxed);
            let removed = self.removed.lock().unwrap();
            Ok(Inventory {
                apps: self
                    .apps
                    .iter()
                    .filter(|app| !removed.contains(&app.id))
                    .cloned()
                    .collect(),
                ..Default::default()
            })
        }

        fn uninstall(&self, app: &InstalledApp) -> Result<Outcome, String> {
            self.calls.lock().unwrap().push(app.id.clone());
            let outcome = self
                .outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err("No fake outcome configured".to_owned()));
            if matches!(outcome, Ok(Outcome::Removed(_))) {
                self.removed.lock().unwrap().insert(app.id.clone());
            }
            outcome
        }

        fn check_pending(
            &self,
            app: &InstalledApp,
            operation: Option<&str>,
        ) -> Result<PendingStatus, String> {
            self.checks.lock().unwrap().push(app.id.clone());
            self.operations
                .lock()
                .unwrap()
                .push(operation.map(str::to_owned));
            let result = self
                .confirmations
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(PendingStatus::Waiting));
            if result == Ok(PendingStatus::Removed) {
                self.removed.lock().unwrap().insert(app.id.clone());
            }
            result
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
                app("b", ActionKind::Uninstall),
                app("c", ActionKind::Unavailable),
            ],
            calls: Mutex::new(Vec::new()),
            outcomes: Mutex::new(outcomes.into()),
            checks: Mutex::new(Vec::new()),
            confirmations: Mutex::new(VecDeque::new()),
            operations: Mutex::new(Vec::new()),
            removed: Mutex::new(HashSet::new()),
            inventories: AtomicUsize::new(0),
        });
        let mut ui = InstalledAppsUi {
            backend: backend.clone(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        ui.refresh(&ctx);
        wait(&mut ui, &ctx);
        (ui, backend, ctx)
    }

    fn wait(ui: &mut InstalledAppsUi, ctx: &egui::Context) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while ui.job.is_some() && Instant::now() < deadline {
            ui.update_hidden(ctx);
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
    fn one_review_authorizes_the_exact_apps_and_refreshes_after_all_confirmed() {
        let (mut ui, backend, ctx) = fixture(vec![
            Ok(Outcome::Removed("Removed App a.".to_owned())),
            Ok(Outcome::Removed("Removed App b.".to_owned())),
        ]);
        ui.selected
            .extend(["a".to_owned(), "b".to_owned(), "c".to_owned()]);
        ui.prepare_review();
        ui.selected.clear();
        let draw = |ui: &mut InstalledAppsUi, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(790.0, 540.0),
                    )),
                    events,
                    ..Default::default()
                },
                |root| ui.show(root),
            )
        };
        draw(&mut ui, Vec::new());
        let output = draw(&mut ui, Vec::new());
        let visible = |text: &str| {
            output.shapes.iter().find_map(|shape| {
                let egui::epaint::Shape::Text(label) = &shape.shape else {
                    return None;
                };
                let center = label.pos + label.galley.rect.center().to_vec2();
                (label.galley.text() == text && shape.clip_rect.contains(center)).then_some(center)
            })
        };
        assert!(visible("App a").is_some());
        assert!(visible("App b").is_some());
        assert!(backend.calls.lock().unwrap().is_empty());
        let button = visible("Uninstall 2 apps").unwrap();
        for pressed in [true, false] {
            draw(
                &mut ui,
                vec![
                    egui::Event::PointerMoved(button),
                    egui::Event::PointerButton {
                        pos: button,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        wait(&mut ui, &ctx);
        assert_eq!(*backend.calls.lock().unwrap(), ["a", "b"]);
        let guide = ui.guide.as_ref().unwrap();
        assert!(!guide.is_active());
        assert_eq!(guide.results.len(), 2);
        assert!(
            guide
                .results
                .iter()
                .all(|result| result.kind == ResultKind::Removed)
        );
        assert_eq!(backend.inventories.load(Ordering::Relaxed), 2);
        assert_eq!(ui.inventory.as_ref().unwrap().apps[0].id, "c");
        ui.start_reviewed(&ctx);
        assert!(ui.job.is_none());
        assert_eq!(*backend.calls.lock().unwrap(), ["a", "b"]);
    }

    #[test]
    fn targeted_checks_pause_until_external_removal_is_confirmed() {
        let (mut ui, backend, ctx) = fixture(vec![
            Ok(Outcome::launched("Vendor uninstaller opened.".to_owned())),
            Ok(Outcome::Removed("Removed App b.".to_owned())),
        ]);
        backend.confirmations.lock().unwrap().extend([
            Ok(PendingStatus::Waiting),
            Err("Registration query failed.".to_owned()),
            Ok(PendingStatus::Removed),
        ]);
        ui.selected.extend(["a".to_owned(), "b".to_owned()]);
        ui.prepare_review();
        ui.start_reviewed(&ctx);
        wait(&mut ui, &ctx);
        let guide = ui.guide.as_ref().unwrap();
        assert_eq!(guide.results[0].kind, ResultKind::Launched);
        assert!(!guide.can_continue());
        ui.continue_uninstall(&ctx);

        ui.guide.as_mut().unwrap().next_check = Some(Instant::now());
        ui.update_hidden(&ctx);
        wait(&mut ui, &ctx);
        assert_eq!(*backend.checks.lock().unwrap(), ["a"]);
        assert_eq!(*backend.calls.lock().unwrap(), ["a"]);
        assert!(ui.guide.as_ref().unwrap().next_check.is_some());

        ui.guide.as_mut().unwrap().next_check = Some(Instant::now());
        ui.update_hidden(&ctx);
        wait(&mut ui, &ctx);
        let guide = ui.guide.as_ref().unwrap();
        assert_eq!(
            guide
                .check_error
                .as_ref()
                .map(|(message, delay)| (message.as_str(), *delay)),
            Some(("Registration query failed.", REMOVAL_CHECK_INTERVAL * 2))
        );
        assert!(guide.next_check.is_some());
        assert_eq!(*backend.calls.lock().unwrap(), ["a"]);

        ui.guide.as_mut().unwrap().next_check = Some(Instant::now());
        ui.update_hidden(&ctx);
        wait(&mut ui, &ctx);
        assert_eq!(*backend.checks.lock().unwrap(), ["a", "a", "a"]);
        assert_eq!(*backend.calls.lock().unwrap(), ["a", "b"]);
        let guide = ui.guide.as_ref().unwrap();
        assert!(
            guide
                .results
                .iter()
                .all(|result| result.kind == ResultKind::Removed)
        );
        assert!(!guide.is_active());
    }

    #[test]
    fn repeated_check_errors_back_off_and_end_cancels_the_retry() {
        let (mut ui, backend, ctx) = fixture(vec![Ok(Outcome::launched("Opened.".into()))]);
        ui.selected.extend(["a".into(), "b".into()]);
        ui.prepare_review();
        ui.start_reviewed(&ctx);
        wait(&mut ui, &ctx);
        for seconds in [6, 12, 24, 48, 60, 60] {
            backend
                .confirmations
                .lock()
                .unwrap()
                .push_back(Err("Unavailable.".into()));
            ui.check_removal(&ctx);
            wait(&mut ui, &ctx);
            let guide = ui.guide.as_ref().unwrap();
            assert_eq!(
                guide.check_error.as_ref().unwrap().1,
                Duration::from_secs(seconds)
            );
            assert!(guide.next_check.is_some());
            assert!(!guide.can_continue());
        }
        ui.stop_uninstall(&ctx);
        wait(&mut ui, &ctx);
        assert!(ui.guide.as_ref().unwrap().next_check.is_none());
        assert!(!ui.guide.as_ref().unwrap().is_active());
        assert_eq!(*backend.calls.lock().unwrap(), ["a"]);
    }

    #[test]
    fn unconfirmed_external_action_can_be_acknowledged_and_continued() {
        let (mut ui, backend, ctx) = fixture(vec![
            Ok(Outcome::launched("Vendor uninstaller opened.".to_owned())),
            Ok(Outcome::Removed("Removed App b.".to_owned())),
        ]);
        ui.selected.extend(["a".to_owned(), "b".to_owned()]);
        ui.prepare_review();
        ui.start_reviewed(&ctx);
        wait(&mut ui, &ctx);
        ui.continue_uninstall(&ctx);
        assert!(ui.job.is_none());
        ui.guide.as_mut().unwrap().external_closed = true;
        ui.continue_uninstall(&ctx);
        wait(&mut ui, &ctx);
        assert_eq!(*backend.calls.lock().unwrap(), ["a", "b"]);
        let guide = ui.guide.as_ref().unwrap();
        assert_eq!(guide.results[0].kind, ResultKind::Launched);
        assert_eq!(guide.results[1].kind, ResultKind::Removed);
        assert!(!guide.is_active());
    }

    #[test]
    fn cancellation_and_failure_pause_until_the_user_continues_or_ends() {
        let (mut ui, backend, ctx) = fixture(vec![
            Ok(Outcome::Cancelled(
                "User cancelled the uninstaller.".to_owned(),
            )),
            Err("Action failed.".to_owned()),
        ]);
        ui.selected.extend(["a".to_owned(), "b".to_owned()]);
        ui.prepare_review();
        ui.start_reviewed(&ctx);
        wait(&mut ui, &ctx);
        assert_eq!(
            ui.guide.as_ref().unwrap().results[0].kind,
            ResultKind::Cancelled
        );
        assert_eq!(*backend.calls.lock().unwrap(), ["a"]);
        ui.continue_uninstall(&ctx);
        wait(&mut ui, &ctx);
        let guide = ui.guide.as_ref().unwrap();
        assert_eq!(guide.results[1].kind, ResultKind::Failed);
        assert!(guide.is_active());
        assert_eq!(backend.inventories.load(Ordering::Relaxed), 1);
        ui.stop_uninstall(&ctx);
        wait(&mut ui, &ctx);
        assert!(!ui.guide.as_ref().unwrap().is_active());
        assert_eq!(backend.inventories.load(Ordering::Relaxed), 2);
        assert_eq!(ui.inventory.as_ref().unwrap().apps.len(), 3);
    }

    #[test]
    fn stop_while_visible_prevents_hidden_progression_and_allows_new_review() {
        let (mut ui, backend, ctx) = fixture(vec![
            Ok(Outcome::Removed("Removed App a.".to_owned())),
            Ok(Outcome::Removed("Removed App b.".to_owned())),
        ]);
        ui.selected.extend(["a".to_owned(), "b".to_owned()]);
        ui.prepare_review();
        ui.start_reviewed(&ctx);
        ui.stop_uninstall(&ctx);
        wait(&mut ui, &ctx);
        assert!(!ui.guide.as_ref().unwrap().is_active());
        assert_eq!(*backend.calls.lock().unwrap(), ["a"]);
        ui.selected.insert("b".to_owned());
        ui.prepare_review();
        ui.start_reviewed(&ctx);
        wait(&mut ui, &ctx);
        assert_eq!(*backend.calls.lock().unwrap(), ["a", "b"]);
        assert_eq!(ui.guide.as_ref().unwrap().results.len(), 1);
    }

    #[test]
    fn stopping_after_external_launch_tracks_only_that_operation_until_it_ends() {
        for final_status in [
            PendingStatus::Removed,
            PendingStatus::Failed("Provider cancelled change.".into()),
        ] {
            let failed = matches!(final_status, PendingStatus::Failed(_));
            let (mut ui, backend, ctx) = fixture(vec![Ok(Outcome::Launched {
                message: "Opened.".into(),
                operation: Some("reviewed change".into()),
            })]);
            ui.selected.extend(["a".into(), "b".into()]);
            ui.prepare_review();
            ui.start_reviewed(&ctx);
            ui.stop_uninstall(&ctx);
            wait(&mut ui, &ctx);
            let guide = ui.guide.as_ref().unwrap();
            assert!(guide.stage == GuideStage::WaitingAfterStop);
            assert!(!guide.can_continue());
            assert!(guide.next_check.is_some());
            backend
                .confirmations
                .lock()
                .unwrap()
                .push_back(Ok(final_status));
            ui.check_removal(&ctx);
            wait(&mut ui, &ctx);
            assert_eq!(
                *backend.operations.lock().unwrap(),
                [Some("reviewed change".into())]
            );
            let guide = ui.guide.as_ref().unwrap();
            assert!(!guide.is_active());
            if failed {
                assert_eq!(guide.results[0].kind, ResultKind::Failed);
                assert_eq!(guide.results[0].message, "Provider cancelled change.");
            } else {
                assert_eq!(guide.results[0].kind, ResultKind::Removed);
            }
            assert_eq!(*backend.calls.lock().unwrap(), ["a"]);
        }
    }

    #[test]
    fn ending_during_check_cannot_launch_another_app() {
        let (mut ui, backend, ctx) = fixture(vec![Ok(Outcome::launched(
            "Vendor uninstaller opened.".to_owned(),
        ))]);
        backend
            .confirmations
            .lock()
            .unwrap()
            .push_back(Ok(PendingStatus::Removed));
        ui.selected.extend(["a".to_owned(), "b".to_owned()]);
        ui.prepare_review();
        ui.start_reviewed(&ctx);
        wait(&mut ui, &ctx);
        ui.check_removal(&ctx);
        ui.stop_uninstall(&ctx);
        wait(&mut ui, &ctx);
        assert!(!ui.guide.as_ref().unwrap().is_active());
        assert_eq!(*backend.calls.lock().unwrap(), ["a"]);
        assert_eq!(backend.inventories.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn lost_background_result_stays_unconfirmed_before_any_next_action() {
        let (mut ui, backend, ctx) = fixture(Vec::new());
        ui.guide = Some(Guide::new(vec![
            app("a", ActionKind::Uninstall),
            app("b", ActionKind::Uninstall),
        ]));
        let (sender, receiver) = mpsc::channel::<JobResult>();
        drop(sender);
        ui.job = Some(Job {
            receiver,
            kind: JobKind::Uninstall,
        });
        ui.update_hidden(&ctx);
        let guide = ui.guide.as_ref().unwrap();
        assert_eq!(guide.results[0].kind, ResultKind::Unconfirmed);
        assert!(!guide.can_continue());
        assert!(guide.next_check.is_none());
        assert!(backend.calls.lock().unwrap().is_empty());
        assert!(backend.checks.lock().unwrap().is_empty());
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
        page.index = AppIndex::new(apps);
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
        for (id, expected) in [("a", "Uninstall"), ("b", "Uninstall"), ("c", "Unavailable")] {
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
            page.index = AppIndex::new(&page.inventory.as_ref().unwrap().apps);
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
        let (mut page, _, ctx) = fixture(Vec::new());
        assert_eq!(page.sources.len(), 1);
        assert_eq!(page.scopes, ["Current user"]);
        let mut inventory = page.inventory.take().unwrap();
        inventory.apps[0].source = "Zeta".to_owned();
        inventory.apps[1].source = "Alpha".to_owned();
        inventory.apps[2].source = "Alpha".to_owned();
        inventory.apps[0].scope = "System".to_owned();
        inventory.apps[1].scope.clear();
        page.selected
            .extend(["a".into(), "c".into(), "gone".into()]);
        inventory.apps[0].name = "Éditor".into();
        inventory.apps[1].name = "ÉDITOR".into();
        inventory.apps[0].publisher = "Company".into();
        inventory.apps[1].publisher = "Company".into();
        inventory.apps.swap(0, 1);
        let (sender, receiver) = mpsc::channel();
        let index = AppIndex::new(&inventory.apps);
        sender
            .send(JobResult::Inventory(Ok((inventory, index))))
            .unwrap();
        page.job = Some(Job {
            receiver,
            kind: JobKind::Inventory,
        });
        page.poll(&ctx);
        assert_eq!(page.sources, ["Alpha", "Zeta"]);
        assert_eq!(page.scopes, ["Current user", "System"]);
        assert_eq!(page.selected, HashSet::from(["a".into()]));
        page.query = "ÉDITOR comp".into();
        for largest_first in [false, true] {
            page.largest_first = largest_first;
            page.filter_apps();
            let apps = &page.inventory.as_ref().unwrap().apps;
            assert_eq!(
                page.visible
                    .iter()
                    .map(|&i| apps[i].id.as_str())
                    .collect::<Vec<_>>(),
                ["a", "b"]
            );
        }
    }
}
