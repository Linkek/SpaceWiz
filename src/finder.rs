use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, mpsc};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};

use crate::icons;
use crate::scanner::{NodeKind, ScanTree};

const LIMIT: usize = 80;

struct Hit {
    id: usize,
    name: String,
    location: String,
    kind: NodeKind,
}

#[derive(Default)]
struct Matches {
    rows: Vec<Hit>,
    total: usize,
}

// Keep the best matches without sorting a disk-sized result list. ASCII names
// take the allocation-free path; native Unicode names use Unicode lowercasing.
pub(crate) fn rank(name: &str, query: &str) -> Option<usize> {
    if name.is_ascii() && query.is_ascii() {
        let name = name.as_bytes();
        let query = query.as_bytes();
        return if name.eq_ignore_ascii_case(query) {
            Some(0)
        } else if name
            .get(..query.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(query))
        {
            Some(1)
        } else if name
            .windows(query.len())
            .any(|p| p.eq_ignore_ascii_case(query))
        {
            Some(2)
        } else {
            None
        };
    }
    let folded = name.to_lowercase();
    if folded == query {
        Some(0)
    } else if folded.starts_with(query) {
        Some(1)
    } else {
        folded.contains(query).then_some(2)
    }
}

fn search(tree: &RwLock<ScanTree>, term: &str, stop: &AtomicBool) -> Option<Matches> {
    let query = term.trim().to_lowercase();
    if query.is_empty() {
        return Some(Matches::default());
    }
    let mut ranked = [Vec::new(), Vec::new(), Vec::new()];
    let mut total = 0;
    let length = tree.read().ok()?.nodes.len();
    for start in (0..length).step_by(2048) {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let batch = tree.read().ok()?;
        for (index, node) in batch
            .nodes
            .get(start..(start + 2048).min(length))?
            .iter()
            .enumerate()
        {
            if batch.contains(start + index)
                && let Some(priority) = rank(&node.name.to_string_lossy(), &query)
            {
                total += 1;
                if ranked[priority].len() < LIMIT {
                    ranked[priority].push(start + index);
                }
            }
        }
    }
    let tree = tree.read().ok()?;
    let rows = ranked
        .into_iter()
        .flatten()
        .filter(|&id| tree.contains(id))
        .take(LIMIT)
        .map(|id| {
            let node = &tree.nodes[id];
            let path = tree.path(id);
            let relative = path.strip_prefix(&tree.root).ok().and_then(|p| p.parent());
            let location = relative
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_string_lossy())
                .unwrap_or(Cow::Borrowed("Scan root"));
            Hit {
                id,
                kind: node.kind,
                name: node.name.to_string_lossy().into_owned(),
                location: location.into_owned(),
            }
        })
        .collect();
    Some(Matches { rows, total })
}

struct Job {
    stop: Arc<AtomicBool>,
    result: mpsc::Receiver<Matches>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct Finder {
    open: bool,
    focus: bool,
    term: String,
    due: Option<Instant>,
    job: Option<Job>,
    matches: Matches,
    current: usize,
    pending_scan: bool,
}

impl Finder {
    pub fn scan_changed(&mut self) {
        self.schedule();
    }

    pub fn open(&mut self) {
        self.open = true;
        self.focus = true;
    }
    pub fn is_open(&self) -> bool {
        self.open
    }

    fn schedule(&mut self) {
        self.job = None;
        self.current = 0;
        self.matches = Matches::default();
        self.due =
            (!self.term.trim().is_empty()).then(|| Instant::now() + Duration::from_millis(100));
    }

    fn update(&mut self, ctx: &egui::Context, tree: &Arc<RwLock<ScanTree>>, finished: bool) {
        if finished && self.pending_scan {
            self.pending_scan = false;
            self.schedule();
        }
        if let Some(due) = self.due {
            let delay = due.saturating_duration_since(Instant::now());
            if delay.is_zero() {
                let stop = Arc::new(AtomicBool::new(false));
                let flag = Arc::clone(&stop);
                let tree = Arc::clone(tree);
                let term = self.term.clone();
                let ctx = ctx.clone();
                let (send, result) = mpsc::channel();
                std::thread::spawn(move || {
                    if let Some(found) = search(&tree, &term, &flag) {
                        let _ = send.send(found);
                        ctx.request_repaint();
                    }
                });
                self.job = Some(Job { stop, result });
                self.due = None;
                self.pending_scan = !finished;
            } else {
                ctx.request_repaint_after(delay);
            }
        }
        if let Some(job) = &self.job {
            match job.result.try_recv() {
                Ok(found) => {
                    self.matches = found;
                    self.job = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.job = None,
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        tree: &Arc<RwLock<ScanTree>>,
        finished: bool,
    ) -> Option<usize> {
        if !self.open {
            return None;
        }
        self.update(ctx, tree, finished);
        let mut chosen = None;
        let mut close = false;
        let frame = egui::Frame::popup(&ctx.global_style())
            .inner_margin(18)
            .corner_radius(12);
        let modal = egui::Modal::new(egui::Id::new("disk_finder"))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() - 64.0).clamp(240.0, 620.0));
                ui.horizontal(|ui| {
                    icons::ui(
                        ui,
                        icons::Icon::Search,
                        22.0,
                        ui.visuals().selection.stroke.color,
                    );
                    ui.label(RichText::new("Find in scan").strong().size(22.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close = icons::button(ui, icons::Icon::Close, "Close search").clicked();
                    });
                });
                let field = ui.add(
                    crate::app::control_text_edit(ui, &mut self.term)
                        .desired_width(f32::INFINITY)
                        .hint_text("File or folder name…"),
                );
                if self.focus {
                    field.request_focus();
                    self.focus = false;
                }
                if field.changed() {
                    self.schedule();
                    ctx.request_repaint();
                }
                if self.term.trim().is_empty() {
                    ui.weak("Search every folder in this scan.");
                    return;
                }
                if self.due.is_some() || self.job.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.weak("Searching…");
                    });
                    return;
                }
                let count = self.matches.total;
                let label = match count {
                    0 => "No matches".to_owned(),
                    1 => "1 match".to_owned(),
                    n if n > LIMIT => format!("Showing {LIMIT} of {n} matches"),
                    n => format!("{n} matches"),
                };
                let summary = if finished {
                    label
                } else {
                    format!("{label} · Scan in progress")
                };
                ui.horizontal(|ui| {
                    ui.weak(summary);
                    if count > 0 {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new("↑ ↓ to choose   ·   Enter to open")
                                    .weak()
                                    .small(),
                            );
                        });
                    }
                });
                let previous = self.current;
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)) {
                    self.current =
                        (self.current + 1).min(self.matches.rows.len().saturating_sub(1));
                }
                if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)) {
                    self.current = self.current.saturating_sub(1);
                }
                if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                    chosen = self.matches.rows.get(self.current).map(|hit| hit.id);
                }
                egui::ScrollArea::vertical()
                    .id_salt("finder_hits")
                    .max_height((ctx.content_rect().height() - 225.0).clamp(120.0, 390.0))
                    .show(ui, |ui| {
                        for (index, hit) in self.matches.rows.iter().enumerate() {
                            let inner = egui::Frame::new()
                                .inner_margin(egui::Margin::symmetric(10, 5))
                                .fill(if self.current == index {
                                    ui.visuals().widgets.inactive.bg_fill
                                } else {
                                    egui::Color32::TRANSPARENT
                                })
                                .corner_radius(6)
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        icons::ui(
                                            ui,
                                            icons::for_entry(&hit.name, hit.kind),
                                            18.0,
                                            ui.visuals().text_color(),
                                        );
                                        ui.vertical(|ui| {
                                            ui.set_width(ui.available_width());
                                            ui.add(
                                                egui::Label::new(RichText::new(&hit.name).strong())
                                                    .truncate(),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&hit.location).weak().small(),
                                                )
                                                .truncate(),
                                            );
                                        });
                                    });
                                });
                            let row = inner
                                .response
                                .interact(egui::Sense::click())
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            row.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    true,
                                    format!("Go to {} in {}", hit.name, hit.location),
                                )
                            });
                            if row.hovered() {
                                ui.painter().rect_stroke(
                                    row.rect,
                                    6,
                                    ui.visuals().widgets.hovered.bg_stroke,
                                    egui::StrokeKind::Inside,
                                );
                            }
                            if previous != self.current && self.current == index {
                                row.scroll_to_me(None);
                            }
                            if row.clicked() {
                                chosen = Some(hit.id);
                            }
                        }
                    });
            });
        if chosen.is_some() || close || modal.should_close() {
            *self = Self::default();
        }
        chosen
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::Node;
    #[test]
    fn a_late_exact_match_survives_the_visible_result_limit() {
        let mut nodes: Vec<_> = (0..LIMIT + 3)
            .map(|id| Node {
                name: format!("partial-match-{id}").into(),
                parent: (id != 0).then_some(0),
                children: Vec::new(),
                kind: NodeKind::File,
                bytes: 0,
                files: 1,
            })
            .collect();
        let last = nodes.len() - 1;
        nodes[last].name = "MATCH".into();
        let tree = RwLock::new(ScanTree {
            root: "root".into(),
            nodes,
            errors: Vec::new(),
            wide_folders: Default::default(),
            reclassifications: Default::default(),
        });
        let hits = search(&tree, "match", &AtomicBool::new(false)).unwrap();
        assert_eq!(hits.rows[0].id, last);
        assert_eq!(hits.total, LIMIT + 3);
        assert_eq!(hits.rows.len(), LIMIT);
        assert!(search(&tree, "match", &AtomicBool::new(true)).is_none());
        assert_eq!(rank("Überblick.txt", "über"), Some(1));
    }
}
