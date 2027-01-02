//! The index that makes a second walk cheap: the sums of the folders a walk finished,
//! spaced so that each stands for a few dozen folders. A change drops the folder it
//! happened in and the ones above; the next walk reads those again and takes
//! everything beside them from here.
//!
//! An entry is either right or gone, never "stale": what the Size column shows
//! meanwhile is the [`Cache`](super::Cache)'s business.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use super::Measured;
use super::walk::{Stamp, Tally};

const VERSION: u32 = 1;
/// The least recently used entries beyond this go.
const MAX_SUBTREES: usize = 50_000;
const MAX_BUSY: usize = 10_000;
/// A folder with more hard links into other folders is not kept: walks read through it.
/// Cargo's build folders have tens of thousands.
pub(super) const MAX_LINKS: usize = 100_000;
/// One with more than this stays in memory but out of the file, which would grow by megabytes.
const MAX_SAVED_LINKS: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Subtree {
    pub(super) tally: Tally,
    stamp: Stamp,
    /// The earliest look at the disk (Unix seconds) this sum comes from.
    pub(super) oldest: i64,
    used: u64,
}

impl Subtree {
    pub(super) fn new(tally: Tally, stamp: Stamp, oldest: i64) -> Self {
        Self { tally, stamp, oldest, used: 0 }
    }
}

pub(super) type WalkId = u64;

/// What changed while a walk ran: its sums for these folders may miss it.
#[derive(Clone, Debug, Default)]
struct Missed {
    folders: HashSet<String>,
    subtrees: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Index {
    version: u32,
    /// The event history up to here is in the index.
    last_event_id: u64,
    volume_uuid: Option<String>,
    /// Keyed by text, not `Path`: comparing paths by component is several times slower.
    #[serde(serialize_with = "small_subtrees")]
    subtrees: BTreeMap<String, Subtree>,
    clock: u64,
    #[serde(skip)]
    walks: HashMap<WalkId, Missed>,
    /// Folders a change has dropped from here before: likely to change again.
    #[serde(skip)]
    busy: HashSet<String>,
}

impl Default for Index {
    fn default() -> Self {
        Self {
            version: VERSION,
            last_event_id: 0,
            volume_uuid: None,
            subtrees: BTreeMap::new(),
            clock: 0,
            walks: HashMap::new(),
            busy: HashSet::new(),
        }
    }
}

impl Index {
    /// Read `path`; a missing, malformed or other version's file is an empty index.
    /// Entries whose folder was replaced or moved meanwhile are left out.
    pub fn load(path: &Path) -> Self {
        let mut index = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .filter(|index| index.version == VERSION)
            .unwrap_or_default();
        index.subtrees.retain(|path, subtree| {
            std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && Stamp::of(&meta) == subtree.stamp)
        });
        index
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        super::cache::write_json(self, path)
    }

    /// Take over the index loaded from disk, which the running one has nothing newer than.
    pub fn absorb_loaded(&mut self, loaded: Index) {
        let (walks, clock) = (std::mem::take(&mut self.walks), self.clock.max(loaded.clock));
        let busy = std::mem::take(&mut self.busy);
        let measured = std::mem::take(&mut self.subtrees);
        *self = loaded;
        self.subtrees.extend(measured);
        self.walks = walks;
        self.busy = busy;
        self.clock = clock;
    }

    pub fn len(&self) -> usize {
        self.subtrees.len()
    }

    pub fn is_empty(&self) -> bool {
        self.subtrees.is_empty()
    }

    pub fn last_event_id(&self) -> u64 {
        self.last_event_id
    }

    pub fn set_last_event_id(&mut self, id: u64) {
        self.last_event_id = id;
    }

    pub fn volume_uuid(&self) -> Option<&str> {
        self.volume_uuid.as_deref()
    }

    pub fn set_volume_uuid(&mut self, uuid: Option<String>) {
        self.volume_uuid = uuid;
    }

    /// Forget everything: the events that would have kept it right are lost.
    pub fn clear(&mut self) {
        self.apply(&[(PathBuf::from("/"), true)]);
    }

    /// Something changed in these folders (`true`: or anywhere below them).
    pub fn apply(&mut self, changes: &[(PathBuf, bool)]) {
        let mut seen: HashSet<&str> = HashSet::new();
        for (path, subtree) in changes {
            // Not text: no entry has that name, but the folders above do.
            for ancestor in path.ancestors().filter_map(Path::to_str) {
                let ancestor = trimmed(ancestor);
                if !seen.insert(ancestor) {
                    break;
                }
                if let Some((path, _)) = self.subtrees.remove_entry(ancestor)
                    && self.busy.len() < MAX_BUSY
                {
                    self.busy.insert(path);
                }
                for missed in self.walks.values_mut() {
                    missed.folders.insert(ancestor.to_owned());
                }
            }
            if *subtree && let Some(path) = path.to_str().map(trimmed) {
                self.drop_below(path);
                for missed in self.walks.values_mut() {
                    missed.subtrees.push(path.to_owned());
                }
            }
        }
    }

    fn drop_below(&mut self, path: &str) {
        let prefix = below(path);
        let inside: Vec<String> = self
            .subtrees
            .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
            .map(|(key, _)| key)
            .take_while(|key| key.starts_with(&prefix))
            .cloned()
            .collect();
        for key in inside {
            self.subtrees.remove(&key);
        }
    }

    /// A walk starts; until `end`, changes are also held against what it will `keep`.
    pub(super) fn begin(&mut self) -> WalkId {
        self.clock += 1;
        self.walks.insert(self.clock, Missed::default());
        self.clock
    }

    pub(super) fn end(&mut self, id: WalkId) {
        self.walks.remove(&id);
        self.prune(MAX_SUBTREES);
    }

    pub(super) fn is_busy(&self, path: &str) -> bool {
        self.busy.contains(path)
    }

    /// Keep a folder the walk finished, unless it changed since the walk began.
    pub(super) fn keep(&mut self, id: WalkId, path: &str, mut subtree: Subtree) -> bool {
        let Some(missed) = self.walks.get(&id) else { return false };
        if missed.folders.contains(path)
            || missed.subtrees.iter().any(|above| above == path || path.starts_with(&below(above)))
        {
            return false;
        }
        subtree.used = self.clock;
        self.subtrees.insert(path.to_owned(), subtree);
        true
    }

    /// The sums for the folder at `path` if it is still the one that was measured, and
    /// was looked at after `newer_than`.
    pub(super) fn reuse(&mut self, path: &str, stamp: Stamp, newer_than: i64) -> Option<Subtree> {
        let subtree = self.subtrees.get_mut(path)?;
        if subtree.stamp != stamp {
            // Moved away and back, or replaced, without an event of its own: what is
            // below it may have changed under another name.
            self.subtrees.remove(path);
            self.drop_below(path);
            return None;
        }
        if subtree.oldest <= newer_than {
            return None;
        }
        subtree.used = self.clock;
        Some(subtree.clone())
    }

    pub(super) fn peek(&self, path: &str, stamp: Stamp) -> Option<Measured> {
        self.subtrees.get(path).filter(|subtree| subtree.stamp == stamp).map(|subtree| subtree.tally.measured.clone())
    }

    fn prune(&mut self, max: usize) {
        let Some(extra) = self.subtrees.len().checked_sub(max).filter(|extra| *extra > 0) else { return };
        let mut used: Vec<u64> = self.subtrees.values().map(|subtree| subtree.used).collect();
        let (_, limit, _) = used.select_nth_unstable(extra - 1);
        let limit = *limit;
        let mut left = extra;
        self.subtrees.retain(|_, subtree| {
            let goes = left > 0 && subtree.used <= limit;
            left -= usize::from(goes);
            !goes
        });
    }
}

fn small_subtrees<S: serde::Serializer>(all: &BTreeMap<String, Subtree>, to: S) -> Result<S::Ok, S::Error> {
    to.collect_map(all.iter().filter(|(_, subtree)| subtree.tally.links.len() <= MAX_SAVED_LINKS))
}

fn trimmed(path: &str) -> &str {
    if path.len() > 1 { path.trim_end_matches('/') } else { path }
}

/// What every path below `path` starts with.
fn below(path: &str) -> String {
    if path == "/" { path.to_owned() } else { format!("{path}/") }
}

/// The path events use for `root`, if the boot disk's history covers it. Elsewhere (a
/// USB disk changed on another Mac, a server) changes can go unreported.
pub(super) fn tracked(root: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    static BOOT: OnceLock<Vec<u64>> = OnceLock::new();
    let boot = BOOT.get_or_init(|| {
        ["/", "/System/Volumes/Data"].iter().filter_map(|path| Some(std::fs::metadata(path).ok()?.dev())).collect()
    });
    let root = std::fs::canonicalize(root).ok()?;
    let device = std::fs::metadata(&root).ok()?.dev();
    (boot.contains(&device) && !root.starts_with("/System/Volumes")).then_some(root)
}

#[cfg(test)]
mod tests {
    use super::super::walk::Walk;
    use super::super::{Cancel, Measured, known, measure, measure_indexed};
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Tree {
        root: crate::test_support::CleanTree,
        index: Mutex<Index>,
    }

    impl Tree {
        /// `a` and `b` with 40 folders of one 10-byte file each: both worth an entry.
        fn new(name: &str) -> Self {
            let root = crate::test_support::CleanTree::new(&format!("crow-fs-index-{name}-"));
            let tree = Self { root, index: Mutex::default() };
            for top in ["a", "b"] {
                for i in 0..40 {
                    tree.write(&format!("{top}/{i}/file"), 10);
                }
            }
            tree
        }

        fn path(&self, path: &str) -> PathBuf {
            // As the events name it: no symlink on the way.
            let root = self.root.canonicalize().unwrap();
            if path.is_empty() { root } else { root.join(path) }
        }

        fn write(&self, path: &str, bytes: usize) {
            let path = self.path(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, vec![b'x'; bytes]).unwrap();
        }

        fn changed(&self, path: &str) {
            self.index.lock().unwrap().apply(&[(self.path(path), false)]);
        }

        /// Measure through the index and count the folders read for it.
        fn measure(&self) -> (Measured, usize) {
            let read = AtomicUsize::new(0);
            let measured = Walk::new(&Cancel::new())
                .indexed(&self.index)
                .on_dir(&|_| {
                    read.fetch_add(1, Ordering::Relaxed);
                })
                .run(&self.path(""))
                .expect("measured");
            (measured, read.into_inner())
        }

        /// The same, checked against a walk that knows nothing.
        fn check(&self) -> usize {
            let (measured, read) = self.measure();
            assert_eq!(Some(measured), measure(&self.root, &Cancel::new()));
            read
        }

        /// Every folder that has a name of this file.
        fn folders_of(&self, file: &str) -> Vec<PathBuf> {
            use std::os::unix::fs::MetadataExt;
            let inode = std::fs::metadata(self.path(file)).unwrap().ino();
            let (mut found, mut pending) = (Vec::new(), vec![self.path("")]);
            while let Some(folder) = pending.pop() {
                for entry in std::fs::read_dir(&folder).unwrap().flatten() {
                    let meta = std::fs::symlink_metadata(entry.path()).unwrap();
                    if meta.is_dir() {
                        pending.push(entry.path());
                    } else if meta.ino() == inode {
                        found.push(folder.clone());
                    }
                }
            }
            found
        }

        /// Make every entry look older than any file, as time would.
        fn age(&self) {
            for subtree in self.index.lock().unwrap().subtrees.values_mut() {
                subtree.oldest -= 1_000;
            }
        }
    }

    #[test]
    fn an_unchanged_tree_is_not_read_again_and_a_change_reads_only_its_branch() {
        let tree = Tree::new("branch");
        assert_eq!(tree.check(), 83);
        assert_eq!(tree.check(), 0);
        tree.write("a/7/file", 500);
        tree.changed("a/7/");
        assert_eq!(tree.check(), 42, "the root, a and what a holds; not b");
        assert_eq!(known(&tree.path("b"), &tree.index).map(|sums| sums.bytes), Some(400), "b was measured on the way");
    }

    #[test]
    fn a_cancelled_walk_leaves_what_it_finished() {
        let tree = Tree::new("cancelled");
        let cancel = Cancel::new();
        let read = AtomicUsize::new(0);
        let result = Walk::new(&cancel)
            .indexed(&tree.index)
            .on_dir(&|_| {
                if read.fetch_add(1, Ordering::Relaxed) == 60 {
                    cancel.cancel();
                }
            })
            .run(&tree.path(""));
        assert_eq!(result, None);
        assert_eq!(tree.check(), 42, "only the folder the first walk did not finish");
    }

    #[test]
    fn a_change_during_the_walk_keeps_its_folders_out() {
        let tree = Tree::new("during");
        let inside = tree.path("a/3");
        Walk::new(&Cancel::new())
            .indexed(&tree.index)
            .on_dir(&|dir| {
                if *dir == inside {
                    tree.changed("a/3");
                }
            })
            .run(&tree.path(""))
            .expect("measured");
        assert!(known(&tree.path("a"), &tree.index).is_none());
        assert!(known(&tree.path(""), &tree.index).is_none());
        assert!(known(&tree.path("b"), &tree.index).is_some());
        assert!(tree.index.lock().unwrap().walks.is_empty());
    }

    #[test]
    fn files_linked_across_folders_count_once_whichever_side_is_known() {
        let tree = Tree::new("links");
        std::fs::hard_link(tree.path("a/1/file"), tree.path("b/1/link")).unwrap();
        std::fs::hard_link(tree.path("a/2/file"), tree.path("a/3/link")).unwrap();
        assert_eq!(tree.measure().0.hardlinks, 2);
        tree.age();
        // The links are newer than the aged entries, so those are not trusted once.
        tree.changed("a/1");
        tree.check();
        tree.changed("b/1");
        tree.check();
    }

    #[test]
    fn a_new_name_for_a_file_in_a_known_folder_does_not_count_twice() {
        let tree = Tree::new("new-link");
        tree.measure();
        tree.age();
        // macOS reports the folder the new name is in, not the one the file was in.
        std::fs::hard_link(tree.path("a/1/file"), tree.path("b/1/link")).unwrap();
        tree.changed("b/1");
        assert!(tree.check() > 42, "a was read again as well");
    }

    #[test]
    fn a_folder_moved_away_changed_and_moved_back_is_read_again() {
        let tree = Tree::new("moved");
        tree.measure();
        std::fs::rename(tree.path("a"), tree.path("c")).unwrap();
        tree.write("c/5/file", 700);
        std::fs::rename(tree.path("c"), tree.path("a")).unwrap();
        for changed in ["", "c/5"] {
            tree.changed(changed);
        }
        tree.check();
    }

    #[test]
    fn a_folder_with_an_unreadable_one_inside_is_never_taken_from_the_index() {
        use std::os::unix::fs::PermissionsExt;
        let tree = Tree::new("locked");
        let locked = tree.path("a/9");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(tree.measure().0.unreadable, 1);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(known(&tree.path("a"), &tree.index).is_none());
        tree.check();
    }

    #[test]
    fn packages_count_the_same_through_the_index() {
        let tree = Tree::new("package");
        for i in 0..40 {
            tree.write(&format!("b/Big.app/Contents/{i}/file"), 10);
        }
        tree.check();
        assert!(known(&tree.path("b/Big.app/Contents"), &tree.index).is_some());
        tree.changed("b");
        tree.check();
    }

    #[test]
    fn the_folders_in_a_busy_crowded_one_get_their_own_places() {
        let tree = Tree::new("busy");
        tree.measure();
        tree.changed("a/7");
        assert_eq!(tree.check(), 42);
        tree.changed("a/7");
        assert_eq!(tree.check(), 3, "the root, a and the folder that changed");
    }

    /// Random changes, reported the way macOS does (seen with a live stream: a write
    /// reports the folder of every name, a new name only its own folder, a move the two
    /// parents), always measure like a walk that knows nothing.
    #[test]
    fn random_changes_never_make_it_differ_from_a_full_walk() {
        use rand::{Rng, SeedableRng};
        for (seed, settled) in [(1, false), (2, false), (3, true), (4, true)] {
            let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
            let tree = Tree::new("random");
            for i in 0..30 {
                std::fs::hard_link(tree.path(&format!("a/{i}/file")), tree.path(&format!("b/{}/link", i % 7 + i)))
                    .unwrap();
            }
            for _ in 0..60 {
                for _ in 0..rng.random_range(1..4) {
                    let side = ["a", "b"][rng.random_range(0..2)];
                    let folder = format!("{side}/{}", rng.random_range(0..40));
                    let file = format!("{folder}/{}", ["file", "link", "deep/er/file"][rng.random_range(0..3)]);
                    match rng.random_range(0..if settled { 4 } else { 5 }) {
                        0 | 1 => {
                            tree.write(&file, rng.random_range(0..5_000));
                            for folder in tree.folders_of(&file) {
                                tree.index.lock().unwrap().apply(&[(folder, false)]);
                            }
                            tree.changed(&folder);
                        }
                        2 => {
                            std::fs::remove_file(tree.path(&file)).ok();
                            tree.changed(Path::new(&file).parent().unwrap().to_str().unwrap());
                        }
                        3 => {
                            let to = format!("{}/moved-{}", ["a", "b"][rng.random_range(0..2)], rng.random::<u32>());
                            std::fs::rename(tree.path(&folder), tree.path(&to)).ok();
                            tree.changed("a");
                            tree.changed("b");
                        }
                        _ => {
                            let to = format!("{side}/{}", rng.random_range(0..40));
                            let name = format!("{to}/name-{}", rng.random::<u32>());
                            std::fs::hard_link(tree.path(&file), tree.path(&name)).ok();
                            tree.changed(&to);
                        }
                    }
                }
                tree.check();
                if settled {
                    // No new names here: every look was after the last of them.
                    for subtree in tree.index.lock().unwrap().subtrees.values_mut() {
                        subtree.oldest = i64::MAX;
                    }
                }
            }
        }
    }

    #[test]
    fn a_subtree_change_drops_everything_below_but_not_a_neighbor() {
        let mut index = Index::default();
        let id = index.begin();
        let keep =
            |index: &mut Index, path: &str| index.keep(id, path, Subtree::new(Tally::default(), Stamp::default(), 0));
        for path in ["/x", "/x/a", "/x/a b", "/x/a/c", "/x/ab"] {
            assert!(keep(&mut index, path));
        }
        index.apply(&[(PathBuf::from("/x/a/"), true)]);
        assert_eq!(index.subtrees.keys().collect::<Vec<_>>(), ["/x/a b", "/x/ab"]);
        assert!(!keep(&mut index, "/x/a/c") && !keep(&mut index, "/x/a") && !keep(&mut index, "/x"));
        assert!(keep(&mut index, "/x/a b"), "the walk that missed the change may keep the rest");
        index.clear();
        assert!(index.is_empty() && !keep(&mut index, "/x/ab"));
        index.end(id);
    }

    #[test]
    fn it_survives_a_restart_without_the_folders_that_were_replaced() {
        let tree = Tree::new("restart");
        tree.measure();
        let file = tree.path("index.json");
        tree.index.lock().unwrap().set_last_event_id(7);
        tree.index.lock().unwrap().save(&file).unwrap();
        std::fs::rename(tree.path("b"), tree.path("old")).unwrap();
        std::fs::create_dir(tree.path("b")).unwrap();
        let loaded = Index::load(&file);
        assert_eq!(loaded.last_event_id(), 7);
        assert!(loaded.subtrees.contains_key(tree.path("a").to_str().unwrap()));
        assert!(!loaded.subtrees.contains_key(tree.path("b").to_str().unwrap()));
        std::fs::write(&file, "{not json").unwrap();
        assert!(Index::load(&file).is_empty());
    }

    #[test]
    fn the_least_recently_used_entries_go_first() {
        let mut index = Index::default();
        for path in ["/1", "/2", "/3", "/4"] {
            let id = index.begin();
            index.keep(id, path, Subtree::new(Tally::default(), Stamp::default(), 1));
            index.end(id);
        }
        index.begin();
        index.reuse("/1", Stamp::default(), i64::MIN);
        index.prune(2);
        assert_eq!(index.subtrees.keys().collect::<Vec<_>>(), ["/1", "/4"]);
    }

    #[test]
    fn a_path_through_a_symlink_is_indexed_where_the_events_see_it() {
        let tree = Tree::new("symlink");
        std::os::unix::fs::symlink(tree.path("a"), tree.path("alias")).unwrap();
        measure_indexed(&tree.path("alias/1"), &Cancel::new(), &tree.index).expect("measured");
        assert!(tree.index.lock().unwrap().subtrees.contains_key(tree.path("a/1").to_str().unwrap()));
    }
}
