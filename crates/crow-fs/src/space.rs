//! The Space scan: walk a folder or volume once and keep a bounded tree of what
//! takes the space, for the Space view.
//!
//! It follows the same rules as [`crate::sizes::measure`]: nothing is opened (metadata
//! only, so no file is ever downloaded), hard links count once, symlinks are not followed,
//! other volumes are not crossed and a package is one item whose contents count toward
//! its parent's bytes. On top of that it keeps, per folder, the **allocated** bytes next to
//! the logical ones, how many logical bytes are iCloud placeholders, the folder's
//! `largest N` files and one total for the rest, so memory stays bounded on a volume.
//!
//! A scan of `/` skips `/System/Volumes/Data`: on a modern Mac the Data volume (where `~`
//! lives) shows up in `/` through its firmlinks (`/Users`, `/Library`, `/Applications`, ...)
//! and again as a real folder with the same device number, so walking both would count it twice.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::sizes::{Cache, Cancel, Measured};

/// How many files a folder keeps by name; the rest are one total.
pub const TOP_FILES: usize = 50;
/// Below this folder depth (the root is 0) a folder keeps by name only files of at least
/// [`DEEP_MIN_LEAF`] bytes; the rest are the "n smaller files" total. Folders themselves are
/// always all kept, so drilling works everywhere. This is what bounds the tree's memory.
pub const DEEP_DEPTH: usize = 3;
pub const DEEP_MIN_LEAF: u64 = 1_000_000;
/// How many unreadable folders are listed by path (the count itself is exact).
pub const MAX_UNREADABLE_PATHS: usize = 500;
/// How often `scan` reports progress.
pub const PROGRESS_EVERY: Duration = Duration::from_millis(100);
/// The Data volume's mount point: the same folders as the firmlinks in `/`.
const DATA_VOLUME: &str = "/System/Volumes/Data";

/// Sums for a folder's whole subtree (the folder itself is not counted in them, as with
/// [`Measured`]). `logical`, `items`, `folders`, `unreadable` and `hardlinks` are exactly what
/// `sizes::measure` reports for the same folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// Bytes of file contents (`entry.size`).
    pub logical: u64,
    /// Bytes allocated on disk. An estimate: APFS clones and snapshots share blocks.
    pub alloc: u64,
    /// The part of `logical` that is iCloud placeholders (not on this disk).
    pub cloud: u64,
    pub items: u64,
    pub folders: u64,
    pub unreadable: u64,
    pub hardlinks: u64,
}

impl Totals {
    pub fn measured(&self) -> Measured {
        Measured {
            bytes: self.logical,
            items: self.items,
            folders: self.folders,
            unreadable: self.unreadable,
            hardlinks: self.hardlinks,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafKind {
    File,
    Symlink,
    /// A package (`.app`, `.photoslibrary`, ...): one item, all its contents summed.
    Package,
}

/// One of a folder's largest entries that are not folders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leaf {
    pub name: OsString,
    pub kind: LeafKind,
    pub logical: u64,
    pub alloc: u64,
    /// Logical bytes that are an iCloud placeholder.
    pub cloud: u64,
}

/// "n smaller files": everything a folder's top list left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rest {
    pub count: u64,
    pub logical: u64,
    pub alloc: u64,
    pub cloud: u64,
}

impl Rest {
    fn add(&mut self, leaf: &Leaf) {
        self.count += 1;
        self.logical += leaf.logical;
        self.alloc += leaf.alloc;
        self.cloud += leaf.cloud;
    }
}

/// A folder below (or at) the scan root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub name: OsString,
    /// The folder's inode, so the folder-size cache can tell a replaced folder.
    pub inode: u64,
    pub totals: Totals,
    /// Subfolders, largest allocated size first.
    pub children: Vec<Node>,
    /// The largest files (and packages, symlinks) directly in this folder, largest first.
    pub files: Vec<Leaf>,
    /// The directly contained entries that are not in `files`.
    pub rest: Rest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// A folder on another volume (a mount point).
    OtherVolume,
    /// `/System/Volumes/Data` when scanning `/`: counted through the firmlinks instead.
    FirmlinkedData,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub path: PathBuf,
    pub reason: SkipReason,
}

#[derive(Clone, Debug)]
pub struct SpaceTree {
    pub root_path: PathBuf,
    pub root: Node,
    /// Folders that could not be listed (permissions, no Full Disk Access), up to
    /// [`MAX_UNREADABLE_PATHS`]; `root.totals.unreadable` is the exact count.
    pub unreadable: Vec<PathBuf>,
    pub skipped: Vec<Skipped>,
    pub scanned_at: SystemTime,
    pub elapsed: Duration,
}

impl SpaceTree {
    /// Every folder in the tree (the root first) with its measurement, for the folder-size cache.
    /// Folders that contain the skipped firmlinked Data volume are left out: `measure` would count
    /// the Data volume inside them.
    pub fn folder_measures(&self) -> Vec<(PathBuf, u64, Measured)> {
        let firmlink = self.skipped.iter().any(|s| s.reason == SkipReason::FirmlinkedData);
        let mut out = Vec::new();
        let mut stack = vec![(self.root_path.clone(), &self.root)];
        while let Some((path, node)) = stack.pop() {
            if !(firmlink && Path::new(DATA_VOLUME).starts_with(&path)) {
                out.push((path.clone(), node.inode, node.totals.measured()));
            }
            for child in &node.children {
                stack.push((path.join(&child.name), child));
            }
        }
        out
    }

    /// Put the `limit` largest folders' logical totals into `cache` as fresh measurements.
    /// (A volume has far more folders than the cache keeps, so the biggest win.)
    pub fn feed(&self, cache: &mut Cache, event_id: u64, now: u64, limit: usize) {
        let mut all = self.folder_measures();
        all.sort_by(|a, b| b.2.bytes.cmp(&a.2.bytes).then_with(|| a.0.cmp(&b.0)));
        for (path, inode, measured) in all.into_iter().take(limit) {
            cache.insert(&path, inode, &measured, event_id, now);
        }
    }

    /// The node at `path` (the root or a folder below it), if the tree has it.
    pub fn node(&self, path: &Path) -> Option<&Node> {
        let rest = path.strip_prefix(&self.root_path).ok()?;
        let mut node = &self.root;
        for part in rest.components() {
            node = node.children.iter().find(|child| child.name == part.as_os_str())?;
        }
        Some(node)
    }
}

/// Whether a change at `path` should leave a finished scan alone: caches, logs and system
/// scratch space change all the time without meaning that anything the user keeps has moved.
/// `quiet` are further folders (Crow's own config, state and cache folders).
pub fn is_quiet_change(path: &Path, home: &Path, quiet: &[PathBuf]) -> bool {
    const SYSTEM: [&str; 6] = [
        "/private/var",
        "/var",
        "/Library/Caches",
        "/Library/Logs",
        "/System/Volumes/Data/private/var",
        "/private/tmp",
    ];
    const IN_HOME: [&str; 2] = ["Library/Caches", "Library/Logs"];
    SYSTEM.iter().any(|dir| path.starts_with(dir))
        || IN_HOME.iter().any(|dir| path.starts_with(home.join(dir)))
        || quiet.iter().any(|dir| path.starts_with(dir))
}

/// A snapshot of a running scan, about every [`PROGRESS_EVERY`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub folders: u64,
    pub items: u64,
    pub logical: u64,
    pub alloc: u64,
    /// The root's subfolders in the order the directory listed them: finished ones with their
    /// totals, the one being walked with what it has so far, the rest with zeros.
    pub children: Vec<ChildProgress>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildProgress {
    pub name: OsString,
    pub logical: u64,
    pub alloc: u64,
    pub cloud: u64,
    pub done: bool,
}

// ---- the walk ---------------------------------------------------------------------------

/// One directory entry, the same from the bulk listing and the portable one.
struct Item {
    name: OsString,
    kind: ItemKind,
    finder_flags: u16,
    dev: u64,
    fileid: u64,
    nlink: u32,
    size: u64,
    alloc: u64,
    dataless: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    File,
    Symlink,
    Dir,
}

/// What a hard link occupied when it was first counted.
struct Link {
    logical: u64,
    alloc: u64,
    cloud: u64,
    /// Entries seen with this inode inside the subtree.
    count: u32,
}

/// A subtree's totals while it is built, with the hard links it has counted (only files with
/// more than one link are kept), so two subtrees that share a link count its bytes once
/// when they merge, exactly as `measure` of the parent would.
#[derive(Default)]
struct Acc {
    t: Totals,
    links: HashMap<(u64, u64), Link>,
}

impl Acc {
    fn file(&mut self, item: &Item, count: bool) {
        if count {
            self.t.items += 1;
        }
        let cloud = if item.dataless { item.size } else { 0 };
        if item.nlink > 1 {
            match self.links.entry((item.dev, item.fileid)) {
                std::collections::hash_map::Entry::Occupied(mut seen) => {
                    seen.get_mut().count += 1;
                    self.t.hardlinks += 1;
                    return;
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(Link { logical: item.size, alloc: item.alloc, cloud, count: 1 });
                }
            }
        }
        self.t.logical += item.size;
        self.t.alloc += item.alloc;
        self.t.cloud += cloud;
    }

    fn symlink(&mut self, item: &Item, count: bool) {
        if count {
            self.t.items += 1;
        }
        self.t.logical += item.size;
        self.t.alloc += item.alloc;
    }

    fn merge(&mut self, mut child: Acc) {
        self.t.logical += child.t.logical;
        self.t.alloc += child.t.alloc;
        self.t.cloud += child.t.cloud;
        self.t.items += child.t.items;
        self.t.folders += child.t.folders;
        self.t.unreadable += child.t.unreadable;
        self.t.hardlinks += child.t.hardlinks;
        if self.links.len() < child.links.len() {
            std::mem::swap(&mut self.links, &mut child.links);
        }
        for (key, link) in child.links {
            match self.links.entry(key) {
                std::collections::hash_map::Entry::Occupied(mut seen) => {
                    // Both subtrees counted this file's bytes once: one of them goes.
                    seen.get_mut().count += link.count;
                    self.t.logical -= link.logical;
                    self.t.alloc -= link.alloc;
                    self.t.cloud -= link.cloud;
                    self.t.hardlinks += 1;
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(link);
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Folder,
    Package,
    /// Inside a package: bytes count, items and folders do not, and there are no nodes.
    InPackage,
}

struct Frame {
    path: PathBuf,
    name: OsString,
    inode: u64,
    kind: Kind,
    acc: Acc,
    children: Vec<Node>,
    pool: Vec<Leaf>,
    rest: Rest,
    /// Subfolders still to visit, last first (so they pop in listing order).
    pending: Vec<(PathBuf, OsString, u64, Kind)>,
    /// The listing order of this frame's subfolders (for the root's progress).
    order: Vec<OsString>,
    listed: bool,
    depth: usize,
}

impl Frame {
    fn new(path: PathBuf, name: OsString, inode: u64, kind: Kind, depth: usize) -> Self {
        Self {
            depth,
            path,
            name,
            inode,
            kind,
            acc: Acc::default(),
            children: Vec::new(),
            pool: Vec::new(),
            rest: Rest::default(),
            pending: Vec::new(),
            order: Vec::new(),
            listed: false,
        }
    }

    fn keep_leaf(&mut self, leaf: Leaf, top: usize, deep_min: u64) {
        if self.depth > DEEP_DEPTH && leaf.logical.max(leaf.cloud) < deep_min {
            self.rest.add(&leaf);
            return;
        }
        self.pool.push(leaf);
        if self.pool.len() > top.saturating_mul(4).max(64) {
            self.trim(top);
        }
    }

    fn trim(&mut self, top: usize) {
        self.pool.sort_by(|a, b| b.logical.cmp(&a.logical).then_with(|| a.name.cmp(&b.name)));
        for leaf in self.pool.drain(top.min(self.pool.len())..) {
            self.rest.add(&leaf);
        }
    }
}

struct Scan<'a> {
    root_dev: u64,
    /// Scanning `/`: the Data volume's own mount point is skipped.
    skip_data: bool,
    top: usize,
    deep_min: u64,
    cancel: &'a Cancel,
    skipped: Vec<Skipped>,
    unreadable: Vec<PathBuf>,
}

/// Scan `root`. `None` when cancelled or when the root itself cannot be listed (a subfolder
/// that cannot be is counted in `unreadable` and listed in the tree's `unreadable` paths).
/// `progress` is called about every [`PROGRESS_EVERY`] from this thread.
pub fn scan(root: &Path, cancel: &Cancel, progress: &mut dyn FnMut(&Progress)) -> Option<SpaceTree> {
    scan_with(root, TOP_FILES, cancel, progress)
}

pub fn scan_with(
    root: &Path,
    top_files: usize,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&Progress),
) -> Option<SpaceTree> {
    scan_impl(root, top_files, cancel, progress, PROGRESS_EVERY, None)
}

/// `scan_with` with the report interval and the root's device number settable, for tests.
fn scan_impl(
    root: &Path,
    top_files: usize,
    cancel: &Cancel,
    progress: &mut dyn FnMut(&Progress),
    every: Duration,
    root_dev: Option<u64>,
) -> Option<SpaceTree> {
    use std::os::unix::fs::MetadataExt;
    let started = Instant::now();
    if cancel.is_cancelled() {
        return None;
    }
    let meta = std::fs::symlink_metadata(root).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let mut scan = Scan {
        root_dev: root_dev.unwrap_or_else(|| meta.dev()),
        skip_data: root == Path::new("/"),
        top: top_files.max(1),
        deep_min: DEEP_MIN_LEAF,
        cancel,
        skipped: Vec::new(),
        unreadable: Vec::new(),
    };
    let name = root.file_name().map(OsString::from).unwrap_or_else(|| OsString::from("/"));
    let mut stack = vec![Frame::new(root.to_path_buf(), name, meta.ino(), Kind::Folder, 0)];
    let mut last_report = Instant::now();
    let mut seen = (0u64, 0u64, 0u64, 0u64); // folders, items, logical, alloc: finished and walked so far
    let mut done_root: Option<Node> = None;
    while !stack.is_empty() {
        if cancel.is_cancelled() {
            return None;
        }
        let at = stack.len() - 1;
        if !stack[at].listed {
            let root_frame = at == 0;
            if !scan.list(&mut stack[at], root_frame) {
                return None;
            }
            seen.0 += 1;
            if last_report.elapsed() >= every {
                last_report = Instant::now();
                seen.1 = stack.iter().map(|f| f.acc.t.items).sum();
                seen.2 = stack.iter().map(|f| f.acc.t.logical).sum();
                seen.3 = stack.iter().map(|f| f.acc.t.alloc).sum();
                progress(&snapshot(&stack, seen));
            }
        }
        let top = stack.last_mut().expect("non-empty");
        if let Some((path, name, inode, kind)) = top.pending.pop() {
            let depth = top.depth + 1;
            stack.push(Frame::new(path, name, inode, kind, depth));
            continue;
        }
        let frame = stack.pop().expect("non-empty");
        let (acc, leaf_or_node) = scan.finish(frame);
        match stack.last_mut() {
            Some(parent) => {
                parent.acc.merge(acc);
                match leaf_or_node {
                    Finished::Node(node) => parent.children.push(node),
                    Finished::Leaf(leaf) => parent.keep_leaf(leaf, scan.top, scan.deep_min),
                    Finished::Merged => {}
                }
            }
            None => {
                if let Finished::Node(mut node) = leaf_or_node {
                    node.totals = acc.t;
                    done_root = Some(node);
                }
            }
        }
    }
    let mut root_node = done_root?;
    sort_tree(&mut root_node);
    let mut skipped = scan.skipped;
    skipped.sort_by(|a, b| a.path.cmp(&b.path));
    Some(SpaceTree {
        root_path: root.to_path_buf(),
        root: root_node,
        unreadable: scan.unreadable,
        skipped,
        scanned_at: SystemTime::now(),
        elapsed: started.elapsed(),
    })
}

enum Finished {
    Node(Node),
    Leaf(Leaf),
    Merged,
}

fn snapshot(stack: &[Frame], seen: (u64, u64, u64, u64)) -> Progress {
    let mut children: Vec<ChildProgress> = Vec::new();
    let root = &stack[0];
    for name in &root.order {
        let done = root.children.iter().find(|c| &c.name == name);
        children.push(match done {
            Some(node) => ChildProgress {
                name: name.clone(),
                logical: node.totals.logical,
                alloc: node.totals.alloc,
                cloud: node.totals.cloud,
                done: true,
            },
            None => ChildProgress { name: name.clone(), logical: 0, alloc: 0, cloud: 0, done: false },
        });
    }
    if let Some(current) = stack.get(1) {
        let (mut logical, mut alloc, mut cloud) = (0, 0, 0);
        for frame in &stack[1..] {
            logical += frame.acc.t.logical;
            alloc += frame.acc.t.alloc;
            cloud += frame.acc.t.cloud;
        }
        if let Some(entry) = children.iter_mut().find(|c| c.name == current.name) {
            entry.logical = logical;
            entry.alloc = alloc;
            entry.cloud = cloud;
        }
    }
    Progress { folders: seen.0, items: seen.1, logical: seen.2, alloc: seen.3, children }
}

fn sort_tree(root: &mut Node) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        node.children.sort_by(|a, b| {
            b.totals
                .alloc
                .cmp(&a.totals.alloc)
                .then_with(|| b.totals.logical.cmp(&a.totals.logical))
                .then_with(|| a.name.cmp(&b.name))
        });
        for child in &mut node.children {
            stack.push(child);
        }
    }
}

impl Scan<'_> {
    /// List one folder into its frame. `false`: cancelled.
    fn list(&mut self, frame: &mut Frame, root: bool) -> bool {
        frame.listed = true;
        let count = frame.kind == Kind::Folder;
        let mut stopped = false;
        let dir = frame.path.clone();
        let result = list_items(&dir, &mut |items| {
            for item in items {
                if self.cancel.is_cancelled() {
                    stopped = true;
                    return false;
                }
                self.entry(frame, item, count);
            }
            true
        });
        if stopped {
            return false;
        }
        if result.is_err() {
            // A subfolder that cannot be listed is partial, not fatal; the root has nothing to scan.
            if root {
                return false;
            }
            frame.acc.t.unreadable += 1;
            if self.unreadable.len() < MAX_UNREADABLE_PATHS {
                self.unreadable.push(frame.path.clone());
            }
        }
        frame.pending.reverse();
        true
    }

    fn entry(&mut self, frame: &mut Frame, item: Item, count: bool) {
        if item.dev != self.root_dev {
            if item.kind == ItemKind::Dir {
                self.skipped.push(Skipped { path: frame.path.join(&item.name), reason: SkipReason::OtherVolume });
            }
            return;
        }
        match item.kind {
            ItemKind::Symlink => {
                frame.acc.symlink(&item, count);
                if frame.kind == Kind::Folder {
                    let leaf = leaf_of(&item, LeafKind::Symlink);
                    frame.keep_leaf(leaf, self.top, self.deep_min);
                }
            }
            ItemKind::Dir => {
                let path = frame.path.join(&item.name);
                if self.skip_data && path == Path::new(DATA_VOLUME) {
                    self.skipped.push(Skipped { path, reason: SkipReason::FirmlinkedData });
                    return;
                }
                let kind = match frame.kind {
                    Kind::Folder
                        if crate::packages::Package::resolve(&path, item.finder_flags)
                            != crate::packages::Package::Ordinary =>
                    {
                        Kind::Package
                    }
                    Kind::Folder => Kind::Folder,
                    Kind::Package | Kind::InPackage => Kind::InPackage,
                };
                if count {
                    frame.acc.t.folders += 1;
                    frame.acc.t.items += 1;
                }
                if frame.kind == Kind::Folder {
                    frame.order.push(item.name.clone());
                }
                frame.pending.push((path, item.name, item.fileid, kind));
            }
            ItemKind::File => {
                frame.acc.file(&item, count);
                if frame.kind == Kind::Folder {
                    let leaf = leaf_of(&item, LeafKind::File);
                    frame.keep_leaf(leaf, self.top, self.deep_min);
                }
            }
        }
    }

    fn finish(&mut self, mut frame: Frame) -> (Acc, Finished) {
        match frame.kind {
            Kind::Folder => {
                frame.trim(self.top);
                let acc = std::mem::take(&mut frame.acc);
                let node = Node {
                    name: frame.name,
                    inode: frame.inode,
                    totals: acc.t.clone(),
                    children: frame.children,
                    files: frame.pool,
                    rest: frame.rest,
                };
                (acc, Finished::Node(node))
            }
            Kind::Package => {
                let leaf = Leaf {
                    name: frame.name,
                    kind: LeafKind::Package,
                    logical: frame.acc.t.logical,
                    alloc: frame.acc.t.alloc,
                    cloud: frame.acc.t.cloud,
                };
                (std::mem::take(&mut frame.acc), Finished::Leaf(leaf))
            }
            Kind::InPackage => (std::mem::take(&mut frame.acc), Finished::Merged),
        }
    }
}

fn leaf_of(item: &Item, kind: LeafKind) -> Leaf {
    Leaf {
        name: item.name.clone(),
        kind,
        logical: item.size,
        alloc: item.alloc,
        cloud: if item.dataless && kind == LeafKind::File { item.size } else { 0 },
    }
}

// ---- listing ----------------------------------------------------------------------------

/// Read `dir`, handing entries over in batches. Volumes without `getattrlistbulk` (SMB, NFS,
/// FUSE) are read the portable way.
fn list_items(dir: &Path, on_batch: &mut dyn FnMut(Vec<Item>) -> bool) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let mut started = false;
        let result = crate::listing::list_raw_alloc(dir, &mut |raw| {
            started = true;
            let items = raw
                .into_iter()
                .map(|entry| Item {
                    kind: if entry.is_symlink() {
                        ItemKind::Symlink
                    } else if entry.is_real_dir() {
                        ItemKind::Dir
                    } else {
                        ItemKind::File
                    },
                    dev: entry.dev,
                    fileid: entry.fileid,
                    nlink: entry.nlink,
                    size: entry.size,
                    alloc: entry.alloc,
                    dataless: crate::cloud::dataless_flags(entry.flags),
                    finder_flags: entry.finder_flags,
                    name: entry.name,
                })
                .collect();
            on_batch(items)
        });
        match result {
            Err(e) if crate::listing::is_unsupported(&e) && !started => {}
            other => return other,
        }
    }
    portable_items(dir, on_batch)
}

fn portable_items(dir: &Path, on_batch: &mut dyn FnMut(Vec<Item>) -> bool) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut items = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
        let kind = meta.file_type();
        items.push(Item {
            name: entry.file_name(),
            kind: if kind.is_symlink() {
                ItemKind::Symlink
            } else if kind.is_dir() {
                ItemKind::Dir
            } else {
                ItemKind::File
            },
            dev: meta.dev(),
            fileid: meta.ino(),
            nlink: meta.nlink() as u32,
            size: if kind.is_dir() { 0 } else { meta.len() },
            alloc: if kind.is_dir() { 0 } else { meta.blocks() * 512 },
            dataless: crate::cloud::dataless_metadata(&meta),
            finder_flags: if kind.is_dir() { crate::listing::finder_flags(&entry.path()) } else { 0 },
        });
    }
    on_batch(items);
    Ok(())
}

#[cfg(test)]
mod tests;
