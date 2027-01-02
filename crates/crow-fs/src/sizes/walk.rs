//! The walk behind a folder's size: folder by folder, on a few threads once the tree
//! turns out to be big, adding each folder up when everything below it is in.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::index::{Index, MAX_LINKS, Subtree, WalkId};
use super::{Cancel, Measured};

/// A walk reads this many folders on its own thread before it calls in the others.
const ALONE: usize = 64;
/// At most this many threads for one big walk (and no more than a third of the cores).
const MAX_THREADS: usize = 6;
/// Work (see [`listing_cost`]) below a folder that makes it worth a place in the index.
const KEEP_COST: u64 = 32;
/// In a folder that keeps changing and holds this many folders, each of those gets its
/// own place: together they cost more to read again than one change is worth.
const CROWD: usize = 16;
/// Clock and file system disagree by less than this many seconds.
const CLOCK_SLACK: i64 = 2;

/// Reading a folder costs about as much as reading this many of its entries.
fn listing_cost(entries: u64) -> u64 {
    1 + entries / 64
}

/// What tells a folder from another one at the same path, and from itself before a move.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Stamp {
    inode: u64,
    changed: (i64, i64),
}

impl Stamp {
    pub(super) fn of(meta: &std::fs::Metadata) -> Self {
        Self { inode: meta.ino(), changed: (meta.ctime(), meta.ctime_nsec()) }
    }
}

/// A file with other names that were not all seen yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Link {
    size: u64,
    names: u32,
    seen: u32,
    /// When the file last changed, which includes getting another name.
    changed: (i64, i64),
}

/// A folder's sums as if it were the root of the walk, with the hard links whose other
/// names are elsewhere: two folders that share a file count its bytes once when they merge.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Tally {
    pub(super) measured: Measured,
    pub(super) links: HashMap<u64, Link>,
}

impl Tally {
    fn file(&mut self, inode: u64, names: u32, size: u64, changed: (i64, i64)) {
        self.measured.items += 1;
        self.measured.bytes += size;
        if names > 1 {
            self.link(inode, Link { size, names, seen: 1, changed });
        }
    }

    /// Add a link whose bytes are already in the sum.
    fn link(&mut self, inode: u64, link: Link) {
        let mut slot = match self.links.entry(inode) {
            Entry::Vacant(slot) => {
                slot.insert(link);
                return;
            }
            Entry::Occupied(slot) => slot,
        };
        let known = slot.get_mut();
        // One of the two goes: the older look at the file.
        let older =
            if link.changed >= known.changed { std::mem::replace(&mut known.size, link.size) } else { link.size };
        self.measured.bytes = self.measured.bytes.saturating_sub(older);
        self.measured.hardlinks += 1;
        known.names = known.names.max(link.names);
        known.changed = known.changed.max(link.changed);
        known.seen += link.seen;
        if known.seen >= known.names {
            slot.remove();
        }
    }

    /// Add a subfolder. A package is one item, whatever is inside.
    fn add(&mut self, child: Tally, package: bool) {
        let sums = child.measured;
        self.measured.bytes += sums.bytes;
        self.measured.items += 1;
        self.measured.folders += 1;
        if !package {
            self.measured.items += sums.items;
            self.measured.folders += sums.folders;
        }
        self.measured.unreadable += sums.unreadable;
        self.measured.hardlinks += sums.hardlinks;
        let mut links = child.links;
        if self.links.len() < links.len() {
            std::mem::swap(&mut self.links, &mut links);
        }
        for (inode, link) in links {
            self.link(inode, link);
        }
    }
}

struct Subfolder {
    path: PathBuf,
    package: bool,
    stamp: Stamp,
}

/// What one folder holds itself.
#[derive(Default)]
struct Listing {
    tally: Tally,
    entries: u64,
    subfolders: Vec<Subfolder>,
}

/// A folder whose subfolders are still being measured.
struct Node {
    path: PathBuf,
    package: bool,
    stamp: Stamp,
    /// Goes into the index however small it is.
    keep: bool,
    parent: Option<Arc<Node>>,
    sum: Mutex<Sum>,
}

#[derive(Default)]
struct Sum {
    tally: Tally,
    /// What reading this folder again would cost, without the subfolders in the index.
    cost: u64,
    /// The earliest look at the disk any part of the sum comes from.
    oldest: i64,
    waiting: usize,
}

/// One measurement, set up by the builder methods and started by `run`.
pub(super) struct Walk<'a> {
    cancel: &'a Cancel,
    index: Option<&'a Mutex<Index>>,
    device: Option<u64>,
    portable: bool,
    on_dir: Option<&'a (dyn Fn(&Path) + Sync)>,
}

/// The state the threads of one pass share.
struct Pass<'a> {
    walk: &'a Walk<'a>,
    device: u64,
    started: i64,
    /// The index's id for this pass, which collects what changes meanwhile.
    id: Option<WalkId>,
    /// Indexed subfolders count only if looked at after this.
    newer_than: i64,
    failed: AtomicBool,
    result: Mutex<Option<Sum>>,
}

impl<'a> Walk<'a> {
    pub(super) fn new(cancel: &'a Cancel) -> Self {
        Self { cancel, index: None, device: None, portable: false, on_dir: None }
    }

    pub(super) fn indexed(mut self, index: &'a Mutex<Index>) -> Self {
        self.index = Some(index);
        self
    }

    /// Pretend the root is on this device.
    #[cfg(test)]
    pub(super) fn device(mut self, device: u64) -> Self {
        self.device = Some(device);
        self
    }

    /// Read folders without `getattrlistbulk`.
    #[cfg(test)]
    pub(super) fn portable(mut self) -> Self {
        self.portable = true;
        self
    }

    /// Called with every folder before it is read.
    #[cfg(test)]
    pub(super) fn on_dir(mut self, hook: &'a (dyn Fn(&Path) + Sync)) -> Self {
        self.on_dir = Some(hook);
        self
    }

    pub(super) fn run(&self, root: &Path) -> Option<Measured> {
        let sum = self.pass(root, i64::MIN)?;
        let newest_link = sum.tally.links.values().map(|link| link.changed.0).max();
        let Some(newest_link) = newest_link.map(|at| at + CLOCK_SLACK).filter(|at| *at >= sum.oldest) else {
            return Some(sum.tally.measured);
        };
        // A file got another name after an indexed folder was looked at. macOS reports
        // only the folder of the new name, so that folder may hold the old one and count
        // the bytes as its own. Look again at every folder that could.
        Some(self.pass(root, newest_link)?.tally.measured)
    }

    fn pass(&self, root: &Path, newer_than: i64) -> Option<Sum> {
        if self.cancel.is_cancelled() {
            return None;
        }
        let meta = std::fs::symlink_metadata(root).ok()?;
        if !meta.is_dir() {
            return None;
        }
        let pass = Pass {
            walk: self,
            device: self.device.unwrap_or(meta.dev()),
            started: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_secs() as i64),
            id: self.index.map(|index| lock(index).begin()),
            newer_than,
            failed: AtomicBool::new(false),
            result: Mutex::new(None),
        };
        let stamp = Stamp::of(&meta);
        let root = Arc::new(Node {
            path: root.to_path_buf(),
            package: false,
            stamp,
            keep: true,
            parent: None,
            sum: Mutex::default(),
        });
        pass.measure(root);
        if let (Some(index), Some(id)) = (self.index, pass.id) {
            lock(index).end(id);
        }
        pass.result.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Pass<'_> {
    fn measure(&self, root: Arc<Node>) {
        if self.reuse_root(&root) {
            return;
        }
        let mut pending = vec![root];
        for _ in 0..ALONE {
            let Some(node) = pending.pop() else { return };
            pending.extend(self.visit(node).into_iter().rev());
        }
        if pending.is_empty() {
            return;
        }
        with_helpers(|pool| match pool {
            Some(pool) => pool.scope(|scope| pending.into_iter().for_each(|node| self.spawn(scope, node))),
            None => {
                while let Some(node) = pending.pop() {
                    pending.extend(self.visit(node).into_iter().rev());
                }
            }
        });
    }

    fn spawn<'s>(&'s self, scope: &rayon::Scope<'s>, node: Arc<Node>) {
        scope.spawn(move |scope| {
            for child in self.visit(node) {
                self.spawn(scope, child);
            }
        });
    }

    fn reuse_root(&self, root: &Node) -> bool {
        let Some(index) = self.walk.index else { return false };
        let Some(known) = root.path.to_str().and_then(|path| lock(index).reuse(path, root.stamp, self.newer_than))
        else {
            return false;
        };
        *lock(&self.result) = Some(Sum { tally: known.tally, oldest: known.oldest, ..Sum::default() });
        true
    }

    /// Read one folder; returns the subfolders still to read.
    fn visit(&self, node: Arc<Node>) -> Vec<Arc<Node>> {
        if let Some(hook) = self.walk.on_dir {
            hook(&node.path);
        }
        if self.failed.load(Ordering::Relaxed) || self.walk.cancel.is_cancelled() {
            return Vec::new();
        }
        let listing = match list(&node.path, self.device, self.walk.portable, self.walk.cancel) {
            Ok(Some(listing)) => listing,
            Ok(None) => return Vec::new(),
            // A subfolder that cannot be listed is partial, not fatal; the root
            // itself has nothing to measure.
            Err(_) if node.parent.is_none() => {
                self.failed.store(true, Ordering::Relaxed);
                return Vec::new();
            }
            Err(_) => Listing {
                tally: Tally { measured: Measured { unreadable: 1, ..Measured::default() }, ..Tally::default() },
                ..Listing::default()
            },
        };
        let mut sum =
            Sum { tally: listing.tally, cost: listing_cost(listing.entries), oldest: self.started, waiting: 0 };
        let mut unknown = Vec::new();
        let mut busy = false;
        if let Some(index) = self.walk.index
            && !listing.subfolders.is_empty()
        {
            let mut known = Vec::new();
            let mut index = lock(index);
            busy = listing.subfolders.len() >= CROWD && node.path.to_str().is_some_and(|path| index.is_busy(path));
            for sub in listing.subfolders {
                match sub.path.to_str().and_then(|path| index.reuse(path, sub.stamp, self.newer_than)) {
                    Some(subtree) => known.push((subtree, sub.package)),
                    None => unknown.push(sub),
                }
            }
            drop(index);
            for (subtree, package) in known {
                sum.oldest = sum.oldest.min(subtree.oldest);
                sum.tally.add(subtree.tally, package);
            }
        } else {
            unknown = listing.subfolders;
        }
        sum.waiting = unknown.len();
        let done = unknown.is_empty();
        *lock(&node.sum) = sum;
        if done {
            self.finish(node);
            return Vec::new();
        }
        unknown
            .into_iter()
            .map(|sub| {
                Arc::new(Node {
                    path: sub.path,
                    package: sub.package,
                    stamp: sub.stamp,
                    keep: busy,
                    parent: Some(node.clone()),
                    sum: Mutex::default(),
                })
            })
            .collect()
    }

    /// Everything below `node` is in: hand the sum to its parent, and on up.
    fn finish(&self, mut node: Arc<Node>) {
        loop {
            let mut sum = std::mem::take(&mut *lock(&node.sum));
            if (sum.cost >= KEEP_COST || node.keep) && self.keep(&node, &sum) {
                sum.cost = 0;
            }
            let Some(parent) = node.parent.clone() else {
                *lock(&self.result) = Some(sum);
                return;
            };
            let mut above = lock(&parent.sum);
            above.tally.add(sum.tally, node.package);
            above.cost += sum.cost;
            above.oldest = above.oldest.min(sum.oldest);
            above.waiting -= 1;
            if above.waiting > 0 {
                return;
            }
            drop(above);
            node = parent;
        }
    }

    /// Put a finished folder into the index. One with unreadable folders stays out:
    /// permissions can be granted later without any change on the disk.
    fn keep(&self, node: &Node, sum: &Sum) -> bool {
        let (Some(index), Some(id)) = (self.walk.index, self.id) else { return false };
        if sum.tally.measured.unreadable > 0 || sum.tally.links.len() > MAX_LINKS {
            return false;
        }
        let Some(path) = node.path.to_str() else { return false };
        let subtree = Subtree::new(sum.tally.clone(), node.stamp, sum.oldest);
        lock(index).keep(id, path, subtree)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The calling thread's own helpers, so a small walk on one worker never queues behind
/// a big one on another.
fn with_helpers(run: impl FnOnce(Option<&rayon::ThreadPool>)) {
    thread_local! {
        static HELPERS: OnceCell<Option<rayon::ThreadPool>> = const { OnceCell::new() };
    }
    HELPERS.with(|helpers| {
        run(helpers
            .get_or_init(|| {
                let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
                rayon::ThreadPoolBuilder::new()
                    .num_threads((cores / 3).clamp(2, MAX_THREADS))
                    .thread_name(|index| format!("crow-walk-{index}"))
                    .start_handler(|_| super::set_low_qos())
                    .build()
                    .ok()
            })
            .as_ref())
    });
}

/// `None`: cancelled. Volumes without `getattrlistbulk` (SMB, NFS, FUSE) are read
/// the portable way instead of counting every folder on them unreadable.
fn list(dir: &Path, device: u64, portable: bool, cancel: &Cancel) -> std::io::Result<Option<Listing>> {
    #[cfg(target_os = "macos")]
    if !portable {
        match list_bulk(dir, device, cancel) {
            Err(error) if crate::listing::is_unsupported(&error) => {}
            result => return result,
        }
    }
    let _ = portable;
    list_portable(dir, device, cancel)
}

#[cfg(target_os = "macos")]
fn list_bulk(dir: &Path, device: u64, cancel: &Cancel) -> std::io::Result<Option<Listing>> {
    use crate::packages::Package;
    let mut listing = Listing::default();
    let mut stopped = false;
    crate::listing::list_raw(dir, false, &mut |batch| {
        if cancel.is_cancelled() {
            stopped = true;
            return false;
        }
        for entry in batch {
            listing.entries += 1;
            if entry.dev != device {
                continue;
            }
            if entry.is_symlink() {
                listing.tally.file(entry.fileid, 1, entry.size, (0, 0));
            } else if entry.is_real_dir() {
                let path = entry.path();
                let package = Package::resolve(&path, entry.finder_flags) != Package::Ordinary;
                let stamp = Stamp { inode: entry.fileid, changed: entry.changed };
                listing.subfolders.push(Subfolder { path, package, stamp });
            } else {
                listing.tally.file(entry.fileid, entry.nlink, entry.size, entry.changed);
            }
        }
        true
    })?;
    Ok((!stopped).then_some(listing))
}

fn list_portable(dir: &Path, device: u64, cancel: &Cancel) -> std::io::Result<Option<Listing>> {
    let mut listing = Listing::default();
    for entry in std::fs::read_dir(dir)? {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        listing.entries += 1;
        let Ok((path, meta)) = entry.and_then(|entry| {
            let path = entry.path();
            std::fs::symlink_metadata(&path).map(|meta| (path, meta))
        }) else {
            listing.tally.measured.unreadable += 1;
            continue;
        };
        if meta.dev() != device {
            continue;
        }
        if meta.is_symlink() {
            listing.tally.file(meta.ino(), 1, meta.len(), (0, 0));
        } else if meta.is_dir() {
            let package = crate::listing::read_package_path(&path);
            listing.subfolders.push(Subfolder { path, package, stamp: Stamp::of(&meta) });
        } else {
            listing.tally.file(meta.ino(), meta.nlink() as u32, meta.len(), (meta.ctime(), meta.ctime_nsec()));
        }
    }
    Ok(Some(listing))
}
