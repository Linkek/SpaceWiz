//! A live view of one completed desktop scan. Notification paths identify
//! directories to reconcile; they are never trusted for filesystem access.

mod reconcile;

use super::{ScanHandle, ScanOptions, Shared};
use notify::event::{MetadataKind, ModifyKind};
use notify::{Config, Event, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[cfg(unix)]
type RootIdentity = (u64, u64, Option<std::time::SystemTime>);
#[cfg(not(unix))]
type RootIdentity = ();

const DEBOUNCE: Duration = Duration::from_millis(180);
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const EVENT_LIMIT: usize = 512;
const COMPACTION_MINIMUM: usize = 8_192;
const OPTIONS: ScanOptions = ScanOptions {
    threads: 0,
    stay_on_filesystem: true,
};

#[derive(Clone, Debug)]
pub enum WatchStatus {
    Starting,
    Watching,
    Polling(String),
    Refreshing,
    Issue(String),
}

enum Signal {
    Change(notify::Result<Event>),
    Wake,
}

#[derive(Default)]
struct Control {
    stopped: AtomicBool,
    refresh: AtomicBool,
    overflow: AtomicBool,
    revision: AtomicU64,
    snapshot_pending: AtomicBool,
    #[cfg(test)]
    reconciliations: AtomicU64,
}

pub struct WatchHandle {
    control: Arc<Control>,
    wake: mpsc::SyncSender<Signal>,
    status: mpsc::Receiver<WatchStatus>,
    snapshots: mpsc::Receiver<ScanSnapshot>,
}

pub struct ScanSnapshot {
    pub scan: ScanHandle,
    old_ids: Vec<usize>,
}

impl ScanSnapshot {
    pub fn updated_id(&self, id: usize) -> Option<usize> {
        self.old_ids.get(id).copied().filter(|&id| id != usize::MAX)
    }
}

impl WatchHandle {
    pub fn start(
        root: PathBuf,
        polling_reason: impl FnOnce(&Path) -> Option<String> + Send + 'static,
        repaint: impl Fn() + Send + 'static,
    ) -> (ScanHandle, Self) {
        Self::start_with_settings(
            root,
            polling_reason,
            repaint,
            POLL_INTERVAL,
            COMPACTION_MINIMUM,
        )
    }

    fn start_with_settings(
        root: PathBuf,
        polling_reason: impl FnOnce(&Path) -> Option<String> + Send + 'static,
        repaint: impl Fn() + Send + 'static,
        interval: Duration,
        compact_after: usize,
    ) -> (ScanHandle, Self) {
        let control = Arc::new(Control::default());
        let (wake, signals) = mpsc::sync_channel(EVENT_LIMIT);
        let (state, status) = mpsc::channel();
        let (replace, snapshots) = mpsc::channel();
        let (send_setup, setup) = mpsc::sync_channel(1);
        let event_sender = wake.clone();
        let event_control = Arc::clone(&control);
        let scan = ScanHandle::start_after(root, OPTIONS, move |root| {
            if event_control.stopped.load(Ordering::Relaxed) {
                return;
            }
            let (watch_root, identity, watcher) = match polling_reason(root) {
                Some(reason) => (root.to_owned(), None, Err(reason)),
                None => {
                    let watch_root = watch_path(root);
                    let identity = root_identity(&watch_root);
                    let watcher = start_watcher(&watch_root, &event_sender, &event_control);
                    (watch_root, identity, watcher)
                }
            };
            let _ = send_setup.send((root.to_owned(), watch_root, identity, watcher));
        });
        let worker_control = Arc::clone(&control);
        let worker_sender = wake.clone();
        let shared = Arc::clone(&scan.shared);
        if std::thread::Builder::new()
            .name("spacewiz-live-scan".to_owned())
            .spawn(move || {
                if let Ok((root, watch_root, root_identity, watcher)) = setup.recv() {
                    let worker = Worker {
                        root,
                        watch_root,
                        root_identity,
                        events: signals,
                        wake: worker_sender,
                        control: worker_control,
                        scan: shared,
                        replace,
                        publish: |next| {
                            let _ = state.send(next);
                            repaint();
                        },
                        interval,
                        compact_after,
                    };
                    worker.run(watcher);
                }
            })
            .is_err()
        {
            // A disconnected status channel is reported by the desktop.
            control.stopped.store(true, Ordering::Relaxed);
        }
        (
            scan,
            Self {
                control,
                wake,
                status,
                snapshots,
            },
        )
    }

    pub fn refresh(&self) {
        self.control.refresh.store(true, Ordering::Relaxed);
        let _ = self.wake.try_send(Signal::Wake);
    }

    pub fn status(&self) -> Result<Option<WatchStatus>, mpsc::TryRecvError> {
        match self.status.try_recv() {
            Ok(status) => Ok(Some(status)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn revision(&self) -> u64 {
        self.control.revision.load(Ordering::Acquire)
    }

    pub fn replacement(&self) -> Option<ScanSnapshot> {
        self.snapshots.try_recv().ok()
    }

    pub fn replacement_applied(&self) {
        self.control
            .snapshot_pending
            .store(false, Ordering::Release);
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.control.stopped.store(true, Ordering::Relaxed);
        let _ = self.wake.try_send(Signal::Wake);
    }
}

#[cfg(target_os = "macos")]
fn watch_path(root: &Path) -> PathBuf {
    // FSEvents returns canonical names, including /private in front of /tmp
    // and /var. Keep the final pathname so root replacement is still visible.
    root.parent()
        .and_then(|parent| Some(parent.canonicalize().ok()?.join(root.file_name()?)))
        .unwrap_or_else(|| root.to_owned())
}

#[cfg(not(target_os = "macos"))]
fn watch_path(root: &Path) -> PathBuf {
    root.to_owned()
}

#[cfg(unix)]
fn root_identity(path: &Path) -> Option<RootIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino(), metadata.created().ok()))
}

#[cfg(not(unix))]
fn root_identity(_: &Path) -> Option<RootIdentity> {
    None
}

fn start_watcher(
    root: &Path,
    sender: &mpsc::SyncSender<Signal>,
    control: &Arc<Control>,
) -> Result<RecommendedWatcher, String> {
    let sender = sender.clone();
    let control = Arc::clone(control);
    let event_root = root.to_owned();
    let mut watcher = RecommendedWatcher::new(
        move |event: notify::Result<Event>| {
            if let Ok(event) = &event {
                let descendant = event.paths.iter().any(|path| path.starts_with(&event_root));
                let relevant = if event.need_rescan() {
                    descendant
                        || event.paths.is_empty()
                        || event.paths.iter().any(|path| event_root.starts_with(path))
                } else {
                    descendant && !is_access_event(event.kind)
                };
                if !relevant {
                    return;
                }
            }
            if matches!(
                sender.try_send(Signal::Change(event)),
                Err(mpsc::TrySendError::Full(_))
            ) {
                control.overflow.store(true, Ordering::Relaxed);
            }
        },
        Config::default()
            .with_follow_symlinks(false)
            .with_event_kinds(EventKindMask::CORE),
    )
    .map_err(|error| error.to_string())?;
    // The parent detects root replacement, including a file or symlink used
    // as the scan root. Only a genuine directory receives a recursive watch.
    let directory = std::fs::symlink_metadata(root)
        .is_ok_and(|metadata| super::classify(&metadata) == super::NodeKind::Directory);
    if directory {
        watcher
            .watch(root, RecursiveMode::Recursive)
            .map_err(|error| error.to_string())?;
    }
    if let Some(parent) = root.parent() {
        watcher
            .watch(parent, RecursiveMode::NonRecursive)
            .map_err(|error| error.to_string())?;
    } else if !directory {
        return Err("The selected filesystem is unavailable.".to_owned());
    }
    Ok(watcher)
}

#[derive(Default)]
struct Changes {
    parents: BTreeSet<PathBuf>,
    replacements: BTreeSet<PathBuf>,
    full: bool,
    restart: bool,
    issue: Option<String>,
}

impl Changes {
    fn record(
        &mut self,
        root: &Path,
        watch_root: &Path,
        root_directory: bool,
        result: notify::Result<Event>,
    ) {
        let event = match result {
            Ok(event) => event,
            Err(error) => {
                self.issue = Some(error.to_string());
                self.full = true;
                return;
            }
        };
        if event.need_rescan() {
            self.full |= event.paths.is_empty()
                || event.paths.iter().any(|path| watch_root.starts_with(path));
            for path in event.paths {
                if let Ok(relative) = path.strip_prefix(watch_root)
                    && let Some(parent) = relative.parent()
                {
                    self.parents.insert(root.join(parent));
                    self.replacements.insert(root.join(relative));
                }
            }
            return;
        }
        if is_access_event(event.kind) {
            return;
        }
        let structure = matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        );
        for path in event.paths {
            let Ok(relative) = path.strip_prefix(watch_root) else {
                continue;
            };
            if relative.as_os_str().is_empty() {
                self.restart |= structure;
                self.full |= !root_directory;
            } else if let Some(parent) = relative.parent() {
                self.parents.insert(root.join(parent));
                if structure {
                    self.replacements.insert(root.join(relative));
                }
            }
        }
        if self.parents.len() > EVENT_LIMIT {
            self.full = true;
        }
    }
}

fn is_access_event(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime))
    )
}

struct Worker<F> {
    root: PathBuf,
    watch_root: PathBuf,
    root_identity: Option<RootIdentity>,
    events: mpsc::Receiver<Signal>,
    wake: mpsc::SyncSender<Signal>,
    control: Arc<Control>,
    scan: Arc<Shared>,
    replace: mpsc::Sender<ScanSnapshot>,
    publish: F,
    interval: Duration,
    compact_after: usize,
}

impl<F: Fn(WatchStatus)> Worker<F> {
    fn stopped(&self) -> bool {
        self.control.stopped.load(Ordering::Relaxed) || self.scan.cancel.load(Ordering::Relaxed)
    }

    fn run(mut self, mut watcher: Result<RecommendedWatcher, String>) {
        let wait = self.scan.finished.lock().unwrap_or_else(|e| e.into_inner());
        let completed = self
            .scan
            .completion
            .wait_while(wait, |finished| finished.is_none())
            .unwrap_or_else(|e| e.into_inner());
        let initial_elapsed = completed.unwrap_or_default();
        drop(completed);
        if self.stopped() {
            return;
        }
        let ready = |watcher: &Result<RecommendedWatcher, String>| match watcher {
            Ok(_) => WatchStatus::Watching,
            Err(reason) => WatchStatus::Polling(reason.clone()),
        };
        (self.publish)(ready(&watcher));
        let mut next_poll = Instant::now() + self.interval.max(initial_elapsed.saturating_mul(2));
        while !self.stopped() {
            let timeout = if watcher.is_ok() {
                self.interval
            } else {
                next_poll.saturating_duration_since(Instant::now())
            };
            let signal = self.events.recv_timeout(timeout).ok();
            if self.stopped() {
                break;
            }
            let mut changes = Changes::default();
            if let Some(Signal::Change(first)) = signal {
                let root_directory = self
                    .scan
                    .tree
                    .read()
                    .is_ok_and(|tree| tree.nodes[0].is_dir());
                changes.record(&self.root, &self.watch_root, root_directory, first);
                let deadline = Instant::now() + DEBOUNCE;
                for _ in 0..EVENT_LIMIT {
                    match self
                        .events
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    {
                        Ok(Signal::Change(event)) => {
                            changes.record(&self.root, &self.watch_root, root_directory, event);
                        }
                        Ok(Signal::Wake) => break,
                        Err(_) => break,
                    }
                }
            }
            changes.full |= (self.control.refresh.swap(false, Ordering::Relaxed)
                | self.control.overflow.swap(false, Ordering::Relaxed))
                || (watcher.is_err() && Instant::now() >= next_poll);
            if let Some(error) = changes.issue {
                watcher = Err(error);
            } else if changes.restart && watcher.is_ok() {
                let current = root_identity(&self.watch_root);
                let previous = std::mem::replace(&mut self.root_identity, current);
                // FSEvents can deliver a recent creation record for a watch
                // that already covers that exact directory.
                if !cfg!(unix) || current != previous {
                    drop(watcher);
                    watcher = start_watcher(&self.watch_root, &self.wake, &self.control);
                    changes.full = true;
                }
            }
            if self.stopped() {
                break;
            }
            if changes.full {
                (self.publish)(WatchStatus::Refreshing);
                let started = Instant::now();
                let result = reconcile::refresh(&self.scan, &self.root, || self.stopped());
                self.finish(result, ready(&watcher));
                next_poll = Instant::now() + self.interval.max(started.elapsed().saturating_mul(2));
            } else if !changes.parents.is_empty() {
                #[cfg(test)]
                self.control.reconciliations.fetch_add(1, Ordering::Relaxed);
                match reconcile::update(
                    &self.scan,
                    &self.root,
                    changes.parents,
                    changes.replacements,
                    || self.stopped(),
                ) {
                    Ok(true) => self.finish(Ok(true), ready(&watcher)),
                    Ok(false) => (),
                    Err(error) => {
                        watcher = Err(error.to_string());
                        // Earlier directories in the batch may already
                        // have reconciled before the failing directory.
                        self.finish(Ok(true), ready(&watcher));
                        next_poll = Instant::now();
                    }
                }
            }
        }
    }

    fn finish(&mut self, result: std::io::Result<bool>, status: WatchStatus) {
        if self.stopped() {
            return;
        }
        if matches!(result, Ok(true)) {
            self.control.revision.fetch_add(1, Ordering::Release);
            if !self.control.snapshot_pending.load(Ordering::Acquire)
                && let Some(replacement) =
                    reconcile::compact(&self.scan, self.compact_after, || self.stopped())
            {
                self.control.snapshot_pending.store(true, Ordering::Release);
                self.scan = Arc::clone(&replacement.scan.shared);
                let _ = self.replace.send(replacement);
            }
        }
        match result {
            Ok(_) => (self.publish)(status),
            Err(error) => (self.publish)(WatchStatus::Issue(error.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::tests::Fixture;
    use crate::scanner::{NodeKind, ScanTree};
    use notify::event::{DataChange, Flag};
    use std::fs;

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(12);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for live scan");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn find(tree: &ScanTree, path: &Path) -> Option<usize> {
        (0..tree.nodes.len()).find(|&id| tree.contains(id) && tree.path(id) == path)
    }

    #[test]
    fn notice_scope_distinguishes_file_changes_and_backend_recovery() {
        let scan = Path::new("selected");
        let watches = Path::new("physical");
        let watch_root = watches.join("selected");
        let folder = watch_root.join("folder");
        let mut changes = Changes::default();
        changes.record(
            scan,
            &watch_root,
            true,
            Ok(
                Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                    .add_path(folder.join("file")),
            ),
        );
        assert_eq!(changes.parents, BTreeSet::from([scan.join("folder")]));
        assert!(!changes.full);

        changes.record(
            scan,
            &watch_root,
            true,
            Ok(Event::new(EventKind::Other)
                .set_flag(Flag::Rescan)
                .add_path(watches.join("unrelated"))),
        );
        assert!(!changes.full);
        assert!(changes.replacements.is_empty());

        changes.record(
            scan,
            &watch_root,
            true,
            Ok(Event::new(EventKind::Other)
                .set_flag(Flag::Rescan)
                .add_path(folder)),
        );
        assert_eq!(changes.replacements, BTreeSet::from([scan.join("folder")]));
        assert!(!changes.full);

        changes.record(
            scan,
            &watch_root,
            true,
            Ok(Event::new(EventKind::Other)
                .set_flag(Flag::Rescan)
                .add_path(watches.to_owned())),
        );
        assert!(changes.full);
    }

    #[test]
    fn native_changes_update_totals_without_rescanning_or_looping() {
        let fixture = Fixture::new();
        let folder = fixture.0.join("folder");
        fs::create_dir(&folder).unwrap();
        let original = folder.join("original");
        let renamed = folder.join("renamed");
        fs::write(&original, b"tiny").unwrap();
        let (scan, watch) = WatchHandle::start(fixture.0.clone(), |_| None, || {});
        scan.wait();
        let folder_id = find(&scan.tree.read().unwrap(), &folder).unwrap();
        wait_for(|| match watch.status().unwrap() {
            Some(WatchStatus::Watching) => true,
            Some(WatchStatus::Polling(reason) | WatchStatus::Issue(reason)) => {
                panic!("native watcher unavailable: {reason}")
            }
            _ => false,
        });

        fs::write(&original, b"longer bytes").unwrap();
        wait_for(|| scan.progress().bytes == 12);
        fs::rename(&original, &renamed).unwrap();
        wait_for(|| {
            let tree = scan.tree.read().unwrap();
            find(&tree, &original).is_none() && find(&tree, &renamed).is_some()
        });
        fs::remove_file(&renamed).unwrap();
        fs::write(folder.join("new"), b"new").unwrap();
        wait_for(|| scan.progress().bytes == 3 && scan.progress().files == 1);
        {
            let tree = scan.tree.read().unwrap();
            assert_eq!(find(&tree, &folder), Some(folder_id));
            assert_eq!(tree.nodes[folder_id].bytes, 3);
        }
        std::thread::sleep(Duration::from_millis(350));
        let revision = watch.revision();
        let reconciliations = watch.control.reconciliations.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(450));
        assert_eq!(watch.revision(), revision);
        assert_eq!(
            watch.control.reconciliations.load(Ordering::Relaxed),
            reconciliations
        );
        while let Some(status) = watch.status().unwrap() {
            // FSEvents may independently report a dropped or coalesced
            // native stream. Ordinary paths must still reconcile directly.
            assert!(
                matches!(status, WatchStatus::Watching)
                    || cfg!(target_os = "macos") && matches!(status, WatchStatus::Refreshing),
                "{status:?}"
            );
        }
        assert!(reconciliations > 0);
    }

    #[test]
    fn a_replaced_directory_reconciles_its_prepopulated_subtree() {
        let fixture = Fixture::new();
        let outside = Fixture::new();
        let folder = fixture.0.join("folder");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("old"), b"initial").unwrap();
        let incoming = outside.0.join("incoming");
        fs::create_dir_all(incoming.join("sub")).unwrap();
        fs::write(incoming.join("sub").join("new"), b"replacement").unwrap();
        let (scan, watch) = WatchHandle::start(fixture.0.clone(), |_| None, || {});
        scan.wait();
        let folder_id = find(&scan.tree.read().unwrap(), &folder).unwrap();
        fs::rename(&folder, outside.0.join("old")).unwrap();
        fs::rename(&incoming, &folder).unwrap();
        wait_for(|| scan.progress().bytes == 11);
        let tree = scan.tree.read().unwrap();
        assert_eq!(find(&tree, &folder), Some(folder_id));
        assert!(find(&tree, &folder.join("old")).is_none());
        assert!(find(&tree, &folder.join("sub").join("new")).is_some());
        assert!(watch.revision() > 0);
    }

    #[test]
    fn polling_keeps_stable_ids_and_the_previous_result_during_refresh() {
        let fixture = Fixture::new();
        let folder = fixture.0.join("folder");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("example");
        fs::write(&path, b"before").unwrap();
        let (scan, watch) = WatchHandle::start_with_settings(
            fixture.0.clone(),
            |_| Some("test filesystem".to_owned()),
            || {},
            Duration::from_millis(80),
            COMPACTION_MINIMUM,
        );
        scan.wait();
        let id = find(&scan.tree.read().unwrap(), &path).unwrap();
        fs::write(&path, b"updated").unwrap();
        wait_for(|| scan.progress().bytes == 7);
        assert_eq!(find(&scan.tree.read().unwrap(), &path), Some(id));
        let revision = watch.revision();
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(watch.revision(), revision);

        let retired = Fixture::new();
        fs::rename(&fixture.0, retired.0.join("offline")).unwrap();
        watch.refresh();
        wait_for(|| {
            while let Some(status) = watch.status().unwrap() {
                if matches!(status, WatchStatus::Issue(_)) {
                    return true;
                }
            }
            false
        });
        let tree = scan.tree.read().unwrap();
        assert_eq!(tree.nodes[id].kind, NodeKind::File);
        assert_eq!(tree.nodes[id].bytes, 7);
    }

    #[test]
    fn compaction_publishes_separate_arena_and_updates_its_surviving_paths() {
        let fixture = Fixture::new();
        let folder = fixture.0.join("folder");
        fs::create_dir(&folder).unwrap();
        let survivor = folder.join("survivor");
        fs::write(&survivor, b"before").unwrap();
        for id in 0..8 {
            fs::write(fixture.0.join(format!("remove-{id}")), b"x").unwrap();
        }
        let (scan, watch) =
            WatchHandle::start_with_settings(fixture.0.clone(), |_| None, || {}, POLL_INTERVAL, 4);
        scan.wait();
        let tree = scan.tree.read().unwrap();
        let folder_id = find(&tree, &folder).unwrap();
        let survivor_id = find(&tree, &survivor).unwrap();
        let removed_id = find(&tree, &fixture.0.join("remove-0")).unwrap();
        let initial_slots = tree.nodes.len();
        drop(tree);
        for id in 0..8 {
            fs::remove_file(fixture.0.join(format!("remove-{id}"))).unwrap();
        }
        let mut next = None;
        wait_for(|| {
            next = watch.replacement();
            next.is_some()
        });
        let next = next.unwrap();
        assert_eq!(next.updated_id(removed_id), None);
        let (new_folder, new_survivor) = (
            next.updated_id(folder_id).unwrap(),
            next.updated_id(survivor_id).unwrap(),
        );
        {
            let tree = next.scan.tree.read().unwrap();
            assert_eq!(tree.nodes.len(), 3);
            assert_eq!(tree.path(new_survivor), survivor);
            assert_eq!(tree.nodes[new_survivor].parent, Some(new_folder));
        }
        assert_eq!(scan.tree.read().unwrap().nodes.len(), initial_slots);
        assert!(!Arc::ptr_eq(&scan.tree, &next.scan.tree));
        watch.replacement_applied();
        fs::write(&survivor, b"after").unwrap();
        wait_for(|| next.scan.progress().bytes == 5);
        assert_eq!(scan.progress().bytes, 6);
    }

    #[cfg(unix)]
    #[test]
    fn live_scan_never_imports_content_below_a_symlink() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let outside = Fixture::new();
        let link = fixture.0.join("link");
        fs::write(outside.0.join("secret"), b"excluded").unwrap();
        let (scan, watch) = WatchHandle::start(fixture.0.clone(), |_| None, || {});
        scan.wait();
        symlink(&outside.0, &link).unwrap();
        wait_for(|| scan.progress().links == 1 && watch.revision() > 0);
        {
            let tree = scan.tree.read().unwrap();
            let id = find(&tree, &link).unwrap();
            assert_eq!(tree.nodes[id].kind, NodeKind::Symlink);
            assert!(tree.nodes[id].children.is_empty());
        }
        fs::write(outside.0.join("another"), b"also excluded").unwrap();
        std::thread::sleep(Duration::from_millis(350));
        assert_eq!(scan.progress().bytes, 0);
    }
}
