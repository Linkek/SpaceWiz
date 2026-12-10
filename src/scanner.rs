//! Parallel, read-only filesystem discovery. Sizes are apparent bytes per pathname.
//! Symbolic links and directory reparse points are recorded without traversal.
//! Directory paths are revalidated before enumeration. Concurrent renames can
//! still race path-based OS operations, so a scan is a live best-effort view.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, DirEntry, Metadata};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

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

#[derive(Debug)]
pub struct ScanTree {
    pub root: PathBuf,
    pub nodes: Vec<Node>,
    /// The first 128 errors. The progress counter includes every error.
    pub errors: Vec<ScanError>,
}

impl ScanTree {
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
    /// On Unix, keep discovery on the selected root's device. Other mounted
    /// filesystems remain visible as mount points with no descendants.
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

struct Work {
    queue: VecDeque<(usize, PathBuf)>,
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
    #[cfg(unix)]
    stay_on_filesystem: bool,
    #[cfg(unix)]
    root_device: AtomicU64,
}

pub struct ScanHandle {
    pub tree: Arc<RwLock<ScanTree>>,
    shared: Arc<Shared>,
}

impl ScanHandle {
    pub fn start(root: PathBuf, options: ScanOptions) -> Self {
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
        }));
        let shared = Arc::new(Shared {
            tree: Arc::clone(&tree),
            work: Mutex::new(Work {
                queue: VecDeque::new(),
                outstanding: 0,
            }),
            available: Condvar::new(),
            cancel: AtomicBool::new(false),
            finished: Mutex::new(None),
            completion: Condvar::new(),
            started: Instant::now(),
            files: AtomicU64::new(0),
            directories: AtomicU64::new(0),
            links: AtomicU64::new(0),
            mounts: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            first_results_nanos: AtomicU64::new(0),
            #[cfg(unix)]
            stay_on_filesystem: options.stay_on_filesystem,
            #[cfg(unix)]
            root_device: AtomicU64::new(0),
        });
        let scan = Arc::clone(&shared);
        thread::spawn(move || {
            initialize(&scan, root);
            let workers = if options.threads == 0 {
                thread::available_parallelism()
                    .map_or(4, usize::from)
                    .clamp(1, 8)
            } else {
                options.threads.clamp(1, 64)
            };
            thread::scope(|scope| {
                for _ in 0..workers {
                    let scan = &scan;
                    scope.spawn(move || worker(scan));
                }
            });
            *scan.finished.lock().unwrap_or_else(|e| e.into_inner()) = Some(scan.started.elapsed());
            scan.completion.notify_all();
        });
        Self { tree, shared }
    }

    pub fn cancel(&self) {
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

fn initialize(scan: &Shared, root: PathBuf) {
    match fs::symlink_metadata(&root) {
        Ok(metadata) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                scan.root_device.store(metadata.dev(), Ordering::Relaxed);
            }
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
                    let mut work = scan.work.lock().unwrap_or_else(|e| e.into_inner());
                    work.queue.push_back((0, root));
                    work.outstanding = 1;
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
}

fn worker(scan: &Shared) {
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
        scan_directory(scan, task.0, &task.1);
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

fn scan_directory(scan: &Shared, parent: usize, path: &Path) {
    // Recheck immediately before enumeration so a directory replaced by a link
    // after discovery is skipped. Path-based APIs still have a rename race.
    match fs::symlink_metadata(path) {
        Ok(metadata) if classify(&metadata) == NodeKind::Directory => {
            if other_filesystem(scan, &metadata) {
                let mut tree = scan.tree.write().unwrap_or_else(|e| e.into_inner());
                tree.nodes[parent].kind = NodeKind::MountPoint;
                scan.mounts.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        Ok(_) => {
            record_error(
                scan,
                path.to_path_buf(),
                std::io::Error::other("Directory changed type during scan; traversal skipped"),
            );
            return;
        }
        Err(error) => {
            record_error(scan, path.to_path_buf(), error);
            return;
        }
    }
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) => {
            record_error(scan, path.to_path_buf(), error);
            return;
        }
    };
    let mut batch = Vec::with_capacity(256);
    for entry in entries {
        if scan.cancel.load(Ordering::Relaxed) {
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                record_error(scan, path.to_path_buf(), error);
                continue;
            }
        };
        let (kind, bytes) = match entry_details(scan, &entry) {
            Ok(details) => details,
            Err(error) => {
                record_error(scan, entry.path(), error);
                (NodeKind::Unreadable, 0)
            }
        };
        batch.push(Entry {
            name: entry.file_name(),
            kind,
            bytes,
        });
        if batch.len() == 256 {
            commit_batch(scan, parent, path, &mut batch);
        }
    }
    commit_batch(scan, parent, path, &mut batch);
}

#[cfg(unix)]
fn other_filesystem(scan: &Shared, metadata: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    scan.stay_on_filesystem && metadata.dev() != scan.root_device.load(Ordering::Relaxed)
}

#[cfg(not(unix))]
fn other_filesystem(_: &Shared, _: &Metadata) -> bool {
    false
}

fn entry_details(scan: &Shared, entry: &DirEntry) -> std::io::Result<(NodeKind, u64)> {
    // Unix directory entries usually contain the type. Only regular files need
    // an extra metadata query for their length.
    #[cfg(not(windows))]
    {
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Ok((NodeKind::Symlink, 0));
        }
        if kind.is_dir() {
            return Ok((NodeKind::Directory, 0));
        }
        if !kind.is_file() {
            return Ok((NodeKind::Other, 0));
        }
    }
    // DirEntry metadata never follows links. On Windows enumeration already
    // contains this metadata, avoiding a separate handle open per file.
    let metadata = entry.metadata()?;
    let kind = classify(&metadata);
    if kind == NodeKind::File && other_filesystem(scan, &metadata) {
        return Ok((NodeKind::MountPoint, 0));
    }
    Ok((
        kind,
        if kind == NodeKind::File {
            metadata.len()
        } else {
            0
        },
    ))
}

fn commit_batch(scan: &Shared, parent: usize, path: &Path, batch: &mut Vec<Entry>) {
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
                directories.push((id, path.join(&entry.name)));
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
        }
        let mut ancestor = Some(parent);
        while let Some(id) = ancestor {
            tree.nodes[id].bytes = tree.nodes[id].bytes.saturating_add(bytes);
            tree.nodes[id].files = tree.nodes[id].files.saturating_add(files);
            ancestor = tree.nodes[id].parent;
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

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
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
        }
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

    #[cfg(unix)]
    #[test]
    fn foreign_device_directory_is_visible_without_enumeration() {
        use std::os::unix::fs::MetadataExt;
        let fixture = Fixture::new();
        let handle = ScanHandle::start(
            fixture.0.clone(),
            ScanOptions {
                stay_on_filesystem: true,
                ..ScanOptions::default()
            },
        );
        handle.wait();
        // Inject a different recorded root device to exercise mount exclusion
        // without requiring privileged mount operations in the test suite.
        let device = fs::symlink_metadata(&fixture.0).unwrap().dev();
        handle
            .shared
            .root_device
            .store(device ^ 1, Ordering::Relaxed);
        fs::write(fixture.0.join("unvisited"), [0; 7]).unwrap();
        let entry = fs::read_dir(&fixture.0).unwrap().next().unwrap().unwrap();
        assert_eq!(
            entry_details(&handle.shared, &entry).unwrap(),
            (NodeKind::MountPoint, 0)
        );
        scan_directory(&handle.shared, 0, &fixture.0);
        let progress = handle.progress();
        assert_eq!((progress.files, progress.bytes, progress.mounts), (0, 0, 1));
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
        fs::remove_dir(junction).unwrap();
    }
}
