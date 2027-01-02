//! The folder-size cache: versioned JSON, keyed by path, with the inode and the
//! FSEvents id it was measured at. Losing it only costs a re-measure.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Measured;

// Older item counts used the fixed package extension list.
const VERSION: u32 = 2;

/// Keep the cache bounded; the least recently measured entries go first.
pub const MAX_ENTRIES: usize = 20_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedSize {
    pub bytes: u64,
    pub items: u64,
    /// The folder's inode when measured, so a recreated folder is not mistaken for the old one.
    pub inode: u64,
    pub measured_at: u64,
    /// The FSEvents id when measured (0 until the stream is running).
    pub event_id: u64,
    #[serde(default)]
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    last_event_id: u64,
    #[serde(default)]
    volume_uuid: Option<String>,
    #[serde(default)]
    entries: BTreeMap<PathBuf, CachedSize>,
}

impl Default for Cache {
    fn default() -> Self {
        Self { version: VERSION, last_event_id: 0, volume_uuid: None, entries: BTreeMap::new() }
    }
}

impl Cache {
    /// Read `path`; a missing, unreadable, malformed or older/newer file is an
    /// empty cache, not an error.
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(cache) = serde_json::from_str::<Self>(&text) else {
            return Self::default();
        };
        if cache.version != VERSION {
            return Self::default();
        }
        cache
    }

    /// Write `path` atomically (temp file, then rename), creating its folder.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        write_json(self, path)
    }

    pub fn get(&self, path: &Path) -> Option<&CachedSize> {
        self.entries.get(path)
    }

    pub fn entries(&self) -> impl Iterator<Item = (&Path, &CachedSize)> {
        self.entries.iter().map(|(path, entry)| (path.as_path(), entry))
    }

    /// Store a measurement. A path that is not valid UTF-8 is skipped: the cache
    /// is JSON, and losing one entry is better than losing the file.
    pub fn insert(&mut self, path: &Path, inode: u64, measured: &Measured, event_id: u64, now: u64) -> bool {
        let Some(key) = path.to_str() else {
            return false;
        };
        self.entries.insert(
            PathBuf::from(key),
            CachedSize {
                bytes: measured.bytes,
                items: measured.items,
                inode,
                measured_at: now,
                event_id,
                stale: false,
            },
        );
        true
    }

    /// Stat every entry and list the ones whose folder was replaced (a different
    /// inode), is no longer a folder, or is gone. Run off the main thread, on a
    /// clone: a recreated folder must not show the old folder's size.
    pub fn replaced_paths(&self) -> Vec<PathBuf> {
        let mut replaced = Vec::new();
        for (path, entry) in &self.entries {
            let inode =
                std::fs::symlink_metadata(path).ok().filter(|meta| meta.is_dir()).map_or(0, |meta| inode(&meta));
            if inode != entry.inode {
                replaced.push(path.clone());
            }
        }
        replaced
    }

    /// Keep the bytes of these folders but mark them out of date.
    pub fn mark_paths_stale(&mut self, paths: &[PathBuf]) {
        for path in paths {
            if let Some(entry) = self.entries.get_mut(path) {
                entry.stale = true;
            }
        }
    }

    /// `replaced_paths` then `mark_paths_stale`, in one step.
    pub fn validate_inodes(&mut self) {
        let replaced = self.replaced_paths();
        self.mark_paths_stale(&replaced);
    }

    /// The entries a batch of changes reaches: each changed folder and its
    /// ancestors and, where the flag asks for a subtree rescan, everything below
    /// it. The cost follows the batch, not the size of the cache.
    pub fn covered<'a>(&'a self, changes: &[(PathBuf, bool)]) -> Vec<&'a Path> {
        let mut seen: HashSet<&Path> = HashSet::new();
        let mut covered = Vec::new();
        for (path, subtree) in changes {
            for ancestor in path.ancestors() {
                // Seen means its own ancestors were visited too.
                if !seen.insert(ancestor) {
                    break;
                }
                if let Some((key, _)) = self.entries.get_key_value(ancestor) {
                    covered.push(key.as_path());
                }
            }
            if *subtree {
                // Paths order by component, so a subtree is one run of the map.
                let below = (Bound::Excluded(path.as_path()), Bound::Unbounded);
                covered.extend(
                    self.entries
                        .range::<Path, _>(below)
                        .map(|(key, _)| key.as_path())
                        .take_while(|key| key.starts_with(path)),
                );
            }
        }
        covered
    }

    /// Mark what a batch of changes reaches stale. Returns whether any entry went
    /// from fresh to stale (the visible state changed).
    pub fn mark_changed(&mut self, changes: &[(PathBuf, bool)]) -> bool {
        let covered: Vec<PathBuf> = self.covered(changes).into_iter().map(Path::to_path_buf).collect();
        let mut changed = false;
        for path in &covered {
            if let Some(entry) = self.entries.get_mut(path) {
                changed |= !std::mem::replace(&mut entry.stale, true);
            }
        }
        changed
    }

    /// Mark `path` and every ancestor that has an entry stale.
    pub fn mark_stale(&mut self, path: &Path) -> bool {
        self.mark_changed(&[(path.to_path_buf(), false)])
    }

    /// `MustScanSubDirs`: mark everything below `path`, then its ancestors.
    pub fn mark_subtree_stale(&mut self, path: &Path) -> bool {
        self.mark_changed(&[(path.to_path_buf(), true)])
    }

    /// Every entry may be out of date (events were dropped), but the bytes are the
    /// best known size until the next walk.
    /// Returns whether any entry went from fresh to stale.
    pub fn mark_all_stale(&mut self) -> bool {
        let mut changed = false;
        for entry in self.entries.values_mut() {
            changed |= !std::mem::replace(&mut entry.stale, true);
        }
        changed
    }

    /// Drop the least recently measured entries until at most `max` remain.
    pub fn prune(&mut self, max: usize) {
        if self.entries.len() <= max {
            return;
        }
        let mut order: Vec<(u64, PathBuf)> =
            self.entries.iter().map(|(path, entry)| (entry.measured_at, path.clone())).collect();
        order.sort();
        for (_, path) in order.into_iter().take(self.entries.len() - max) {
            self.entries.remove(&path);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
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

    /// Adopt the cache loaded from disk, keeping what this session measured while
    /// it loaded: those entries are newer than the file's.
    pub fn absorb_loaded(&mut self, loaded: Cache) {
        let fresh = std::mem::take(&mut self.entries);
        *self = loaded;
        self.entries.extend(fresh);
    }

    /// The event store was replaced (a new volume UUID): the history is gone.
    pub fn reset_history(&mut self) {
        self.entries.clear();
        self.last_event_id = 0;
        // The caller stores the current UUID after the reset; keeping the old
        // one would reset the cache again on every launch.
        self.volume_uuid = None;
    }
}

/// Write `value` to `path` atomically (temp file, then rename), creating its folder.
pub(super) fn write_json(value: &impl Serialize, path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_vec(value).map_err(io::Error::other)?;
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, path)
}

#[cfg(unix)]
fn inode(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn inode(_: &std::fs::Metadata) -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> crate::test_support::TempDir {
        crate::test_support::TempDir::new(&format!("crow-fs-cache-{name}-"))
    }

    fn measured(bytes: u64, items: u64, folders: u64) -> Measured {
        Measured { bytes, items, folders, unreadable: 0, hardlinks: 0 }
    }

    #[test]
    fn round_trip() {
        let dir = temp_dir("round-trip");
        let path = dir.join("folder-sizes.json");
        let mut cache = Cache::default();
        cache.insert(Path::new("/a"), 11, &measured(100, 2, 1), 42, 1000);
        cache.insert(Path::new("/a/b"), 12, &measured(50, 1, 0), 43, 1001);
        cache.set_last_event_id(43);
        cache.set_volume_uuid(Some("uuid".into()));
        cache.save(&path).unwrap();
        let loaded = Cache::load(&path);
        assert_eq!(loaded, cache);
        assert_eq!(loaded.last_event_id(), 43);
        assert_eq!(loaded.volume_uuid(), Some("uuid"));
    }

    #[test]
    fn version_mismatch_is_ignored() {
        let dir = temp_dir("version");
        let path = dir.join("folder-sizes.json");
        std::fs::write(&path, r#"{"version":999,"entries":{"/a":{"bytes":1,"items":1,"folders":0,"unreadable":0,"hardlinks":0,"inode":1,"measured_at":1,"used_at":1,"event_id":0}}}"#).unwrap();
        let cache = Cache::load(&path);
        assert!(cache.is_empty());
        assert_eq!(cache.last_event_id(), 0);
    }

    #[test]
    fn malformed_file_is_ignored() {
        let dir = temp_dir("malformed");
        let path = dir.join("folder-sizes.json");
        std::fs::write(&path, "{not json").unwrap();
        assert!(Cache::load(&path).is_empty());
    }

    #[test]
    fn validation_marks_a_replaced_or_missing_folder_stale() {
        use std::os::unix::fs::MetadataExt;
        let dir = temp_dir("validate");
        let folder = dir.join("folder");
        std::fs::create_dir(&folder).unwrap();
        let actual = std::fs::metadata(&folder).unwrap().ino();
        let mut same = Cache::default();
        same.insert(&folder, actual, &measured(10, 1, 0), 0, 1);
        same.validate_inodes();
        assert!(!same.get(&folder).unwrap().stale, "same inode");
        let mut wrong = Cache::default();
        wrong.insert(&folder, actual + 1, &measured(10, 1, 0), 0, 1);
        wrong.validate_inodes();
        assert!(wrong.get(&folder).unwrap().stale, "a different inode is a recreated folder");
        let mut missing = Cache::default();
        missing.insert(&dir.join("gone"), 1, &measured(10, 1, 0), 0, 1);
        missing.validate_inodes();
        assert!(missing.get(&dir.join("gone")).unwrap().stale, "a missing folder");
    }

    #[test]
    fn loading_keeps_measurements_made_while_the_file_was_read() {
        let mut live = Cache::default();
        live.insert(Path::new("/fresh"), 1, &measured(5, 1, 0), 0, 9);
        let mut loaded = Cache::default();
        loaded.insert(Path::new("/old"), 2, &measured(3, 1, 0), 40, 1);
        loaded.insert(Path::new("/fresh"), 1, &measured(99, 1, 0), 40, 1);
        loaded.set_last_event_id(40);
        live.absorb_loaded(loaded);
        assert_eq!(live.get(Path::new("/fresh")).unwrap().bytes, 5, "this session's size wins");
        assert!(live.get(Path::new("/old")).is_some());
        assert_eq!(live.last_event_id(), 40, "the stream resumes where the file left off");
    }

    #[test]
    fn bound_drops_the_least_recently_measured() {
        let mut cache = Cache::default();
        for i in 0..5u64 {
            cache.insert(Path::new(&format!("/p{i}")), i, &measured(i, 0, 0), 0, i);
        }
        cache.prune(3);
        assert_eq!(cache.len(), 3);
        assert!(cache.get(Path::new("/p0")).is_none());
        assert!(cache.get(Path::new("/p1")).is_none());
        assert!(cache.get(Path::new("/p4")).is_some());
    }

    #[test]
    fn marking_a_folder_stale_marks_its_ancestors() {
        let mut cache = Cache::default();
        for path in ["/a", "/a/b", "/a/b/c", "/x"] {
            cache.insert(Path::new(path), 1, &measured(1, 1, 0), 0, 1);
        }
        cache.mark_stale(Path::new("/a/b/c"));
        assert!(cache.get(Path::new("/a/b/c")).unwrap().stale);
        assert!(cache.get(Path::new("/a/b")).unwrap().stale);
        assert!(cache.get(Path::new("/a")).unwrap().stale);
        assert!(!cache.get(Path::new("/x")).unwrap().stale);
    }

    #[test]
    fn marking_reports_whether_anything_changed_state() {
        let mut cache = Cache::default();
        cache.insert(Path::new("/a"), 1, &measured(10, 1, 0), 5, 1);
        assert!(!cache.mark_stale(Path::new("/elsewhere/file")), "nothing cached there");
        assert!(cache.mark_stale(Path::new("/a/x")));
        assert!(!cache.mark_stale(Path::new("/a/x")), "already stale");
        assert!(!cache.mark_all_stale());
    }

    #[test]
    fn marking_everything_stale_keeps_the_bytes() {
        let mut cache = Cache::default();
        cache.insert(Path::new("/a"), 1, &measured(10, 1, 0), 5, 1);
        cache.insert(Path::new("/b"), 2, &measured(20, 1, 0), 5, 1);
        cache.mark_all_stale();
        assert_eq!(cache.len(), 2);
        assert!(cache.get(Path::new("/a")).is_some_and(|entry| entry.stale && entry.bytes == 10));
        assert!(cache.get(Path::new("/b")).is_some_and(|entry| entry.stale && entry.bytes == 20));
    }

    #[test]
    fn a_subtree_scan_marks_only_that_subtree() {
        let mut cache = Cache::default();
        for path in ["/a", "/a/b", "/a/b/c", "/a/d", "/x"] {
            cache.insert(Path::new(path), 1, &measured(1, 1, 0), 0, 1);
        }
        cache.mark_subtree_stale(Path::new("/a/b"));
        assert!(cache.get(Path::new("/a/b")).unwrap().stale);
        assert!(cache.get(Path::new("/a/b/c")).unwrap().stale);
        assert!(!cache.get(Path::new("/a/d")).unwrap().stale);
        assert!(cache.get(Path::new("/a")).unwrap().stale, "the parent's size included the subtree");
        assert!(!cache.get(Path::new("/x")).unwrap().stale);
    }

    #[test]
    fn a_batch_covers_each_entry_once_and_no_neighbor_of_a_subtree() {
        let mut cache = Cache::default();
        // "/a/b c" and "/a/bc" sort near "/a/b" as text but are not below it.
        for path in ["/a", "/a/b", "/a/b/c", "/a/b c", "/a/bc", "/x"] {
            cache.insert(Path::new(path), 1, &measured(1, 1, 0), 0, 1);
        }
        let changes = [(PathBuf::from("/a/b/"), true), (PathBuf::from("/a/b/new"), false)];
        let mut covered = cache.covered(&changes);
        covered.sort();
        assert_eq!(covered, [Path::new("/a"), Path::new("/a/b"), Path::new("/a/b/c")]);
    }

    #[test]
    fn a_non_utf8_path_is_skipped_without_losing_the_file() {
        use std::os::unix::ffi::OsStrExt;
        let dir = temp_dir("non-utf8");
        let path = dir.join("folder-sizes.json");
        let mut cache = Cache::default();
        let odd = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\xff"));
        assert!(!cache.insert(odd, 1, &measured(1, 1, 0), 0, 1));
        cache.insert(Path::new("/ok"), 2, &measured(2, 1, 0), 0, 1);
        cache.save(&path).unwrap();
        let loaded = Cache::load(&path);
        assert_eq!(loaded.len(), 1);
        assert!(loaded.get(Path::new("/ok")).is_some());
    }

    #[test]
    fn reset_history_forgets_the_uuid_so_the_next_launch_keeps_the_new_one() {
        let mut cache = Cache::default();
        cache.set_volume_uuid(Some("old".into()));
        cache.insert(Path::new("/a"), 1, &measured(10, 1, 0), 42, 1);
        cache.set_last_event_id(42);
        cache.reset_history();
        assert!(cache.is_empty());
        assert_eq!(cache.last_event_id(), 0);
        assert_eq!(cache.volume_uuid(), None, "the caller stores the current UUID");
    }
}
