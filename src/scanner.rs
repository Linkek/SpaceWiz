//! Parallel, read-only filesystem discovery. Sizes are apparent bytes per pathname.
//! Symbolic links and directory reparse points are recorded without traversal.
//! Each directory is opened relative to the selected root and enumerated by
//! handle. File sizes and names reflect the live filesystem during discovery.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::path::PathBuf;
#[cfg(feature = "desktop")]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(feature = "desktop")]
pub mod live;

#[cfg(unix)]
#[path = "scanner/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "scanner/windows.rs"]
mod platform;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Directory,
    File,
    Symlink,
    MountPoint,
    Other,
    Unreadable,
}

#[derive(Debug)]
pub struct Node {
    pub name: OsString,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub kind: NodeKind,
    pub bytes: u64,
    pub files: u64,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.kind == NodeKind::Directory
    }
}

#[derive(Clone, Debug)]
pub struct ScanError {
    pub path: PathBuf,
    pub message: String,
}

/// Keep large directory previews independent of the number of children.
pub const PREVIEW_CHILDREN: usize = 14;
const WIDE_DIRECTORY: usize = 256;

#[derive(Debug, Default)]
pub struct ChildSizes {
    pub largest: Vec<(usize, u64)>,
    pub nonempty: usize,
    pub total: u128,
}

impl ChildSizes {
    // All sizes increase monotonically during discovery, so a change can
    // promote its child into the prefix without revisiting the omitted tail.
    pub fn increase(&mut self, id: usize, old: u64, new: u64) {
        if new == old {
            return;
        }
        self.total += u128::from(new - old);
        self.nonempty += usize::from(old == 0);
        if self.largest.len() == PREVIEW_CHILDREN
            && self
                .largest
                .last()
                .is_some_and(|&(last, size)| new < size || (new == size && id > last))
        {
            return;
        }
        if old > 0
            && let Some(index) = self.largest.iter().position(|&(child, _)| child == id)
        {
            self.largest.remove(index);
        }
        let index = self
            .largest
            .partition_point(|&(child, size)| size > new || (size == new && child < id));
        self.largest.insert(index, (id, new));
        self.largest.truncate(PREVIEW_CHILDREN);
    }
}

#[derive(Debug)]
pub struct ScanTree {
    pub root: PathBuf,
    pub nodes: Vec<Node>,
    /// The first 128 errors. The progress counter includes every error.
    pub errors: Vec<ScanError>,
    pub wide_folders: HashMap<usize, ChildSizes>,
    pub reclassifications: HashMap<usize, u64>,
}

impl ScanTree {
    pub fn contains(&self, id: usize) -> bool {
        self.nodes
            .get(id)
            .is_some_and(|node| id == 0 || !node.name.is_empty())
    }

    pub fn path(&self, id: usize) -> PathBuf {
        let mut names = Vec::new();
        let mut current = id;
        while let Some(parent) = self.nodes[current].parent {
            names.push(&self.nodes[current].name);
            current = parent;
        }
        let mut path = self.root.clone();
        for name in names.into_iter().rev() {
            path.push(name);
        }
        path
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ScanOptions {
    /// Zero selects an automatic worker count capped at eight.
    pub threads: usize,
    /// Keep discovery on the selected Unix device. Linux also checks mount
    /// identity, including bind mounts of files and directories on that device.
    pub stay_on_filesystem: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ScanProgress {
    pub files: u64,
    pub directories: u64,
    pub links: u64,
    pub mounts: u64,
    pub errors: u64,
    pub bytes: u64,
    pub elapsed: Duration,
    pub first_results: Option<Duration>,
    pub finished: bool,
    pub cancelled: bool,
}

#[cfg(unix)]
struct DirectoryAncestor {
    device: u64,
    inode: u64,
    parent: Option<Arc<Self>>,
}

#[cfg(unix)]
impl DirectoryAncestor {
    fn contains(mut ancestor: Option<&Self>, device: u64, inode: u64) -> bool {
        while let Some(current) = ancestor {
            if current.device == device && current.inode == inode {
                return true;
            }
            ancestor = current.parent.as_deref();
        }
        false
    }
}

struct DirectoryTask {
    id: usize,
    path: PathBuf,
    #[cfg(unix)]
    ancestors: Option<Arc<DirectoryAncestor>>,
}

struct ScanRoot {
    directory: File,
    path: PathBuf,
    #[cfg(unix)]
    boundary: Option<platform::Boundary>,
}

struct Work {
    queue: VecDeque<DirectoryTask>,
    outstanding: usize,
}

struct Shared {
    tree: Arc<RwLock<ScanTree>>,
    work: Mutex<Work>,
    available: Condvar,
    cancel: AtomicBool,
    finished: Mutex<Option<Duration>>,
    completion: Condvar,
    started: Instant,
    files: AtomicU64,
    directories: AtomicU64,
    links: AtomicU64,
    mounts: AtomicU64,
    errors: AtomicU64,
    bytes: AtomicU64,
    first_results_nanos: AtomicU64,
    #[cfg(feature = "desktop")]
    active_directory: Mutex<Option<(Instant, PathBuf)>>,
    #[cfg(feature = "desktop")]
    tombstones: AtomicUsize,
}

pub struct ScanHandle {
    pub tree: Arc<RwLock<ScanTree>>,
    shared: Arc<Shared>,
}

impl Shared {
    fn new(tree: Arc<RwLock<ScanTree>>, started: Instant) -> Self {
        Self {
            tree,
            work: Mutex::new(Work {
                queue: VecDeque::new(),
                outstanding: 0,
            }),
            available: Condvar::new(),
            cancel: AtomicBool::new(false),
            finished: Mutex::new(None),
            completion: Condvar::new(),
            started,
            files: AtomicU64::new(0),
            directories: AtomicU64::new(0),
            links: AtomicU64::new(0),
            mounts: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            first_results_nanos: AtomicU64::new(0),
            #[cfg(feature = "desktop")]
            active_directory: Mutex::new(None),
            #[cfg(feature = "desktop")]
            tombstones: AtomicUsize::new(0),
        }
    }
}

impl ScanHandle {
    pub fn start(root: PathBuf, options: ScanOptions) -> Self {
        Self::start_after(root, options, |_| {})
    }

    fn start_after(
        root: PathBuf,
        options: ScanOptions,
        setup: impl FnOnce(&std::path::Path) + Send + 'static,
    ) -> Self {
        // Components remove trailing separators and `/.` before lstat, which
        // would otherwise resolve a Unix directory symlink. Parent components
        // stay intact because resolving them could change symlink semantics.
        let root = if root.is_absolute() {
            root
        } else {
            std::env::current_dir().unwrap_or_default().join(root)
        };
        let root: PathBuf = root.components().collect();
        let name = root.file_name().unwrap_or(root.as_os_str()).to_os_string();
        let tree = Arc::new(RwLock::new(ScanTree {
            root: root.clone(),
            nodes: vec![Node {
                name,
                parent: None,
                children: Vec::new(),
                kind: NodeKind::Unreadable,
                bytes: 0,
                files: 0,
            }],
            errors: Vec::new(),
            wide_folders: HashMap::new(),
            reclassifications: HashMap::new(),
        }));
        let shared = Arc::new(Shared::new(Arc::clone(&tree), Instant::now()));
        let scan = Arc::clone(&shared);
        let coordinator = thread::Builder::new().spawn(move || {
            setup(&root);
            let root = initialize(&scan, root, options);
            let workers = if options.threads == 0 {
                thread::available_parallelism()
                    .map_or(4, usize::from)
                    .clamp(1, 8)
            } else {
                options.threads.clamp(1, 64)
            };
            if let Some(root) = root {
                thread::scope(|scope| {
                    for _ in 1..workers {
                        if thread::Builder::new()
                            .spawn_scoped(scope, || worker(&scan, &root))
                            .is_err()
                        {
                            break;
                        }
                    }
                    worker(&scan, &root);
                });
            }
            *scan.finished.lock().unwrap_or_else(|e| e.into_inner()) = Some(scan.started.elapsed());
            scan.completion.notify_all();
        });
        if let Err(error) = coordinator {
            let path = tree.read().unwrap_or_else(|e| e.into_inner()).root.clone();
            record_error(&shared, path, error);
            *shared.finished.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(shared.started.elapsed());
        }
        Self { tree, shared }
    }

    #[cfg(feature = "desktop")]
    fn from_snapshot(snapshot: ScanTree, previous: &Shared) -> Self {
        let tree = Arc::new(RwLock::new(snapshot));
        let shared = Shared::new(Arc::clone(&tree), previous.started);
        for (next, old) in [
            (&shared.files, &previous.files),
            (&shared.directories, &previous.directories),
            (&shared.links, &previous.links),
            (&shared.mounts, &previous.mounts),
            (&shared.errors, &previous.errors),
            (&shared.bytes, &previous.bytes),
            (&shared.first_results_nanos, &previous.first_results_nanos),
        ] {
            next.store(old.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        *shared.finished.lock().unwrap_or_else(|e| e.into_inner()) =
            *previous.finished.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            tree,
            shared: Arc::new(shared),
        }
    }

    pub fn cancel(&self) {
        let _work = self.shared.work.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.cancel.store(true, Ordering::Relaxed);
        self.shared.available.notify_all();
    }

    pub fn is_finished(&self) -> bool {
        self.shared
            .finished
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub fn progress(&self) -> ScanProgress {
        let finished = *self
            .shared
            .finished
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let first_results = self.shared.first_results_nanos.load(Ordering::Relaxed);
        ScanProgress {
            files: self.shared.files.load(Ordering::Relaxed),
            directories: self.shared.directories.load(Ordering::Relaxed),
            links: self.shared.links.load(Ordering::Relaxed),
            mounts: self.shared.mounts.load(Ordering::Relaxed),
            errors: self.shared.errors.load(Ordering::Relaxed),
            bytes: self.shared.bytes.load(Ordering::Relaxed),
            elapsed: finished.unwrap_or_else(|| self.shared.started.elapsed()),
            first_results: (first_results != 0).then(|| Duration::from_nanos(first_results)),
            finished: finished.is_some(),
            cancelled: self.shared.cancel.load(Ordering::Relaxed),
        }
    }

    pub fn wait(&self) {
        let mut finished = self
            .shared
            .finished
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while finished.is_none() {
            finished = self
                .shared
                .completion
                .wait(finished)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    #[cfg(feature = "desktop")]
    pub fn active_directory(&self) -> Option<PathBuf> {
        self.shared
            .active_directory
            .try_lock()
            .ok()?
            .as_ref()
            .map(|(_, path)| path.clone())
    }
}

impl Drop for ScanHandle {
    fn drop(&mut self) {
        if !self.is_finished() {
            self.cancel();
        }
    }
}

fn classify(metadata: &Metadata) -> NodeKind {
    if metadata.file_type().is_symlink() || directory_reparse_point(metadata) {
        NodeKind::Symlink
    } else if metadata.is_dir() {
        NodeKind::Directory
    } else if metadata.is_file() {
        NodeKind::File
    } else {
        NodeKind::Other
    }
}

#[cfg(windows)]
fn directory_reparse_point(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.is_dir() && metadata.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn directory_reparse_point(_: &Metadata) -> bool {
    false
}

fn initialize(scan: &Shared, root: PathBuf, _options: ScanOptions) -> Option<ScanRoot> {
    match fs::symlink_metadata(&root) {
        Ok(metadata) => {
            let kind = classify(&metadata);
            let bytes = if kind == NodeKind::File {
                metadata.len()
            } else {
                0
            };
            {
                let mut tree = scan.tree.write().unwrap_or_else(|e| e.into_inner());
                tree.nodes[0].kind = kind;
                tree.nodes[0].bytes = bytes;
                tree.nodes[0].files = u64::from(kind == NodeKind::File);
            }
            match kind {
                NodeKind::Directory => {
                    scan.directories.store(1, Ordering::Relaxed);
                    let opened = (|| {
                        let directory = platform::open_root(&root)?;
                        let opened = directory.metadata()?;
                        if classify(&opened) != NodeKind::Directory {
                            return Err(std::io::Error::other("Selected directory changed type"));
                        }
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::MetadataExt;
                            if (metadata.dev(), metadata.ino()) != (opened.dev(), opened.ino()) {
                                return Err(std::io::Error::other(
                                    "Selected directory changed identity",
                                ));
                            }
                        }
                        #[cfg(unix)]
                        let boundary = _options
                            .stay_on_filesystem
                            .then(|| platform::Boundary::new(&directory))
                            .transpose()?;
                        Ok(ScanRoot {
                            path: root.clone(),
                            directory,
                            #[cfg(unix)]
                            boundary,
                        })
                    })();
                    let opened = match opened {
                        Ok(opened) => opened,
                        Err(error) => {
                            record_error(scan, root, error);
                            return None;
                        }
                    };
                    let mut work = scan.work.lock().unwrap_or_else(|e| e.into_inner());
                    work.queue.push_back(DirectoryTask {
                        id: 0,
                        path: root,
                        #[cfg(unix)]
                        ancestors: None,
                    });
                    work.outstanding = 1;
                    return Some(opened);
                }
                NodeKind::File => {
                    scan.files.store(1, Ordering::Relaxed);
                    scan.bytes.store(bytes, Ordering::Relaxed);
                    mark_first_results(scan);
                }
                NodeKind::Symlink => {
                    scan.links.store(1, Ordering::Relaxed);
                }
                _ => {}
            }
        }
        Err(error) => record_error(scan, root, error),
    }
    None
}

fn worker(scan: &Shared, root: &ScanRoot) {
    loop {
        let task = {
            let mut work = scan.work.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if scan.cancel.load(Ordering::Relaxed) || work.outstanding == 0 {
                    return;
                }
                if let Some(task) = work.queue.pop_front() {
                    break task;
                }
                work = scan.available.wait(work).unwrap_or_else(|e| e.into_inner());
            }
        };
        scan_directory(scan, root, &task);
        let mut work = scan.work.lock().unwrap_or_else(|e| e.into_inner());
        work.outstanding -= 1;
        if work.outstanding == 0 {
            scan.available.notify_all();
        }
    }
}

struct Entry {
    name: OsString,
    kind: NodeKind,
    bytes: u64,
}

fn scan_directory(scan: &Shared, root: &ScanRoot, task: &DirectoryTask) {
    #[cfg(feature = "desktop")]
    if let Ok(mut active) = scan.active_directory.try_lock()
        && active
            .as_ref()
            .is_none_or(|(last, _)| last.elapsed() >= Duration::from_millis(150))
    {
        *active = Some((Instant::now(), task.path.clone()));
    }
    if let Err(error) = read_directory(scan, root, task) {
        #[cfg(unix)]
        if error.raw_os_error() == Some(rustix::io::Errno::XDEV.raw_os_error()) {
            reclassify_directory(scan, task.id, NodeKind::MountPoint);
            return;
        }
        record_error(scan, task.path.clone(), error);
    }
}

fn read_directory(scan: &Shared, root: &ScanRoot, task: &DirectoryTask) -> std::io::Result<()> {
    let directory = platform::open_task(root, task)?;
    let metadata = directory.metadata()?;
    let kind = classify(&metadata);
    if kind != NodeKind::Directory {
        reclassify_directory(
            scan,
            task.id,
            if kind == NodeKind::Symlink {
                kind
            } else {
                NodeKind::Unreadable
            },
        );
        return Err(std::io::Error::other("Directory changed type during scan"));
    }
    #[cfg(unix)]
    let ancestors = {
        use std::os::unix::fs::MetadataExt;
        let (device, inode) = (metadata.dev(), metadata.ino());
        if DirectoryAncestor::contains(task.ancestors.as_deref(), device, inode)
            || match &root.boundary {
                Some(boundary) => boundary.excludes(&directory)?,
                None => false,
            }
        {
            reclassify_directory(scan, task.id, NodeKind::MountPoint);
            return Ok(());
        }
        Some(Arc::new(DirectoryAncestor {
            device,
            inode,
            parent: task.ancestors.clone(),
        }))
    };
    let mut batch = Vec::with_capacity(256);
    let result = platform::visit(
        &directory,
        #[cfg(unix)]
        root.boundary.as_ref(),
        |name, details| {
            if scan.cancel.load(Ordering::Relaxed) {
                return false;
            }
            let (kind, bytes) = details.unwrap_or_else(|error| {
                record_error(scan, task.path.join(name), error);
                (NodeKind::Unreadable, 0)
            });
            batch.push(Entry {
                name: name.to_owned(),
                kind,
                bytes,
            });
            if batch.len() == 256 {
                commit_batch(
                    scan,
                    task,
                    #[cfg(unix)]
                    &ancestors,
                    &mut batch,
                );
            }
            true
        },
    );
    commit_batch(
        scan,
        task,
        #[cfg(unix)]
        &ancestors,
        &mut batch,
    );
    result
}

fn reclassify_directory(scan: &Shared, id: usize, kind: NodeKind) {
    let mut tree = scan.tree.write().unwrap_or_else(|e| e.into_inner());
    tree.nodes[id].kind = kind;
    if let Some(parent) = tree.nodes[id].parent {
        *tree.reclassifications.entry(parent).or_default() += 1;
    }
    scan.directories.fetch_sub(1, Ordering::Relaxed);
    if kind == NodeKind::MountPoint {
        scan.mounts.fetch_add(1, Ordering::Relaxed);
    } else if kind == NodeKind::Symlink {
        scan.links.fetch_add(1, Ordering::Relaxed);
    }
}

fn commit_batch(
    scan: &Shared,
    task: &DirectoryTask,
    #[cfg(unix)] ancestors: &Option<Arc<DirectoryAncestor>>,
    batch: &mut Vec<Entry>,
) {
    let parent = task.id;
    if batch.is_empty() {
        return;
    }
    let mut directories = Vec::new();
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut links = 0u64;
    let mut mounts = 0u64;
    {
        let mut tree = scan.tree.write().unwrap_or_else(|e| e.into_inner());
        for entry in batch.drain(..) {
            let id = tree.nodes.len();
            let is_file = entry.kind == NodeKind::File;
            bytes = bytes.saturating_add(entry.bytes);
            files += u64::from(is_file);
            links += u64::from(entry.kind == NodeKind::Symlink);
            mounts += u64::from(entry.kind == NodeKind::MountPoint);
            if entry.kind == NodeKind::Directory {
                directories.push(DirectoryTask {
                    id,
                    path: task.path.join(&entry.name),
                    #[cfg(unix)]
                    ancestors: ancestors.clone(),
                });
            }
            tree.nodes.push(Node {
                name: entry.name,
                parent: Some(parent),
                children: Vec::new(),
                kind: entry.kind,
                bytes: entry.bytes,
                files: u64::from(is_file),
            });
            tree.nodes[parent].children.push(id);
            if let Some(sizes) = tree.wide_folders.get_mut(&parent) {
                sizes.increase(id, 0, entry.bytes);
            }
        }
        if tree.nodes[parent].children.len() >= WIDE_DIRECTORY
            && !tree.wide_folders.contains_key(&parent)
        {
            let mut sizes = ChildSizes::default();
            for &id in &tree.nodes[parent].children {
                sizes.increase(id, 0, tree.nodes[id].bytes);
            }
            tree.wide_folders.insert(parent, sizes);
        }
        let mut ancestor = Some(parent);
        while let Some(id) = ancestor {
            let old = tree.nodes[id].bytes;
            let new = old.saturating_add(bytes);
            tree.nodes[id].bytes = new;
            tree.nodes[id].files = tree.nodes[id].files.saturating_add(files);
            ancestor = tree.nodes[id].parent;
            if let Some(sizes) = ancestor.and_then(|folder| tree.wide_folders.get_mut(&folder)) {
                sizes.increase(id, old, new);
            }
        }
    }
    scan.bytes.fetch_add(bytes, Ordering::Relaxed);
    mark_first_results(scan);
    scan.files.fetch_add(files, Ordering::Relaxed);
    scan.links.fetch_add(links, Ordering::Relaxed);
    scan.mounts.fetch_add(mounts, Ordering::Relaxed);
    if !directories.is_empty() {
        scan.directories
            .fetch_add(directories.len() as u64, Ordering::Relaxed);
        let mut work = scan.work.lock().unwrap_or_else(|e| e.into_inner());
        work.outstanding += directories.len();
        work.queue.extend(directories);
        scan.available.notify_all();
    }
}

fn mark_first_results(scan: &Shared) {
    if scan.first_results_nanos.load(Ordering::Relaxed) == 0 {
        let nanos = scan.started.elapsed().as_nanos().clamp(1, u64::MAX as u128) as u64;
        let _ = scan.first_results_nanos.compare_exchange(
            0,
            nanos,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

fn record_error(scan: &Shared, path: PathBuf, error: std::io::Error) {
    scan.errors.fetch_add(1, Ordering::Relaxed);
    let mut tree = scan.tree.write().unwrap_or_else(|e| e.into_inner());
    if tree.errors.len() < 128 {
        tree.errors.push(ScanError {
            path,
            message: error.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) struct Fixture(pub(super) PathBuf);

    impl Fixture {
        pub(super) fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "spacewiz-scan-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parallel_totals_paths_and_empty_directories() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.0.join("empty")).unwrap();
        fs::create_dir(fixture.0.join("nested")).unwrap();
        fs::write(fixture.0.join("nested/a"), [0; 31]).unwrap();
        fs::write(fixture.0.join("b"), [0; 7]).unwrap();
        let handle = ScanHandle::start(
            fixture.0.clone(),
            ScanOptions {
                threads: 4,
                ..ScanOptions::default()
            },
        );
        handle.wait();
        let progress = handle.progress();
        assert_eq!(
            (
                progress.files,
                progress.directories,
                progress.bytes,
                progress.errors
            ),
            (2, 3, 38, 0)
        );
        let tree = handle.tree.read().unwrap();
        assert_eq!((tree.nodes[0].bytes, tree.nodes[0].files), (38, 2));
        let file = tree.nodes.iter().position(|node| node.name == "a").unwrap();
        assert_eq!(tree.path(file), fixture.0.join("nested/a"));
    }

    #[test]
    fn missing_root_finishes_with_an_error() {
        let fixture = Fixture::new();
        let handle = ScanHandle::start(fixture.0.join("missing"), ScanOptions::default());
        handle.wait();
        assert_eq!(handle.progress().errors, 1);
        assert_eq!(
            handle.tree.read().unwrap().nodes[0].kind,
            NodeKind::Unreadable
        );
    }

    #[test]
    fn batches_and_parallel_subtrees_preserve_all_totals() {
        let fixture = Fixture::new();
        for directory in 0..8 {
            let path = fixture.0.join(directory.to_string());
            fs::create_dir(&path).unwrap();
            for file in 0..300 {
                fs::write(path.join(file.to_string()), [0; 3]).unwrap();
            }
        }
        let handle = ScanHandle::start(
            fixture.0.clone(),
            ScanOptions {
                threads: 8,
                ..ScanOptions::default()
            },
        );
        handle.wait();
        let progress = handle.progress();
        assert_eq!(
            (progress.files, progress.directories, progress.bytes),
            (2400, 9, 7200)
        );
        assert!(progress.first_results.is_some());
        assert!(progress.first_results.unwrap() <= progress.elapsed);
        let tree = handle.tree.read().unwrap();
        assert_eq!(tree.nodes.len(), 2409);
        assert_eq!(tree.nodes[0].bytes, 7200);
        for &id in &tree.nodes[0].children {
            assert_eq!((tree.nodes[id].bytes, tree.nodes[id].files), (900, 300));
            let sizes = &tree.wide_folders[&id];
            assert_eq!((sizes.nonempty, sizes.total), (300, 900));
            assert_eq!(sizes.largest.len(), PREVIEW_CHILDREN);
            assert!(
                sizes
                    .largest
                    .iter()
                    .all(|&(child, bytes)| bytes == 3 && tree.nodes[child].parent == Some(id))
            );
        }
    }

    #[test]
    fn wide_preview_tracks_growing_directories_and_exact_omitted_bytes() {
        let mut sizes = ChildSizes::default();
        for id in 0..1000 {
            sizes.increase(id, 0, id as u64);
        }
        sizes.increase(0, 0, u64::MAX);
        sizes.increase(1, 1, u64::MAX);
        sizes.increase(999, 999, 3000);
        sizes.increase(500, 500, 501);
        assert_eq!(sizes.nonempty, 1000);
        assert_eq!(sizes.total, 499_500 + u128::from(u64::MAX) * 2 + 2001);
        assert_eq!(
            &sizes.largest[..4],
            &[(0, u64::MAX), (1, u64::MAX), (999, 3000), (998, 998)]
        );
        assert_eq!(sizes.largest.len(), PREVIEW_CHILDREN);
    }

    #[test]
    fn cancellation_finishes_and_preserves_partial_tree() {
        let fixture = Fixture::new();
        let handle = ScanHandle::start(
            fixture.0.clone(),
            ScanOptions {
                threads: 8,
                ..ScanOptions::default()
            },
        );
        handle.cancel();
        handle.wait();
        let progress = handle.progress();
        assert!(progress.finished);
        assert!(progress.cancelled);
        assert_eq!(handle.tree.read().unwrap().nodes.len(), 1);
    }

    #[test]
    fn filesystem_boundary_option_keeps_regular_descendants() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.0.join("child")).unwrap();
        fs::write(fixture.0.join("child/file"), [0; 7]).unwrap();
        let handle = ScanHandle::start(
            fixture.0.clone(),
            ScanOptions {
                stay_on_filesystem: true,
                ..ScanOptions::default()
            },
        );
        handle.wait();
        let progress = handle.progress();
        assert_eq!((progress.files, progress.bytes, progress.mounts), (1, 7, 0));
    }

    #[test]
    fn queued_subfolder_is_opened_from_the_selected_handle() {
        let fixture = Fixture::new();
        let path = fixture.0.join("selected");
        fs::create_dir_all(path.join("sub")).unwrap();
        fs::write(path.join("sub/original"), [0; 9]).unwrap();
        let root = ScanRoot {
            directory: platform::open_root(&path).unwrap(),
            path: path.clone(),
            #[cfg(unix)]
            boundary: None,
        };
        fs::rename(&path, fixture.0.join("moved")).unwrap();
        fs::create_dir(&path).unwrap();
        let task = DirectoryTask {
            id: 1,
            path: path.join("sub"),
            #[cfg(unix)]
            ancestors: None,
        };
        let sub = platform::open_task(&root, &task).unwrap();
        let mut names = Vec::new();
        platform::visit(
            &sub,
            #[cfg(unix)]
            None,
            |name, details| {
                assert_eq!(details.unwrap(), (NodeKind::File, 9));
                names.push(name.to_owned());
                true
            },
        )
        .unwrap();
        assert_eq!(names, [OsString::from("original")]);
    }

    #[cfg(unix)]
    #[test]
    fn repeated_directory_identity_in_ancestry_stops_before_enumeration() {
        use std::os::unix::fs::MetadataExt;
        let fixture = Fixture::new();
        let handle = ScanHandle::start(fixture.0.clone(), ScanOptions::default());
        handle.wait();
        let directory = platform::open_root(&fixture.0).unwrap();
        let metadata = directory.metadata().unwrap();
        let root = ScanRoot {
            directory,
            path: fixture.0.clone(),
            boundary: None,
        };
        fs::write(fixture.0.join("unvisited"), [0; 7]).unwrap();
        let task = DirectoryTask {
            id: 0,
            path: fixture.0.clone(),
            ancestors: Some(Arc::new(DirectoryAncestor {
                device: metadata.dev(),
                inode: metadata.ino(),
                parent: None,
            })),
        };
        scan_directory(&handle.shared, &root, &task);
        assert_eq!(handle.progress().mounts, 1);
        assert_eq!(handle.progress().directories, 0);
        assert!(handle.tree.read().unwrap().nodes[0].children.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn foreign_device_directory_is_visible_without_enumeration() {
        let fixture = Fixture::new();
        let handle = ScanHandle::start(fixture.0.clone(), ScanOptions::default());
        handle.wait();
        let directory = platform::open_root(&fixture.0).unwrap();
        let mut boundary = platform::Boundary::new(&directory).unwrap();
        boundary.device ^= 1;
        fs::write(fixture.0.join("unvisited"), [0; 7]).unwrap();
        let mut visited = 0;
        platform::visit(&directory, Some(&boundary), |_, details| {
            assert_eq!(details.unwrap(), (NodeKind::MountPoint, 0));
            visited += 1;
            true
        })
        .unwrap();
        assert_eq!(visited, 1);
        let root = ScanRoot {
            directory,
            path: fixture.0.clone(),
            boundary: Some(boundary),
        };
        scan_directory(
            &handle.shared,
            &root,
            &DirectoryTask {
                id: 0,
                path: fixture.0.clone(),
                ancestors: None,
            },
        );
        let progress = handle.progress();
        assert_eq!(
            (
                progress.files,
                progress.bytes,
                progress.mounts,
                progress.directories
            ),
            (0, 0, 1, 0)
        );
        let tree = handle.tree.read().unwrap();
        assert_eq!(tree.nodes[0].kind, NodeKind::MountPoint);
        assert!(tree.nodes[0].children.is_empty());
    }

    #[test]
    fn file_root_and_hardlinks_use_apparent_bytes_per_path() {
        let fixture = Fixture::new();
        let file = fixture.0.join("original");
        fs::write(&file, [0; 19]).unwrap();
        fs::hard_link(&file, fixture.0.join("alias")).unwrap();
        let single = ScanHandle::start(file, ScanOptions::default());
        single.wait();
        assert_eq!(single.progress().bytes, 19);
        let all = ScanHandle::start(fixture.0.clone(), ScanOptions::default());
        all.wait();
        assert_eq!((all.progress().files, all.progress().bytes), (2, 38));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_cycles_and_broken_links_are_skipped() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        fs::write(fixture.0.join("caf\u{e9}.bin"), [0; 5]).unwrap();
        symlink(&fixture.0, fixture.0.join("cycle")).unwrap();
        symlink("missing", fixture.0.join("broken")).unwrap();
        let handle = ScanHandle::start(fixture.0.clone(), ScanOptions::default());
        handle.wait();
        let progress = handle.progress();
        assert_eq!(
            (
                progress.files,
                progress.links,
                progress.bytes,
                progress.errors
            ),
            (1, 2, 5, 0)
        );
        let root_link = ScanHandle::start(fixture.0.join("cycle"), ScanOptions::default());
        fs::create_dir(fixture.0.join("child")).unwrap();
        let root = ScanRoot {
            directory: platform::open_root(&fixture.0).unwrap(),
            path: fixture.0.clone(),
            boundary: None,
        };
        assert!(
            platform::open_task(
                &root,
                &DirectoryTask {
                    id: 1,
                    path: fixture.0.join("cycle/child"),
                    ancestors: None,
                }
            )
            .is_err()
        );
        root_link.wait();
        assert_eq!(
            (root_link.progress().files, root_link.progress().links),
            (0, 1)
        );
        for suffix in ["cycle/", "cycle/."] {
            let root_link = ScanHandle::start(fixture.0.join(suffix), ScanOptions::default());
            root_link.wait();
            assert_eq!(
                (root_link.progress().files, root_link.progress().links),
                (0, 1)
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn preserves_non_utf8_file_names() {
        use std::os::unix::ffi::OsStringExt;

        let fixture = Fixture::new();
        let name = OsString::from_vec(vec![b'a', 0xff]);
        let path = fixture.0.join(&name);
        fs::write(&path, [0; 5]).unwrap();
        let handle = ScanHandle::start(fixture.0.clone(), ScanOptions::default());
        handle.wait();

        let progress = handle.progress();
        assert_eq!((progress.files, progress.bytes, progress.errors), (1, 5, 0));
        let tree = handle.tree.read().unwrap();
        let id = tree.nodes[0].children[0];
        assert_eq!(tree.nodes[id].name, name);
        assert_eq!(tree.path(id), path);
    }

    #[cfg(windows)]
    #[test]
    fn junction_cycle_is_recorded_without_traversal() {
        use std::process::Command;
        let fixture = Fixture::new();
        fs::write(fixture.0.join("file"), [0; 5]).unwrap();
        let junction = fixture.0.join("cycle");
        let output = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&fixture.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let handle = ScanHandle::start(fixture.0.clone(), ScanOptions::default());
        handle.wait();
        let progress = handle.progress();
        assert_eq!(
            (
                progress.files,
                progress.links,
                progress.bytes,
                progress.errors
            ),
            (1, 1, 5, 0)
        );
        fs::create_dir(fixture.0.join("child")).unwrap();
        let root = ScanRoot {
            directory: platform::open_root(&fixture.0).unwrap(),
            path: fixture.0.clone(),
        };
        assert!(
            platform::open_task(
                &root,
                &DirectoryTask {
                    id: 1,
                    path: junction.join("child"),
                }
            )
            .is_err()
        );
        fs::remove_dir(junction).unwrap();
    }
}
