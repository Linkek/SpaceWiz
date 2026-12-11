use super::super::{
    ChildSizes, DirectoryTask, Entry, Node, NodeKind, ScanHandle, ScanRoot, ScanTree, Shared,
    WIDE_DIRECTORY, classify, platform,
};
use super::{OPTIONS, ScanSnapshot};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub(super) fn update(
    scan: &Shared,
    root_path: &Path,
    parents: BTreeSet<PathBuf>,
    replacements: BTreeSet<PathBuf>,
    stopped: impl Fn() -> bool,
) -> io::Result<bool> {
    let directory = platform::open_root(root_path)?;
    if classify(&directory.metadata()?) != NodeKind::Directory {
        return Err(io::Error::other("The selected directory changed type."));
    }
    let root = ScanRoot {
        #[cfg(unix)]
        boundary: Some(platform::Boundary::new(&directory)?),
        directory,
        path: root_path.to_owned(),
    };
    let mut changed = false;
    let mut queue: VecDeque<_> = parents.into_iter().map(|path| (path, false)).collect();
    let mut replaced_children = HashMap::<_, HashSet<_>>::new();
    for path in &replacements {
        if let (Some(parent), Some(child)) = (path.parent(), path.file_name()) {
            replaced_children.entry(parent).or_default().insert(child);
        }
    }
    let mut visited = HashMap::new();
    while let Some((requested, recursive)) = queue.pop_front() {
        if stopped() {
            return Ok(changed);
        }
        let Some((id, path)) = folder_for(scan, &root.path, &requested) else {
            continue;
        };
        if (recursive && requested != path)
            || visited
                .get(&path)
                .is_some_and(|&was_recursive| was_recursive || !recursive)
        {
            continue;
        }
        visited.insert(path.clone(), recursive);
        let entries = match list_folder(&root, &path, &stopped) {
            Ok(entries) => entries,
            Err(error) if missing_parent(&error) && path != root.path => {
                queue.push_back((path.parent().unwrap().to_owned(), false));
                continue;
            }
            Err(error) => return Err(error),
        };
        if stopped() {
            return Ok(changed);
        }
        let mut tree = scan.tree.write().unwrap_or_else(|e| e.into_inner());
        let (listed, added) = apply_listing(scan, &mut tree, id, entries);
        changed |= listed;
        let forced = replaced_children.get(path.as_path());
        if recursive || forced.is_some() {
            for &child in &tree.nodes[id].children {
                let node = &tree.nodes[child];
                if node.is_dir()
                    && (recursive
                        || forced.is_some_and(|scopes| scopes.contains(node.name.as_os_str())))
                {
                    queue.push_back((path.join(&node.name), true));
                }
            }
        }
        queue.extend(
            added
                .into_iter()
                .map(|child| (path.join(&tree.nodes[child].name), false)),
        );
    }
    Ok(changed)
}

fn folder_for(scan: &Shared, root: &Path, path: &Path) -> Option<(usize, PathBuf)> {
    let relative = path.strip_prefix(root).ok()?;
    let tree = scan.tree.read().ok()?;
    let mut id = 0;
    if !tree.nodes[id].is_dir() {
        return None;
    }
    let mut known = root.to_owned();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        let Some(child) = tree.nodes[id]
            .children
            .iter()
            .copied()
            .find(|&child| tree.nodes[child].name == name)
        else {
            break;
        };
        if !tree.nodes[child].is_dir() {
            return None;
        }
        known.push(name);
        id = child;
    }
    Some((id, known))
}

fn missing_parent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ) || outside_boundary(error)
}

#[cfg(unix)]
fn outside_boundary(error: &io::Error) -> bool {
    error.raw_os_error() == Some(rustix::io::Errno::XDEV.raw_os_error())
}

#[cfg(not(unix))]
fn outside_boundary(_: &io::Error) -> bool {
    false
}

fn list_folder(root: &ScanRoot, path: &Path, stopped: impl Fn() -> bool) -> io::Result<Vec<Entry>> {
    let directory = platform::open_task(
        root,
        &DirectoryTask {
            id: 0,
            path: path.to_owned(),
            #[cfg(unix)]
            ancestors: None,
        },
    )?;
    if classify(&directory.metadata()?) != NodeKind::Directory {
        return Err(io::Error::new(io::ErrorKind::NotADirectory, "Changed type"));
    }
    let mut entries = Vec::new();
    platform::visit(
        &directory,
        #[cfg(unix)]
        root.boundary.as_ref(),
        |name, details| {
            if stopped() {
                return false;
            }
            let (kind, bytes) = details.unwrap_or((NodeKind::Unreadable, 0));
            // Unix dirent records report the underlying directory type even
            // at a mount boundary. Inspect candidate directories one level
            // before inserting or scheduling them.
            #[cfg(unix)]
            let kind = if kind == NodeKind::Directory {
                platform::live_directory_kind(&directory, name, root.boundary.as_ref())
            } else {
                kind
            };
            entries.push(Entry {
                name: name.to_owned(),
                kind,
                bytes,
            });
            true
        },
    )?;
    Ok(entries)
}

fn apply_listing(
    scan: &Shared,
    tree: &mut ScanTree,
    parent: usize,
    entries: Vec<Entry>,
) -> (bool, Vec<usize>) {
    let old = &tree.nodes[parent].children;
    let mut by_name: HashMap<_, _> = old
        .iter()
        .map(|&id| (tree.nodes[id].name.clone(), id))
        .collect();
    let mut changed = false;
    let mut added = Vec::new();
    let mut children = Vec::with_capacity(entries.len());
    for mut entry in entries {
        let id = if let Some(id) = by_name.remove(&entry.name) {
            let old = &tree.nodes[id];
            // A directory can disappear between enumeration and inspection.
            // Preserve a previously known subtree until its parent confirms
            // deletion or its attempted reconciliation can report an error.
            if entry.kind == NodeKind::Unreadable && old.is_dir() {
                entry.kind = NodeKind::Directory;
            }
            if old.kind != entry.kind || (!old.is_dir() && old.bytes != entry.bytes) {
                let descendants = std::mem::take(&mut tree.nodes[id].children);
                remove(scan, tree, descendants);
                decrement_kind(scan, tree.nodes[id].kind);
                increment_kind(scan, entry.kind);
                tree.wide_folders.remove(&id);
                tree.nodes[id].kind = entry.kind;
                tree.nodes[id].bytes = entry.bytes;
                tree.nodes[id].files = u64::from(entry.kind == NodeKind::File);
                if entry.kind == NodeKind::Directory {
                    added.push(id);
                }
                changed = true;
            }
            id
        } else {
            let id = tree.nodes.len();
            if entry.kind == NodeKind::Directory {
                added.push(id);
            }
            increment_kind(scan, entry.kind);
            tree.nodes.push(Node {
                name: entry.name,
                parent: Some(parent),
                children: Vec::new(),
                kind: entry.kind,
                bytes: entry.bytes,
                files: u64::from(entry.kind == NodeKind::File),
            });
            changed = true;
            id
        };
        children.push(id);
    }
    if !by_name.is_empty() {
        remove(scan, tree, by_name.into_values().collect());
        changed = true;
    }
    if changed {
        children.sort_unstable();
        tree.nodes[parent].children = children;
        recalculate(scan, tree, parent);
    }
    (changed, added)
}

fn remove(scan: &Shared, tree: &mut ScanTree, mut ids: Vec<usize>) {
    let mut removed = 0;
    while let Some(id) = ids.pop() {
        let node = &mut tree.nodes[id];
        decrement_kind(scan, node.kind);
        ids.append(&mut node.children);
        *node = removed_node(node.parent);
        tree.wide_folders.remove(&id);
        tree.reclassifications.remove(&id);
        removed += 1;
    }
    scan.tombstones.fetch_add(removed, Ordering::Relaxed);
}

fn removed_node(parent: Option<usize>) -> Node {
    Node {
        name: OsString::new(),
        parent,
        children: Vec::new(),
        kind: NodeKind::Unreadable,
        bytes: 0,
        files: 0,
    }
}

fn mark(tree: &mut ScanTree, id: usize) {
    *tree.reclassifications.entry(id).or_default() += 1;
}

fn count(scan: &Shared, kind: NodeKind) -> Option<&AtomicU64> {
    match kind {
        NodeKind::Directory => Some(&scan.directories),
        NodeKind::Symlink => Some(&scan.links),
        NodeKind::MountPoint => Some(&scan.mounts),
        _ => None,
    }
}

fn increment_kind(scan: &Shared, kind: NodeKind) {
    if let Some(counter) = count(scan, kind) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

fn decrement_kind(scan: &Shared, kind: NodeKind) {
    if let Some(counter) = count(scan, kind) {
        counter.fetch_sub(1, Ordering::Relaxed);
    }
}

fn recalculate(scan: &Shared, tree: &mut ScanTree, mut folder: usize) {
    loop {
        let node = &tree.nodes[folder];
        let mut bytes = 0u64;
        let mut files = 0u64;
        let mut sizes = (node.children.len() >= WIDE_DIRECTORY).then(ChildSizes::default);
        for &id in &node.children {
            let child = &tree.nodes[id];
            bytes = bytes.saturating_add(child.bytes);
            files = files.saturating_add(child.files);
            if let Some(sizes) = &mut sizes {
                sizes.increase(id, 0, child.bytes);
            }
        }
        let parent = node.parent;
        tree.nodes[folder].bytes = bytes;
        tree.nodes[folder].files = files;
        if let Some(sizes) = sizes {
            tree.wide_folders.insert(folder, sizes);
        } else {
            tree.wide_folders.remove(&folder);
        }
        mark(tree, folder);
        let Some(parent) = parent else {
            scan.bytes.store(bytes, Ordering::Relaxed);
            scan.files.store(files, Ordering::Relaxed);
            break;
        };
        folder = parent;
    }
}

pub(super) fn refresh(scan: &Shared, root: &Path, stopped: impl Fn() -> bool) -> io::Result<bool> {
    let next = ScanHandle::start(root.to_owned(), OPTIONS);
    let mut finished = next
        .shared
        .finished
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    while finished.is_none() {
        if stopped() {
            return Ok(false);
        }
        (finished, _) = next
            .shared
            .completion
            .wait_timeout(finished, Duration::from_millis(100))
            .unwrap_or_else(|e| e.into_inner());
    }
    drop(finished);
    let progress = next.progress();
    let mut fresh = next.tree.write().unwrap_or_else(|e| e.into_inner());
    let previous = scan.tree.read().unwrap_or_else(|e| e.into_inner());
    if fresh.nodes[0].kind == NodeKind::Unreadable
        || (progress.errors > 0
            && fresh.nodes[0].children.is_empty()
            && fresh.errors.iter().any(|error| error.path == root))
    {
        let message = fresh.errors.first().map_or_else(
            || "The selected location is unavailable.".to_owned(),
            |error| error.message.clone(),
        );
        return Err(io::Error::other(message));
    }
    let live_count = fresh.nodes.len();
    let (replacement, changed) = stabilize(&previous, &mut fresh, &stopped);
    if stopped() {
        return Ok(false);
    }
    // Error details can change when a directory's contents stay the same.
    let errors_changed = progress.errors != scan.errors.load(Ordering::Relaxed)
        || previous
            .errors
            .iter()
            .map(|error| (&error.path, &error.message))
            .ne(replacement
                .errors
                .iter()
                .map(|error| (&error.path, &error.message)));
    if changed || errors_changed {
        let tombstones = replacement.nodes.len() - live_count;
        // Release the heavy retired snapshot after the short publication lock.
        drop(previous);
        let previous = {
            let mut active = scan.tree.write().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *active, replacement)
        };
        drop(previous);
        scan.files.store(progress.files, Ordering::Relaxed);
        scan.directories
            .store(progress.directories, Ordering::Relaxed);
        scan.links.store(progress.links, Ordering::Relaxed);
        scan.mounts.store(progress.mounts, Ordering::Relaxed);
        scan.errors.store(progress.errors, Ordering::Relaxed);
        scan.bytes.store(progress.bytes, Ordering::Relaxed);
        scan.tombstones.store(tombstones, Ordering::Relaxed);
    }
    Ok(changed || errors_changed)
}

pub(super) fn compact(
    scan: &Shared,
    minimum: usize,
    stopped: impl Fn() -> bool,
) -> Option<ScanSnapshot> {
    let removed = scan.tombstones.load(Ordering::Relaxed);
    if removed < minimum {
        return None;
    }
    let old = scan.tree.read().ok()?;
    if removed < old.nodes.len() / 4 {
        return None;
    }
    let mut live = 0;
    let mut old_ids = vec![usize::MAX; old.nodes.len()];
    for (id, mapped) in old_ids.iter_mut().enumerate() {
        if old.contains(id) {
            *mapped = live;
            live += 1;
        }
    }
    let mut snapshot = ScanTree {
        root: old.root.clone(),
        nodes: Vec::with_capacity(live),
        errors: old.errors.clone(),
        wide_folders: HashMap::new(),
        reclassifications: HashMap::new(),
    };
    for (id, node) in old.nodes.iter().enumerate() {
        if id.is_multiple_of(1024) && stopped() {
            return None;
        }
        let remapped = old_ids[id];
        if remapped == usize::MAX {
            continue;
        }
        snapshot.nodes.push(Node {
            name: node.name.clone(),
            parent: node.parent.map(|parent| old_ids[parent]),
            children: node.children.iter().map(|&child| old_ids[child]).collect(),
            kind: node.kind,
            bytes: node.bytes,
            files: node.files,
        });
        if let Some(sizes) = old.wide_folders.get(&id) {
            snapshot.wide_folders.insert(
                remapped,
                ChildSizes {
                    largest: sizes
                        .largest
                        .iter()
                        .map(|&(child, bytes)| (old_ids[child], bytes))
                        .collect(),
                    nonempty: sizes.nonempty,
                    total: sizes.total,
                },
            );
        }
        if let Some(&revision) = old.reclassifications.get(&id) {
            snapshot.reclassifications.insert(remapped, revision);
        }
    }
    Some(ScanSnapshot {
        scan: ScanHandle::from_snapshot(snapshot, scan),
        old_ids,
    })
}

fn stabilize(old: &ScanTree, fresh: &mut ScanTree, stopped: impl Fn() -> bool) -> (ScanTree, bool) {
    let mut next = old.nodes.len();
    let mut remap = vec![None; fresh.nodes.len()];
    remap[0] = Some(0);
    for (index, node) in fresh.nodes.iter().enumerate() {
        let Some(previous_id) = remap[index].filter(|&id| id < old.nodes.len()) else {
            remap[index] = Some(next);
            next += 1;
            continue;
        };
        let previous = &old.nodes[previous_id];
        if node.children.is_empty() || previous.children.is_empty() {
            continue;
        }
        let names: HashMap<_, _> = previous
            .children
            .iter()
            .map(|&id| (&old.nodes[id].name, id))
            .collect();
        for &child in &node.children {
            remap[child] = names.get(&fresh.nodes[child].name).copied();
        }
    }

    let mut nodes: Vec<_> = old
        .nodes
        .iter()
        .map(|node| removed_node(node.parent))
        .collect();
    nodes.resize_with(next, || removed_node(None));
    let mut changed = next > old.nodes.len();
    let mut wide_folders = HashMap::new();
    let mut revisions = HashMap::new();
    for (index, mut node) in fresh.nodes.drain(..).enumerate() {
        if stopped() {
            break;
        }
        let id = remap[index].unwrap();
        node.parent = node.parent.map(|parent| remap[parent].unwrap());
        for child in &mut node.children {
            *child = remap[*child].unwrap();
        }
        node.children.sort_unstable();
        let mut local_change = true;
        if let Some(previous) = old.nodes.get(id) {
            local_change = previous.kind != node.kind
                || previous.bytes != node.bytes
                || previous.files != node.files
                || previous.children != node.children;
        }
        if let Some(revision) = old.reclassifications.get(&id) {
            *revisions.entry(id).or_default() += revision;
        }
        if local_change {
            changed = true;
            if node.is_dir() {
                *revisions.entry(id).or_default() += 1;
            }
            if let Some(parent) = node.parent {
                *revisions.entry(parent).or_default() += 1;
            }
        }
        nodes[id] = node;
    }
    for (id, node) in nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.children.len() >= WIDE_DIRECTORY)
    {
        let mut sizes = ChildSizes::default();
        for &child in &node.children {
            sizes.increase(child, 0, nodes[child].bytes);
        }
        wide_folders.insert(id, sizes);
    }
    (
        ScanTree {
            root: old.root.clone(),
            nodes,
            errors: std::mem::take(&mut fresh.errors),
            wide_folders,
            reclassifications: revisions,
        },
        changed,
    )
}
