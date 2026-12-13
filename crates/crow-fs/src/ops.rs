//! The file operation engine: every change Crow makes to files goes through here.
//!
//! Three stages, so nothing touches the disk before the user has seen what will happen:
//! 1. [`plan`] turns a request into items and marks conflicts. Read-only.
//! 2. [`Job`] carries out the plan with ordered events, pause/cancel gates and
//!    conflict decisions.
//! 3. [`undo`] reverses a finished (or partly finished) operation from its [`Record`].
//!
//! Safety rules, enforced here rather than trusted to callers:
//! - Nothing is ever overwritten in place. Copies are written into an exclusively
//!   created private container beside the target and renamed into place with
//!   `RENAME_EXCL`, which fails rather than replace.
//! - "Replace" stages the new bytes before moving the approved target to the Trash,
//!   so a failed copy cannot destroy the old item.
//! - A cancelled or failed copy leaves no partial item behind; the source is untouched.
//! - A move across volumes retires a fully copied source through the Trash.
//! - Undo refuses to overwrite anything that appeared in the meantime.

use crate::attributes;
use crate::attributes::{Access, Change, Value, Who};
use crate::listing::read_package_path;
use crate::packages::cached_extension;
use crate::tags::Tag;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

mod batch;
mod compress;
mod job;
mod link;

pub(crate) use batch::{BatchHooks, execute_batch, plan_approved_moves};
pub use batch::{
    BatchRenameEntry, BatchRenameInput, BatchRowState, BatchValidation, NameSemantics, RecoveryItem,
    is_owned_staging_path, name_semantics, names_equal, owned_staging_paths, validate_batch_rename,
};
pub use compress::{Archiver, Ditto};
use link::LinkKind;
pub use link::{AliasWriter, NoAliasWriter, symlink_original};

#[cfg(test)]
pub(crate) use job::FORCE_CROSS_DEVICE;
#[cfg(test)]
pub(crate) use job::TestHooks;
#[cfg(test)]
pub use job::execute;
pub use job::{Conflict, ConflictKey, ConflictReason, Job, JobEvent, JobId, JobOptions};

/// Moves items to the Trash. The app uses macOS's Trash (so Finder can Put Back);
/// tests use a plain folder.
pub trait Trash: Send + Sync {
    /// Trash `path` and return where it now lives.
    fn trash(&self, path: &Path) -> io::Result<PathBuf>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    NewFolder {
        parent: PathBuf,
    },
    NewFile {
        parent: PathBuf,
    },
    Rename {
        path: PathBuf,
        new_name: String,
    },
    /// Several names in place, already approved with their source identities.
    BatchRename {
        moves: Arc<[BatchRenameEntry]>,
    },
    Duplicate {
        paths: Arc<[PathBuf]>,
    },
    Copy {
        paths: Arc<[PathBuf]>,
        into: PathBuf,
    },
    Move {
        paths: Arc<[PathBuf]>,
        into: PathBuf,
    },
    Trash {
        paths: Arc<[PathBuf]>,
    },
    /// [`Request::Trash`] once the user has agreed to move locked items too.
    /// They stay locked in the Trash.
    TrashLocked {
        paths: Arc<[PathBuf]>,
    },
    /// Not undoable; the UI asks first.
    DeletePermanently {
        paths: Arc<[PathBuf]>,
    },
    /// A ZIP archive of the items beside them, like Finder's Compress.
    Compress {
        paths: Arc<[PathBuf]>,
    },
    /// An alias file beside each item ("a.txt alias"), like Finder's Make Alias.
    MakeAlias {
        paths: Arc<[PathBuf]>,
    },
    /// A symbolic link beside each item ("a.txt symlink") holding its absolute path.
    MakeSymlink {
        paths: Arc<[PathBuf]>,
    },
    /// Add and remove Finder tags on each item (the item itself, never a link's
    /// target). `remove` names compare by [`crate::tags::normalize`].
    SetTags {
        paths: Arc<[PathBuf]>,
        add: Arc<[Tag]>,
        remove: Arc<[String]>,
    },
    /// One Get Info change on each item (the item itself, never a link's target).
    /// [`Change::Enclosed`] takes folders and changes what is inside them.
    SetMetadata {
        paths: Arc<[PathBuf]>,
        change: Change,
    },
    /// Set the app these files open in, one file at a time (Get Info's Open with).
    /// `value` is what Finder stores for that app.
    SetOpenWith {
        paths: Arc<[PathBuf]>,
        value: Arc<[u8]>,
    },
    /// Move items out of a Trash folder to where they came from, like Finder's
    /// Put Back. A taken name gets Finder's "Keep both" name. A missing original
    /// folder fails planning with [`OpError::FolderGone`] unless `recreate_folders`
    /// (the user agreed to recreate it); recreated folders are recorded, so Undo
    /// trashes them again with the items.
    PutBack {
        items: Arc<[PutBackItem]>,
        recreate_folders: bool,
    },
}

/// One item to put back: where it is in the Trash and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PutBackItem {
    pub trashed: PathBuf,
    pub original: PathBuf,
}

/// What to do when the target name is taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Resolution {
    /// Give the new item a free name ("report 2.pdf"), like Finder.
    #[default]
    KeepBoth,
    /// Move the existing item to the Trash, then put the new one in its place.
    Replace,
    Skip,
}

/// What kind of object a path names, without following a symlink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// A no-follow identity snapshot, for detecting that a source or target changed.
/// `dev`/`ino`/`kind` are the object; the rest are change indicators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub ctime: i64,
    pub ctime_nsec: i64,
}

impl FileIdentity {
    /// The identity of what `path` names now, without following a symlink.
    pub fn of(path: &Path) -> io::Result<Self> {
        identity(path)
    }

    /// The same filesystem object. A rename (into the Trash, for example) changes
    /// ctime, so only these fields survive the move.
    pub fn same_object(&self, other: &Self) -> bool {
        self.dev == other.dev && self.ino == other.ino && self.kind == other.kind
    }

    /// The same object after a rename: inode, type and the content indicators
    /// that a rename preserves. This also catches an inode reused by a new file.
    pub fn same_after_rename(&self, other: &Self) -> bool {
        self.same_object(other)
            && self.size == other.size
            && self.mtime == other.mtime
            && self.mtime_nsec == other.mtime_nsec
    }
}

fn identity(path: &Path) -> io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = path.symlink_metadata()?;
    let file_type = meta.file_type();
    let kind = if file_type.is_symlink() {
        EntryKind::Symlink
    } else if file_type.is_dir() {
        EntryKind::Dir
    } else if file_type.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    Ok(FileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        kind,
        size: meta.len(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        ctime: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedItem {
    pub source: Option<PathBuf>,
    pub target: PathBuf,
    /// The target name is already taken by a different item.
    pub conflict: bool,
    /// Bytes to copy or move, for progress.
    pub bytes: u64,
    /// The source at planning time, for a recheck before commit.
    pub source_identity: Option<FileIdentity>,
    /// The conflicting target at planning time. A different object at execution
    /// means the user's plan-time choice no longer applies.
    pub target_identity: Option<FileIdentity>,
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub request: Request,
    pub items: Vec<PlannedItem>,
    /// For progress and the activity log: "Copy 3 items to Downloads".
    pub label: String,
    pub total_bytes: u64,
    /// Compress: copy the items into a staging folder and archive that, rather than
    /// handing the one item to the archiver as it is (several items, a symlink, or a
    /// tree holding a pipe or socket the archiver would hang on).
    pub(crate) compress_staged: bool,
}

impl Plan {
    fn empty(request: Request) -> Self {
        let label = request_label(&request);
        Plan { request, items: Vec::new(), label, total_bytes: 0, compress_staged: false }
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &PlannedItem> {
        self.items.iter().filter(|i| i.conflict)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub done_items: usize,
    pub total_items: usize,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub current: PathBuf,
}

/// One change that happened on disk, with enough detail to reverse it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// A new item (folder, copy or duplicate), with its identity just after it was
    /// made. Undo trashes it only if the path still holds that object.
    Created(PathBuf, Option<FileIdentity>),
    /// `identity` is the item at `to` just after the move (a cross-volume move's is
    /// the copy's).
    Moved { from: PathBuf, to: PathBuf, identity: Option<FileIdentity> },
    /// `identity` is the copy in the Trash just after it got there.
    Trashed { original: PathBuf, trashed: PathBuf, identity: Option<FileIdentity> },
    /// Permanently deleted; cannot be undone.
    Deleted(PathBuf),
    /// Put back from the Trash by an undo. Undoing this (a redo) trashes `original`
    /// through the system Trash again rather than moving it by hand, so the new
    /// Trash entry keeps its Put Back metadata and never collides with a reused name.
    Restored {
        original: PathBuf,
        trashed: PathBuf,
        /// The item at `original` just after it was put back.
        identity: Option<FileIdentity>,
    },
    /// A batch rename committed as a group. Undo stages the inverse graph.
    BatchRenamed { moves: Vec<BatchRenameEntry> },
    /// An item's tags changed from `before` to `after`. Undo writes `before` back
    /// only while the path holds the same object and its tags are still `after`.
    Tagged { path: PathBuf, before: Vec<Tag>, after: Vec<Tag>, identity: Option<FileIdentity> },
    /// One attribute of an item changed. Undo writes `before` back only while the
    /// path holds the same object and the attribute is still `after`.
    MetadataChanged { path: PathBuf, before: Value, after: Value, identity: Option<FileIdentity> },
    /// A file's "Open with" choice; `None` is no choice of its own.
    OpenWithChanged { path: PathBuf, before: Option<Vec<u8>>, after: Option<Vec<u8>>, identity: Option<FileIdentity> },
}

/// One item a record is about, for the History row's open body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordItem {
    /// Where the item was before the operation (None for a created item).
    pub was: Option<PathBuf>,
    /// Where the operation left it (None for a permanent delete).
    pub now: Option<PathBuf>,
    /// `was` is a copy in a Trash folder (an undone Trash that put it back).
    pub was_in_trash: bool,
    /// `now` is a copy in a Trash folder.
    pub in_trash: bool,
    /// The item was replaced by the operation and went to the Trash; it is not what
    /// the row is about.
    pub replaced: bool,
    pub identity: Option<FileIdentity>,
}

/// How an item on disk compares with the identity recorded for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemState {
    Same,
    Changed,
    Gone,
}

/// A no-follow check of `path` against `expected`: `same_after_rename` for a Trash
/// copy, `same_object` otherwise. A missing identity is `Changed`.
pub fn check_item(path: &Path, expected: &Option<FileIdentity>, in_trash: bool) -> io::Result<ItemState> {
    let now = match identity(path) {
        Ok(now) => now,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ItemState::Gone),
        Err(e) => return Err(e),
    };
    let same = expected
        .as_ref()
        .is_some_and(|expected| if in_trash { expected.same_after_rename(&now) } else { expected.same_object(&now) });
    Ok(if same { ItemState::Same } else { ItemState::Changed })
}

/// What an operation did, for the activity log and undo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub label: String,
    pub steps: Vec<Step>,
    /// Items the operation moved or copied while locked. Undo and Redo lift and
    /// restore the lock for these only; any other locked item is left alone.
    pub locked: Vec<FileIdentity>,
}

impl Record {
    /// A part of this record (`steps` taken from it, or from its reversal when its
    /// label starts with "Undo "), labelled for the items those steps hold: the same
    /// verb and target, the items named again. A partly undone History entry splits
    /// into two of these.
    pub fn part(&self, steps: Vec<Step>) -> Record {
        Record { label: part_label(&self.label, &steps, false), steps, locked: self.locked.clone() }
    }

    pub fn is_undoable(&self) -> bool {
        !self.steps.is_empty() && !self.steps.iter().any(|s| matches!(s, Step::Deleted(_)))
    }

    /// "New File" becomes "New File “untitled”" once the item exists.
    pub fn name_creation(&mut self, request: &Request) {
        if !matches!(request, Request::NewFile { .. } | Request::NewFolder { .. }) {
            return;
        }
        if let Some(path) = self.results().first() {
            self.label = format!("{} “{}”", self.label, short_name(path));
        }
    }

    /// Total size and newest modification time (seconds) of the items, as they were
    /// just after the operation, to tell look-alike History rows apart. A folder's
    /// own size says nothing, so any folder leaves the size unknown.
    pub fn facts(&self) -> (Option<u64>, Option<i64>) {
        let (trashed, others): (Vec<_>, Vec<_>) = self
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::Created(_, identity) => Some((false, identity.clone())),
                Step::Moved { identity, .. } | Step::Restored { identity, .. } => Some((false, identity.clone())),
                Step::Trashed { identity, .. } => Some((true, identity.clone())),
                Step::Deleted(_)
                | Step::BatchRenamed { .. }
                | Step::Tagged { .. }
                | Step::MetadataChanged { .. }
                | Step::OpenWithChanged { .. } => None,
            })
            .partition(|(trashed, _)| *trashed);
        // A replaced item in the Trash is not what the row is about.
        let items = if others.is_empty() { trashed } else { others };
        let Some(items) = items.into_iter().map(|(_, identity)| identity).collect::<Option<Vec<_>>>() else {
            return (None, None);
        };
        let size = (!items.is_empty() && items.iter().all(|i| i.kind == EntryKind::File))
            .then(|| items.iter().map(|i| i.size).sum());
        (size, items.iter().map(|i| i.mtime).max())
    }

    /// The items the record is about, in step order, then the copies it replaced
    /// (a Trash step in a record with other steps).
    pub fn items(&self) -> Vec<RecordItem> {
        let has_others =
            self.steps.iter().any(|s| matches!(s, Step::Created(..) | Step::Moved { .. } | Step::Restored { .. }));
        let mut items = Vec::new();
        let mut replaced = Vec::new();
        for step in &self.steps {
            match step {
                Step::Created(path, identity) => items.push(RecordItem {
                    was: None,
                    now: Some(path.clone()),
                    was_in_trash: false,
                    in_trash: false,
                    replaced: false,
                    identity: identity.clone(),
                }),
                Step::Moved { from, to, identity } => items.push(RecordItem {
                    was: Some(from.clone()),
                    now: Some(to.clone()),
                    was_in_trash: false,
                    in_trash: false,
                    replaced: false,
                    identity: identity.clone(),
                }),
                Step::Trashed { original, trashed, identity } => {
                    let item = RecordItem {
                        was: Some(original.clone()),
                        now: Some(trashed.clone()),
                        was_in_trash: false,
                        in_trash: true,
                        replaced: has_others,
                        identity: identity.clone(),
                    };
                    if has_others { replaced.push(item) } else { items.push(item) }
                }
                Step::Restored { original, trashed, identity } => items.push(RecordItem {
                    was: Some(trashed.clone()),
                    now: Some(original.clone()),
                    was_in_trash: true,
                    in_trash: false,
                    replaced: false,
                    identity: identity.clone(),
                }),
                Step::BatchRenamed { moves } => items.extend(moves.iter().map(|entry| RecordItem {
                    was: Some(entry.source.clone()),
                    now: Some(entry.target.clone()),
                    was_in_trash: false,
                    in_trash: false,
                    replaced: false,
                    identity: Some(entry.identity.clone()),
                })),
                Step::Tagged { path, identity, .. }
                | Step::MetadataChanged { path, identity, .. }
                | Step::OpenWithChanged { path, identity, .. } => items.push(RecordItem {
                    was: Some(path.clone()),
                    now: Some(path.clone()),
                    was_in_trash: false,
                    in_trash: false,
                    replaced: false,
                    identity: identity.clone(),
                }),
                Step::Deleted(path) => items.push(RecordItem {
                    was: Some(path.clone()),
                    now: None,
                    was_in_trash: false,
                    in_trash: false,
                    replaced: false,
                    identity: None,
                }),
            }
        }
        items.extend(replaced);
        items
    }

    /// The items the operation produced (to select them afterwards).
    pub fn results(&self) -> Vec<PathBuf> {
        let mut results = Vec::new();
        for step in &self.steps {
            match step {
                Step::Created(path, _) | Step::Moved { to: path, .. } | Step::Restored { original: path, .. } => {
                    results.push(path.clone())
                }
                Step::BatchRenamed { moves } => results.extend(moves.iter().map(|entry| entry.target.clone())),
                _ => {}
            }
        }
        results
    }

    /// Where `path` went in this record: `Some(Some(new))` when a move or rename
    /// carried it (or a folder above it), `Some(None)` when it (or a folder above
    /// it) was trashed or deleted, `None` when the record did not touch it. A batch
    /// rename is one simultaneous mapping, so at most one entry applies (a shift
    /// 1→2, 2→3 sends 1 to 2, not 3). With `ancestors_only`, only a folder above
    /// `path` counts: a vacated path follows its parent but not a new item that
    /// later took its name.
    fn carries(&self, path: &Path, ancestors_only: bool) -> Option<Option<PathBuf>> {
        let under = |base: &Path| -> Option<PathBuf> {
            let rest = path.strip_prefix(base).ok()?;
            if rest.as_os_str().is_empty() { (!ancestors_only).then(PathBuf::new) } else { Some(rest.to_path_buf()) }
        };
        let land =
            |to: &Path, rest: PathBuf| if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) };
        for step in &self.steps {
            match step {
                Step::Moved { from, to, .. } => {
                    if let Some(rest) = under(from) {
                        return Some(Some(land(to, rest)));
                    }
                }
                Step::Restored { original, trashed, .. } => {
                    if let Some(rest) = under(trashed) {
                        return Some(Some(land(original, rest)));
                    }
                }
                Step::BatchRenamed { moves } => {
                    for entry in moves {
                        if let Some(rest) = under(&entry.source) {
                            return Some(Some(land(&entry.target, rest)));
                        }
                    }
                }
                Step::Trashed { original: gone, .. } | Step::Deleted(gone) => {
                    if under(gone).is_some() {
                        return Some(None);
                    }
                }
                Step::Created(..)
                | Step::Tagged { .. }
                | Step::MetadataChanged { .. }
                | Step::OpenWithChanged { .. } => {}
            }
        }
        None
    }

    /// This record with its paths carried through the moves and renames of
    /// `later` records, oldest first, so undoing an older entry ("New File", then
    /// "Rename") finds the item where it is now. Items it left behind follow their
    /// own renames; the places it vacated (a move's source, a trashed item's
    /// original) follow only renames of the folders above them. An item a later
    /// record trashed or deleted is not followed: that is `NotFound`, so a new
    /// item that later took the same name is never touched.
    pub fn forwarded<'a>(&self, later: impl IntoIterator<Item = &'a Record> + Clone) -> Result<Record, OpError> {
        self.forwarded_blaming(later).map_err(|(error, _)| error)
    }

    /// [`forwarded`](Self::forwarded), and when an item was trashed or deleted by a
    /// later record, the position of that record in `later` (so the caller can say
    /// which entry to undo first).
    pub fn forwarded_blaming<'a>(
        &self,
        later: impl IntoIterator<Item = &'a Record> + Clone,
    ) -> Result<Record, (OpError, Option<usize>)> {
        // The path an item reaches, and the identity of the newest later move of the item itself
        // (a cross-volume move is a copy, so the object at the new path is a new one).
        let walk =
            |path: &Path, ancestors_only: bool| -> Result<(PathBuf, Option<FileIdentity>), (OpError, Option<usize>)> {
                let mut current = path.to_path_buf();
                let mut moved = None;
                for (position, record) in later.clone().into_iter().enumerate() {
                    if !ancestors_only {
                        for step in &record.steps {
                            if let Step::Moved { from, identity: Some(identity), .. } = step
                                && *from == current
                            {
                                moved = Some(identity.clone());
                            }
                        }
                    }
                    match record.carries(&current, ancestors_only) {
                        Some(Some(next)) => current = next,
                        Some(None) if !ancestors_only => return Err((OpError::NotFound(current), Some(position))),
                        _ => {}
                    }
                }
                Ok((current, moved))
            };
        let forward = |path: &Path, ancestors_only: bool| walk(path, ancestors_only).map(|(path, _)| path);
        let steps = self
            .steps
            .iter()
            .map(|step| {
                Ok(match step {
                    Step::Created(path, identity) => {
                        let (path, moved) = walk(path, false)?;
                        Step::Created(path, newest(identity, moved))
                    }
                    Step::Moved { from, to, identity } => {
                        let (to, moved) = walk(to, false)?;
                        Step::Moved { from: forward(from, true)?, to, identity: newest(identity, moved) }
                    }
                    Step::Trashed { original, trashed, identity } => Step::Trashed {
                        original: forward(original, true)?,
                        trashed: trashed.clone(),
                        identity: identity.clone(),
                    },
                    Step::Restored { original, trashed, identity } => {
                        let (original, moved) = walk(original, false)?;
                        Step::Restored { original, trashed: trashed.clone(), identity: newest(identity, moved) }
                    }
                    Step::Tagged { path, before, after, identity } => {
                        let (path, moved) = walk(path, false)?;
                        Step::Tagged {
                            path,
                            before: before.clone(),
                            after: after.clone(),
                            identity: newest(identity, moved),
                        }
                    }
                    Step::OpenWithChanged { path, before, after, identity } => {
                        let (path, moved) = walk(path, false)?;
                        Step::OpenWithChanged {
                            path,
                            before: before.clone(),
                            after: after.clone(),
                            identity: newest(identity, moved),
                        }
                    }
                    Step::MetadataChanged { path, before, after, identity } => {
                        let (path, moved) = walk(path, false)?;
                        Step::MetadataChanged {
                            path,
                            before: *before,
                            after: *after,
                            identity: newest(identity, moved),
                        }
                    }
                    Step::BatchRenamed { moves } => Step::BatchRenamed {
                        moves: moves
                            .iter()
                            .map(|entry| {
                                Ok(BatchRenameEntry {
                                    source: forward(&entry.source, true)?,
                                    target: forward(&entry.target, false)?,
                                    ..entry.clone()
                                })
                            })
                            .collect::<Result<_, (OpError, Option<usize>)>>()?,
                    },
                    other => other.clone(),
                })
            })
            .collect::<Result<_, (OpError, Option<usize>)>>()?;
        Ok(Record { label: self.label.clone(), steps, locked: self.locked.clone() })
    }

    /// Old path → new path for every item a batch rename step in this record moved.
    pub fn rename_map(&self) -> std::collections::HashMap<PathBuf, PathBuf> {
        self.steps
            .iter()
            .filter_map(|step| match step {
                Step::BatchRenamed { moves } => Some(moves),
                _ => None,
            })
            .flatten()
            .filter(|entry| entry.source != entry.target)
            .map(|entry| (entry.source.clone(), entry.target.clone()))
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct Outcome {
    /// Everything that was done, even if the operation stopped early, so it can be undone.
    pub record: Record,
    pub error: Option<OpError>,
    pub cancelled: bool,
    pub skipped: SkippedSpecialFiles,
    /// At least one cross-volume move kept its source because of skips.
    pub kept_source: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SkippedSpecialFiles {
    pub pipes: usize,
    pub sockets: usize,
}

impl SkippedSpecialFiles {
    fn of(file_type: std::fs::FileType) -> Self {
        Self { pipes: usize::from(file_type.is_fifo()), sockets: usize::from(file_type.is_socket()) }
    }

    pub fn is_empty(self) -> bool {
        self.pipes == 0 && self.sockets == 0
    }

    fn add(&mut self, other: Self) {
        self.pipes += other.pipes;
        self.sockets += other.sockets;
    }
}

impl fmt::Display for SkippedSpecialFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.pipes > 0 {
            let noun = if self.pipes == 1 { "pipe" } else { "pipes" };
            write!(f, "{} {noun}", self.pipes)?;
        }
        if self.sockets > 0 {
            if self.pipes > 0 {
                write!(f, " and ")?;
            }
            let noun = if self.sockets == 1 { "socket" } else { "sockets" };
            write!(f, "{} {noun}", self.sockets)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub enum OpError {
    InvalidName(String),
    NameTaken(PathBuf),
    IntoItself(PathBuf),
    NotFound(PathBuf),
    /// Undo found something in the way and stopped rather than overwrite it.
    WouldOverwrite(PathBuf),
    /// The path no longer holds the file Crow acted on (replaced or swapped outside
    /// Crow). Undo stopped rather than move or trash a different file.
    Changed(PathBuf),
    NotUndoable,
    NotAFolder(PathBuf),
    Cancelled,
    /// The source changed while it was being read; the target is untouched.
    SourceChanged(PathBuf),
    /// A replacement's old target is in the Trash and could not be put back.
    RestoreBlocked {
        target: PathBuf,
        trashed: PathBuf,
        error: Arc<io::Error>,
    },
    /// A cross-volume move put the destination in place but could not trash the source.
    SourceKept {
        source: PathBuf,
        target: PathBuf,
        error: Arc<io::Error>,
    },
    /// An undo or redo copied into its private stage but could not trash its source.
    CannotTrashSource(PathBuf, Arc<io::Error>),
    /// An undo must reverse the entire item before retiring its source.
    WouldSkipSpecialFiles(PathBuf, SkippedSpecialFiles),
    /// This filesystem has no verified primitive for the operation.
    Unsupported(PathBuf, &'static str),
    /// A cloud placeholder (dataless) that the operation would have to download.
    InCloudOnly(PathBuf),
    /// The approved batch no longer matches the disk; nothing changed.
    BatchChanged(PathBuf),
    /// A batch could not restore everything. These are the exact locations.
    BatchRecovery {
        items: Vec<RecoveryItem>,
    },
    /// Undo (or redo) stopped partway. `reversed` holds the steps it did reverse, in
    /// the order it ran them (the record's last steps first); `error` is why it stopped.
    /// The record's first `kept` steps were left as they are (the refused one is the
    /// last of them); the rest were reversed, or skipped as already gone. Only
    /// returned when at least one step was reversed.
    PartlyUndone {
        reversed: Record,
        kept: usize,
        error: Box<OpError>,
    },
    Io(PathBuf, Arc<io::Error>),
    /// The item is on a volume that can't be written (a disk image, a locked card).
    ReadOnly(PathBuf),
    /// Some items failed and the others were done (an operation that goes on past a
    /// failed item, such as tagging). `first` is the first failure.
    SomeFailed {
        failed: usize,
        first: Box<OpError>,
    },
    /// The item is locked, so its other attributes can't be changed.
    Locked(PathBuf),
    /// Move to Trash met locked items. Nothing moved; the UI asks.
    TrashLocked(Vec<PathBuf>),
    /// Someone else owns the item: Crow doesn't ask for an administrator.
    NotPermitted(PathBuf),
    /// Undo couldn't move an item out of the Trash: macOS refuses that without
    /// Full Disk Access. The path is where the item came from.
    TrashAccess(PathBuf),
    /// Put Back: the folder an item came from no longer exists. Nothing moved;
    /// the UI offers to recreate it.
    FolderGone(PathBuf),
}

impl fmt::Display for OpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = |p: &Path| p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into());
        match self {
            OpError::InvalidName(why) => write!(f, "That name can't be used: {why}"),
            OpError::NameTaken(p) => write!(f, "The name “{}” is already taken", name(p)),
            OpError::IntoItself(p) => write!(f, "“{}” can't be moved into itself", name(p)),
            OpError::NotFound(p) => write!(f, "“{}” no longer exists", name(p)),
            OpError::WouldOverwrite(p) => write!(f, "Undo stopped: “{}” is in the way", name(p)),
            OpError::Changed(p) => write!(f, "“{}” isn't the file Crow acted on; it changed outside Crow", name(p)),
            OpError::NotUndoable => write!(f, "This can't be undone"),
            OpError::NotAFolder(p) => write!(f, "“{}” is not a folder", name(p)),
            OpError::Cancelled => write!(f, "Cancelled"),
            OpError::SourceChanged(p) => write!(f, "“{}” changed while it was being copied", name(p)),
            OpError::RestoreBlocked { target, trashed, error } => {
                write!(f, "“{}” couldn't be put back from the Trash at “{}”: {error}", name(target), trashed.display())
            }
            OpError::SourceKept { source, target, error } => {
                write!(
                    f,
                    "“{}” was copied to “{}”, but the original couldn't be sent to the Trash: {error}",
                    name(source),
                    name(target)
                )
            }
            OpError::CannotTrashSource(path, error) => {
                write!(f, "“{}” was left in place because it couldn't be sent to the Trash: {error}", name(path))
            }
            OpError::WouldSkipSpecialFiles(path, skipped) => {
                write!(f, "“{}” was left in place because copying it would skip {skipped}", name(path))
            }
            OpError::Unsupported(p, what) => write!(f, "“{}”: {what} isn't supported on this volume", name(p)),
            OpError::InCloudOnly(p) => write!(f, "“{}” is in iCloud only. Download it first.", name(p)),
            OpError::BatchChanged(p) => {
                write!(f, "“{}” changed since the preview; nothing was renamed", name(p))
            }
            OpError::BatchRecovery { items } => {
                write!(f, "Batch rename couldn't restore {} item(s). Kept data:", items.len())?;
                for item in items {
                    write!(
                        f,
                        " “{}” is at “{}” (wanted “{}”)",
                        item.original.display(),
                        item.current.display(),
                        item.intended.display()
                    )?;
                }
                Ok(())
            }
            OpError::PartlyUndone { error, .. } => error.fmt(f),
            OpError::Io(p, e) => write!(f, "“{}”: {e}", name(p)),
            OpError::ReadOnly(p) => write!(f, "“{}” is on a read-only volume", name(p)),
            OpError::Locked(p) => write!(f, "“{}” is locked", name(p)),
            OpError::TrashLocked(paths) => match &paths[..] {
                [one] => write!(f, "“{}” is locked", name(one)),
                many => write!(f, "{} items are locked", many.len()),
            },
            OpError::NotPermitted(p) => write!(f, "You don't have permission to change “{}”", name(p)),
            OpError::TrashAccess(p) => {
                write!(f, "Crow can't take “{}” out of the Trash. Allow Full Disk Access in System Settings.", name(p))
            }
            OpError::SomeFailed { failed: 1, first } => first.fmt(f),
            OpError::SomeFailed { failed, first } => write!(f, "{first} ({} more items weren't changed)", failed - 1),
            OpError::FolderGone(p) => write!(f, "The folder “{}” no longer exists", name(p)),
        }
    }
}

impl std::error::Error for OpError {}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> OpError + '_ {
    move |e| io_error(path, e)
}

/// The system refuses a change to a locked item, or inside a locked folder, with
/// a bare "Operation not permitted": say which is locked.
fn io_error(path: &Path, error: io::Error) -> OpError {
    if error.raw_os_error() == Some(libc::EPERM)
        && let Some(locked) = attributes::locked_by(path)
    {
        return OpError::Locked(locked);
    }
    OpError::Io(path.to_path_buf(), Arc::new(error))
}

/// Run `act` on a locked item with the lock lifted, then lock it again wherever
/// it is: at `end` of what `act` returned, or still at `path` if it failed.
fn with_lock_lifted<T>(
    path: &Path,
    act: impl FnOnce() -> Result<T, OpError>,
    end: impl FnOnce(&T) -> PathBuf,
) -> Result<T, OpError> {
    attributes::write(path, attributes::Value::Locked(false)).map_err(|e| metadata_error(path, e))?;
    let result = act();
    let now = result.as_ref().map_or_else(|_| path.to_path_buf(), end);
    relock(&now);
    result
}

fn relock(path: &Path) {
    if let Err(e) = attributes::write(path, attributes::Value::Locked(true)) {
        warn(&format!("could not lock {} again: {e}", path.display()));
    }
}

/// Undo and Redo of an item that may be locked: `act` with the lock lifted when
/// the operation moved it that way, refused when someone locked it since.
fn keeping_lock<T>(
    locked: &[FileIdentity],
    path: &Path,
    act: impl FnOnce() -> Result<T, OpError>,
    end: impl FnOnce(&T) -> PathBuf,
) -> Result<T, OpError> {
    if !attributes::is_locked(path) {
        return act();
    }
    let kept = identity(path).map_err(io_err(path))?;
    if !locked.iter().any(|id| id.same_object(&kept)) {
        return Err(OpError::Locked(path.to_path_buf()));
    }
    with_lock_lifted(path, act, end)
}

// ----- names -----

/// Split "report.pdf" into ("report", ".pdf"). Folders keep their whole name,
/// except packages ("Tool.app"), like Finder. Shared with the batch-rename
/// transform in `crow-core`, so both preserve exactly the same extension.
pub fn split_name(name: &str, is_dir: bool) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && (!is_dir || cached_extension(&name[i + 1..])) => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// `split_name` over raw bytes, so names that are not UTF-8 keep every byte.
/// The split point is an ASCII dot, so both halves are whole names.
fn split_name_bytes(name: &[u8], is_dir: bool) -> (&[u8], &[u8]) {
    match name.iter().rposition(|&b| b == b'.') {
        Some(i) if i > 0 && (!is_dir || std::str::from_utf8(&name[i + 1..]).is_ok_and(cached_extension)) => {
            (&name[..i], &name[i..])
        }
        _ => (name, &[]),
    }
}

/// "stem{middle}ext" in `dir`, where the stem and extension come from `name` byte for byte.
fn suffixed(dir: &Path, name: &OsStr, is_dir: bool, middle: &str) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let (stem, ext) = split_name_bytes(name.as_bytes(), is_dir);
    let mut bytes = Vec::with_capacity(name.len() + middle.len());
    bytes.extend_from_slice(stem);
    bytes.extend_from_slice(middle.as_bytes());
    bytes.extend_from_slice(ext);
    dir.join(OsString::from_vec(bytes))
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// The first free name in `dir` from `candidates`.
fn first_free(dir: &Path, candidates: impl Iterator<Item = String>) -> PathBuf {
    candidates.map(|n| dir.join(n)).find(|p| !exists(p)).expect("an unbounded sequence has a free name")
}

/// Finder's "keep both" name: "report 2.pdf", "report 3.pdf", …
pub fn keep_both_name(dir: &Path, name: &str, is_dir: bool) -> PathBuf {
    keep_both_candidates(dir, OsStr::new(name), is_dir)
        .find(|p| !exists(p))
        .expect("an unbounded sequence has a free name")
}

/// "report 2.pdf", "report 3.pdf", … without checking the disk.
fn keep_both_candidates<'a>(dir: &'a Path, name: &'a OsStr, is_dir: bool) -> impl Iterator<Item = PathBuf> + 'a {
    (2..).map(move |n| suffixed(dir, name, is_dir, &format!(" {n}")))
}

/// "report copy.pdf", "report copy 2.pdf", … without checking the disk.
fn copy_candidates<'a>(dir: &'a Path, name: &'a OsStr, is_dir: bool) -> impl Iterator<Item = PathBuf> + 'a {
    std::iter::once(" copy".to_owned())
        .chain((2..).map(|n| format!(" copy {n}")))
        .map(move |middle| suffixed(dir, name, is_dir, &middle))
}

/// Finder's duplicate name: "report copy.pdf", "report copy 2.pdf", …
pub fn copy_name(dir: &Path, name: &str, is_dir: bool) -> PathBuf {
    copy_candidates(dir, OsStr::new(name), is_dir).find(|p| !exists(p)).expect("an unbounded sequence has a free name")
}

/// The name a new folder gets before you rename it.
pub fn untitled_folder(dir: &Path) -> PathBuf {
    first_free(dir, std::iter::once("untitled folder".to_owned()).chain((2..).map(|n| format!("untitled folder {n}"))))
}

/// The name a new file gets before you rename it. No extension: the file is empty,
/// and a made-up type (".txt") would decide for the user what it becomes.
pub fn untitled_file(dir: &Path) -> PathBuf {
    first_free(dir, std::iter::once("untitled".to_owned()).chain((2..).map(|n| format!("untitled {n}"))))
}

/// Why `name` can't be a file name, if it can't.
pub fn check_name(name: &str) -> Result<(), OpError> {
    let why = if name.trim().is_empty() {
        "it is empty"
    } else if name.contains('/') {
        "it contains “/”"
    } else if name.contains('\0') {
        "it contains a NUL character"
    } else if name == "." || name == ".." {
        "it is reserved"
    } else if name.len() > 255 {
        "it is too long"
    } else {
        return Ok(());
    };
    Err(OpError::InvalidName(why.into()))
}

/// The final component with every byte intact, for names built from a source's.
fn file_name_os(path: &Path) -> Result<&OsStr, OpError> {
    path.file_name().ok_or_else(|| OpError::NotFound(path.to_path_buf()))
}

fn file_name(path: &Path) -> Result<String, OpError> {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| OpError::NotFound(path.to_path_buf()))
}

/// Whether `a` and `b` are one directory entry spelled two ways (a case-only or
/// normalization-only rename on a volume that folds names). Two hard links to one
/// inode are different entries, so they are not "the same file".
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let same_inode = match (a.symlink_metadata(), b.symlink_metadata()) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    };
    if !same_inode {
        return false;
    }
    let (Some(parent_a), Some(parent_b)) = (a.parent(), b.parent()) else { return false };
    if !same_directory(parent_a, parent_b) {
        return false;
    }
    let (Some(name_a), Some(name_b)) = (a.file_name(), b.file_name()) else { return false };
    if name_a == name_b {
        return true;
    }
    match (name_a.to_str(), name_b.to_str()) {
        (Some(x), Some(y)) => {
            let folds = NameSemantics { case_sensitive: false, normalization_insensitive: true };
            names_equal(x, y, name_semantics(parent_a).unwrap_or(folds))
        }
        _ => false,
    }
}

/// Whether both paths name the same folder, following symlinks. Used to see that
/// "move into this folder" through a symlinked parent is already there.
fn same_directory(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    a == b
        || matches!(
            (a.metadata(), b.metadata()),
            (Ok(x), Ok(y)) if x.dev() == y.dev() && x.ino() == y.ino()
        )
}

/// Finder's duplicate name, also avoiding names this plan already claimed.
fn copy_name_avoiding(dir: &Path, name: &OsStr, is_dir: bool, reserved: &HashMap<PathBuf, ()>) -> PathBuf {
    copy_candidates(dir, name, is_dir)
        .find(|p| !exists(p) && !reserved.contains_key(p))
        .expect("an unbounded sequence has a free name")
}

/// Visit `path` and everything under it, not following links, with each item's
/// metadata. Cancellation is checked between folders, so a huge tree is interruptible.
fn walk_tree(
    path: &Path,
    cancel: &AtomicBool,
    visit: &mut dyn FnMut(&Path, &std::fs::Metadata) -> Result<(), OpError>,
) -> Result<(), OpError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(OpError::Cancelled);
    }
    let meta = path.symlink_metadata().map_err(io_err(path))?;
    visit(path, &meta)?;
    if !meta.is_dir() {
        return Ok(());
    }
    // A worklist, not recursion: a tree thousands of folders deep must not
    // overflow the planning thread's stack.
    let mut folders = vec![path.to_path_buf()];
    while let Some(folder) = folders.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(OpError::Cancelled);
        }
        for entry in std::fs::read_dir(&folder).map_err(io_err(&folder))? {
            let entry = entry.map_err(io_err(&folder))?;
            let child = entry.path();
            let meta = child.symlink_metadata().map_err(io_err(&child))?;
            visit(&child, &meta)?;
            if meta.is_dir() {
                folders.push(child);
            }
        }
    }
    Ok(())
}

/// The bytes a copy of `meta`'s item moves; a pipe or socket is skipped (0).
fn file_size(path: &Path, meta: &std::fs::Metadata) -> Result<u64, OpError> {
    let file_type = meta.file_type();
    if file_type.is_dir() {
        Ok(0)
    } else if file_type.is_file() || file_type.is_symlink() {
        Ok(meta.len())
    } else if !SkippedSpecialFiles::of(file_type).is_empty() {
        Ok(0)
    } else {
        Err(OpError::Unsupported(path.to_path_buf(), "copying this file type"))
    }
}

/// Bytes under `path` (for progress), not following links. Cancellation is
/// checked inside the traversal, so planning a huge folder is interruptible.
fn tree_size(path: &Path, cancel: &AtomicBool) -> Result<u64, OpError> {
    let mut total = 0u64;
    walk_tree(path, cancel, &mut |path, meta| {
        total += file_size(path, meta)?;
        Ok(())
    })?;
    Ok(total)
}

/// What Compress needs to know about one selected item's tree.
#[derive(Default)]
struct CompressScan {
    bytes: u64,
    /// A pipe or socket somewhere in the tree.
    special: bool,
}

/// Walk `path` for Compress: its bytes and whether it holds a pipe or socket. A cloud
/// placeholder anywhere refuses: reading it would download it (the user chose to say
/// so rather than download behind their back).
fn compress_scan(path: &Path, cancel: &AtomicBool) -> Result<CompressScan, OpError> {
    let mut scan = CompressScan::default();
    walk_tree(path, cancel, &mut |path, meta| {
        if crate::cloud::dataless_metadata(meta) {
            return Err(OpError::InCloudOnly(path.to_path_buf()));
        }
        scan.special |= !SkippedSpecialFiles::of(meta.file_type()).is_empty();
        scan.bytes += file_size(path, meta)?;
        Ok(())
    })?;
    Ok(scan)
}

fn target_identity(path: &Path) -> Result<Option<FileIdentity>, OpError> {
    match identity(path) {
        Ok(id) => Ok(Some(id)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err(path)(e)),
    }
}

/// Whether `into` is the source or lies inside it. The canonical check closes
/// the symlink-to-parent case; a source symlink is copied as a link, so it
/// cannot contain the destination.
fn into_itself(source: &Path, into: &Path) -> bool {
    if into.starts_with(source) {
        return true;
    }
    let Ok(meta) = source.symlink_metadata() else { return false };
    if !meta.is_dir() {
        return false;
    }
    match (std::fs::canonicalize(source), std::fs::canonicalize(into)) {
        (Ok(source), Ok(into)) => into.starts_with(source),
        _ => false,
    }
}

// ----- planning -----

/// Work out what `request` would do, without changing anything.
pub fn plan(request: Request) -> Result<Plan, OpError> {
    static NEVER: AtomicBool = AtomicBool::new(false);
    plan_cancellable(request, &NEVER)
}

/// The paths that are not inside another selected folder, in their order. A
/// selected folder takes its selected children with it (trash, delete, copy, move,
/// duplicate), so acting on the children too would fail or act twice. A symlink
/// to a folder does not take what is lexically below it, and a repeated path
/// counts once.
pub fn outermost(paths: &[PathBuf]) -> Vec<PathBuf> {
    let selected: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let mut seen: HashSet<&Path> = HashSet::new();
    let mut real_dir: HashMap<&Path, bool> = HashMap::new();
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        if !seen.insert(path.as_path()) {
            continue;
        }
        let nested = path.ancestors().skip(1).any(|ancestor| {
            selected.contains(ancestor)
                && *real_dir.entry(ancestor).or_insert_with(|| {
                    std::fs::symlink_metadata(ancestor).is_ok_and(|meta| meta.is_dir() && !meta.is_symlink())
                })
        });
        if !nested {
            out.push(path.clone());
        }
    }
    out
}

/// The paths [`outermost`] keeps, judged by names alone (no disk access), for
/// labels shown before planning. A symlink to a folder with its children selected
/// is the one case where this and `outermost` differ.
fn outermost_by_name(paths: &[PathBuf]) -> Vec<&Path> {
    let selected: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let mut seen: HashSet<&Path> = HashSet::new();
    paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| seen.insert(path) && !path.ancestors().skip(1).any(|a| selected.contains(a)))
        .collect()
}

fn short_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into())
}

/// “a”, “a” and “b”, or “a”, “b” and 4 more.
fn named(paths: &[PathBuf]) -> String {
    named_list(&outermost_by_name(paths))
}

/// [`named`] for every path, nested ones too (tagging acts on each item).
fn named_each(paths: &[PathBuf]) -> String {
    named_list(&paths.iter().map(PathBuf::as_path).collect::<Vec<_>>())
}

fn named_list(paths: &[&Path]) -> String {
    let quoted = |path: &Path| format!("“{}”", short_name(path));
    match paths {
        [] => "nothing".to_owned(),
        [a] => quoted(a),
        [a, b] => format!("{} and {}", quoted(a), quoted(b)),
        [a, b, rest @ ..] => format!("{}, {} and {} more", quoted(a), quoted(b), rest.len()),
    }
}

/// [`Record::part`]'s label. `inverse`: the steps are a reversal of the labelled
/// operation (a move's `to` is where the item came from).
fn part_label(label: &str, steps: &[Step], inverse: bool) -> String {
    if let Some(inner) = label.strip_prefix("Undo ") {
        return format!("Undo {}", part_label(inner, steps, !inverse));
    }
    // A Trash step next to other steps is a replaced target, not one of the items.
    let others = steps.iter().any(|s| !matches!(s, Step::Trashed { .. }));
    let mut items = Vec::new();
    let mut targets = Vec::new();
    for step in steps {
        match step {
            Step::Trashed { original, .. } if !others || inverse => items.push(original.clone()),
            Step::Trashed { .. } => {}
            Step::Restored { original, .. }
            | Step::Created(original, _)
            | Step::Deleted(original)
            | Step::Tagged { path: original, .. }
            | Step::MetadataChanged { path: original, .. }
            | Step::OpenWithChanged { path: original, .. } => items.push(original.clone()),
            Step::Moved { from, to, .. } => {
                let (item, target) = if inverse { (to, from) } else { (from, to) };
                items.push(item.clone());
                targets.push(target.clone());
            }
            Step::BatchRenamed { moves } => {
                return format!("Rename {} item{}", moves.len(), if moves.len() == 1 { "" } else { "s" });
            }
        }
    }
    if inverse {
        // A reversal runs newest first; name the items in the order the operation did.
        items.reverse();
    }
    let folder = |paths: &[PathBuf]| paths.first().and_then(|p| p.parent()).map(short_name);
    match label.split(' ').next() {
        Some("Trash") => format!("Trash {}", named(&items)),
        Some("Duplicate") => format!("Duplicate {}", named(&items)),
        Some("Delete") => format!("Delete {} permanently", named(&items)),
        // The items are the ones put back, not the folders recreated for them.
        Some("Put") => {
            let restored: Vec<PathBuf> = steps
                .iter()
                .filter_map(|step| match step {
                    Step::Restored { original, .. } | Step::Trashed { original, .. } => Some(original.clone()),
                    _ => None,
                })
                .collect();
            let mut restored = restored;
            if inverse {
                restored.reverse();
            }
            if restored.is_empty() { label.to_owned() } else { format!("Put Back {}", named_each(&restored)) }
        }
        // A copy's items are the copies, which sit in the target.
        Some("Copy") => match folder(&items) {
            Some(into) => format!("Copy {} to {into}", named(&items)),
            None => label.to_owned(),
        },
        Some("Move") => match folder(&targets) {
            Some(into) => format!("Move {} to {into}", named(&items)),
            None => label.to_owned(),
        },
        // New File, New Folder and Rename are one step: never split.
        _ => label.to_owned(),
    }
}

/// The label of a request, for the queue, the running row and History. It names
/// the items; New File and New Folder get theirs once made ([`Record::name_creation`]).
pub fn request_label(request: &Request) -> String {
    match request {
        Request::NewFolder { .. } => "New Folder".to_owned(),
        Request::NewFile { .. } => "New File".to_owned(),
        Request::Rename { path, new_name } => format!("Rename “{}” to “{new_name}”", short_name(path)),
        Request::BatchRename { moves } => {
            format!("Rename {} item{}", moves.len(), if moves.len() == 1 { "" } else { "s" })
        }
        Request::Duplicate { paths } => format!("Duplicate {}", named(paths)),
        Request::Copy { paths, into } => format!("Copy {} to {}", named(paths), short_name(into)),
        Request::Move { paths, into } => format!("Move {} to {}", named(paths), short_name(into)),
        Request::Trash { paths } | Request::TrashLocked { paths } => format!("Trash {}", named(paths)),
        Request::DeletePermanently { paths } => format!("Delete {} permanently", named(paths)),
        Request::Compress { paths } => format!("Compress {}", named(paths)),
        Request::MakeAlias { paths } => format!("Make Alias of {}", named(paths)),
        Request::MakeSymlink { paths } => format!("Make Symbolic Link to {}", named(paths)),
        Request::SetTags { paths, add, remove } => tags_label(paths, add, remove),
        Request::SetMetadata { paths, change } => metadata_label(paths, *change),
        Request::SetOpenWith { paths, .. } => open_with_label(paths),
        Request::PutBack { items, .. } => {
            let originals: Vec<PathBuf> = items.iter().map(|item| item.original.clone()).collect();
            format!("Put Back {}", named_each(&originals))
        }
    }
}

/// "Add “Red” to “a.png”", "Remove “Work” from “a”, “b” and 3 more",
/// "Change Tags of “a.png”".
fn tags_label(paths: &[PathBuf], add: &[Tag], remove: &[String]) -> String {
    let list = |names: Vec<&str>| match names.as_slice() {
        [one] => format!("“{one}”"),
        [a, b] => format!("“{a}” and “{b}”"),
        more => format!("{} tags", more.len()),
    };
    match (add.is_empty(), remove.is_empty()) {
        (false, true) => {
            format!("Add {} to {}", list(add.iter().map(|t| t.name.as_str()).collect()), named_each(paths))
        }
        (true, false) => {
            format!("Remove {} from {}", list(remove.iter().map(String::as_str).collect()), named_each(paths))
        }
        _ => format!("Change Tags of {}", named_each(paths)),
    }
}

/// "Lock “a.txt”", "Change Permissions of 3 items".
fn open_with_label(paths: &[PathBuf]) -> String {
    format!("Change Open With of {}", named(paths))
}

fn metadata_label(paths: &[PathBuf], change: Change) -> String {
    let verb = match change {
        Change::Mode { .. } => "Change Permissions of",
        Change::Locked(true) => "Lock",
        Change::Locked(false) => "Unlock",
        Change::HideExtension(true) => "Hide Extension of",
        Change::HideExtension(false) => "Show Extension of",
        Change::Enclosed => "Apply Permissions to Enclosed Items of",
    };
    format!("{verb} {}", named_each(paths))
}

/// The request with every path list reduced to its outermost paths.
fn without_nested_paths(request: Request) -> Request {
    let reduce = |paths: Arc<[PathBuf]>| -> Arc<[PathBuf]> {
        let reduced = outermost(&paths);
        if reduced.len() == paths.len() { paths } else { reduced.into() }
    };
    match request {
        Request::Duplicate { paths } => Request::Duplicate { paths: reduce(paths) },
        Request::Copy { paths, into } => Request::Copy { paths: reduce(paths), into },
        Request::Move { paths, into } => Request::Move { paths: reduce(paths), into },
        Request::Trash { paths } => Request::Trash { paths: reduce(paths) },
        Request::TrashLocked { paths } => Request::TrashLocked { paths: reduce(paths) },
        Request::DeletePermanently { paths } => Request::DeletePermanently { paths: reduce(paths) },
        Request::Compress { paths } => Request::Compress { paths: reduce(paths) },
        // A folder's own walk covers the folders selected inside it.
        Request::SetMetadata { paths, change: Change::Enclosed } => {
            Request::SetMetadata { paths: reduce(paths), change: Change::Enclosed }
        }
        other => other,
    }
}

/// Put Back: each item's free target in its original folder. Read-only.
fn plan_put_back(
    items: &[PutBackItem],
    recreate_folders: bool,
    reserved: &mut HashMap<PathBuf, ()>,
) -> Result<Vec<PlannedItem>, OpError> {
    let mut planned = Vec::with_capacity(items.len());
    for item in items {
        let source = identity(&item.trashed).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => OpError::NotFound(item.trashed.clone()),
            _ => io_err(&item.trashed)(e),
        })?;
        let parent = item.original.parent().ok_or_else(|| OpError::NotFound(item.original.clone()))?;
        let name = file_name_os(&item.original)?;
        match std::fs::metadata(parent) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(OpError::NotAFolder(parent.to_path_buf())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !recreate_folders {
                    return Err(OpError::FolderGone(outermost_missing(parent)));
                }
            }
            Err(e) => return Err(io_err(parent)(e)),
        }
        let is_dir = source.kind == EntryKind::Dir && !read_package_path(&item.trashed);
        let target = if exists(&item.original) || reserved.contains_key(&item.original) {
            keep_both_avoiding(parent, name, is_dir, reserved)
        } else {
            item.original.clone()
        };
        reserved.insert(target.clone(), ());
        planned.push(PlannedItem {
            source: Some(item.trashed.clone()),
            target,
            conflict: false,
            bytes: 0,
            source_identity: Some(source),
            target_identity: None,
        });
    }
    Ok(planned)
}

/// The outermost missing folder on the way to `path` ("Projects" when
/// `Projects/2026` are both gone), the one the user is asked to recreate.
fn outermost_missing(path: &Path) -> PathBuf {
    let mut missing = path.to_path_buf();
    for ancestor in path.ancestors().skip(1) {
        if exists(ancestor) {
            break;
        }
        missing = ancestor.to_path_buf();
    }
    missing
}

fn keep_both_avoiding(dir: &Path, name: &OsStr, is_dir: bool, reserved: &HashMap<PathBuf, ()>) -> PathBuf {
    keep_both_candidates(dir, name, is_dir)
        .find(|candidate| !exists(candidate) && !reserved.contains_key(candidate))
        .expect("keep-both candidates are unbounded")
}

/// [`plan`], with a cancellation check between entries and inside tree measurement.
pub fn plan_cancellable(request: Request, cancel: &AtomicBool) -> Result<Plan, OpError> {
    let request = without_nested_paths(request);
    let mut reserved: HashMap<PathBuf, ()> = HashMap::new();
    let mut compress_staged = false;
    let items = match &request {
        Request::NewFolder { parent } => vec![PlannedItem {
            source: None,
            target: untitled_folder(parent),
            conflict: false,
            bytes: 0,
            source_identity: None,
            target_identity: None,
        }],
        Request::NewFile { parent } => vec![PlannedItem {
            source: None,
            target: untitled_file(parent),
            conflict: false,
            bytes: 0,
            source_identity: None,
            target_identity: None,
        }],
        Request::Rename { path, new_name } => {
            check_name(new_name)?;
            if !exists(path) {
                return Err(OpError::NotFound(path.clone()));
            }
            if attributes::is_locked(path) {
                return Err(OpError::Locked(path.clone()));
            }
            let target = path.with_file_name(new_name);
            // A case-only rename on a case-insensitive volume finds "itself" at the target.
            if exists(&target) && !same_file(path, &target) {
                return Err(OpError::NameTaken(target));
            }
            file_name(path)?;
            vec![PlannedItem {
                source: Some(path.clone()),
                target,
                conflict: false,
                bytes: 0,
                source_identity: None,
                target_identity: None,
            }]
        }
        Request::BatchRename { moves } => {
            let renamed = moves.iter().filter(|entry| entry.source != entry.target);
            if let Some(entry) = renamed.into_iter().find(|entry| attributes::is_locked(&entry.source)) {
                return Err(OpError::Locked(entry.source.clone()));
            }
            plan_approved_moves(moves)?
        }
        Request::Duplicate { paths } => {
            let mut items = Vec::new();
            for path in paths.iter() {
                if cancel.load(Ordering::Relaxed) {
                    return Err(OpError::Cancelled);
                }
                let source = identity(path).map_err(io_err(path))?;
                let parent = path.parent().ok_or_else(|| OpError::NotFound(path.clone()))?;
                let is_dir = source.kind == EntryKind::Dir && !read_package_path(path);
                let target = copy_name_avoiding(parent, file_name_os(path)?, is_dir, &reserved);
                reserved.insert(target.clone(), ());
                items.push(PlannedItem {
                    source: Some(path.clone()),
                    target,
                    conflict: false,
                    bytes: tree_size(path, cancel)?,
                    source_identity: Some(source),
                    target_identity: None,
                });
            }
            items
        }
        Request::Copy { paths, into } | Request::Move { paths, into } => {
            let moving = matches!(request, Request::Move { .. });
            match std::fs::metadata(into) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(OpError::NotAFolder(into.clone())),
                Err(e) => return Err(io_err(into)(e)),
            }
            let mut items = Vec::new();
            for source in paths.iter() {
                if cancel.load(Ordering::Relaxed) {
                    return Err(OpError::Cancelled);
                }
                let source_meta = identity(source).map_err(io_err(source))?;
                if into_itself(source, into) {
                    return Err(OpError::IntoItself(source.clone()));
                }
                let name = file_name_os(source)?;
                let target = into.join(name);
                // A symlinked parent names the same folder; moving there is a no-op.
                let same_parent = source.parent().is_some_and(|parent| same_directory(parent, into));
                if moving && same_parent {
                    continue;
                }
                // Refused before anything is copied to another volume.
                if moving && attributes::is_locked(source) {
                    return Err(OpError::Locked(source.clone()));
                }
                // Copying into its own folder makes a copy, as Duplicate does.
                let target = if target == *source || same_parent {
                    let is_dir = source_meta.kind == EntryKind::Dir && !read_package_path(source);
                    copy_name_avoiding(into, name, is_dir, &reserved)
                } else {
                    target
                };
                let target_identity = target_identity(&target)?;
                let conflict = target_identity.is_some() || reserved.contains_key(&target);
                reserved.insert(target.clone(), ());
                items.push(PlannedItem {
                    source: Some(source.clone()),
                    conflict,
                    target,
                    bytes: tree_size(source, cancel)?,
                    source_identity: Some(source_meta),
                    target_identity,
                });
            }
            items
        }
        Request::Trash { paths } | Request::TrashLocked { paths } => {
            if let Some(folder) = paths.iter().filter_map(|p| p.parent()).find(|p| attributes::is_locked(p)) {
                return Err(OpError::Locked(folder.to_path_buf()));
            }
            if matches!(request, Request::Trash { .. }) {
                let locked: Vec<PathBuf> = paths.iter().filter(|p| attributes::is_locked(p)).cloned().collect();
                if !locked.is_empty() {
                    return Err(OpError::TrashLocked(locked));
                }
            }
            paths
                .iter()
                .map(|p| PlannedItem {
                    source: Some(p.clone()),
                    target: p.clone(),
                    conflict: false,
                    bytes: 0,
                    source_identity: None,
                    target_identity: None,
                })
                .collect()
        }
        Request::DeletePermanently { paths } => paths
            .iter()
            .map(|p| PlannedItem {
                source: Some(p.clone()),
                target: p.clone(),
                conflict: false,
                bytes: 0,
                source_identity: None,
                target_identity: None,
            })
            .collect(),
        Request::Compress { paths } => {
            let Some(first) = paths.first() else { return Ok(Plan::empty(request)) };
            let mut bytes = 0u64;
            for path in paths.iter() {
                if cancel.load(Ordering::Relaxed) {
                    return Err(OpError::Cancelled);
                }
                let meta = path.symlink_metadata().map_err(io_err(path))?;
                file_name_os(path)?;
                let scan = compress_scan(path, cancel)?;
                bytes = bytes.saturating_add(scan.bytes);
                compress_staged |= scan.special || !(meta.is_file() || meta.is_dir());
            }
            compress_staged |= paths.len() > 1;
            // Beside the items; a mixed selection (search results) goes beside the
            // first, as Finder does.
            let into = first.parent().ok_or_else(|| OpError::NotFound(first.clone()))?;
            let name = if paths.len() == 1 {
                compress::archive_name(first).ok_or_else(|| OpError::NotFound(first.clone()))?
            } else {
                OsString::from("Archive.zip")
            };
            let wanted = into.join(&name);
            let target = if exists(&wanted) {
                keep_both_candidates(into, &name, false).find(|p| !exists(p)).expect("an unbounded sequence")
            } else {
                wanted
            };
            vec![PlannedItem {
                source: Some(first.clone()),
                target,
                conflict: false,
                bytes,
                source_identity: None,
                target_identity: None,
            }]
        }
        Request::SetTags { paths, .. } | Request::SetMetadata { paths, .. } | Request::SetOpenWith { paths, .. } => {
            let mut items = Vec::with_capacity(paths.len());
            let mut seen = HashSet::new();
            for path in paths.iter() {
                if cancel.load(Ordering::Relaxed) {
                    return Err(OpError::Cancelled);
                }
                // Each item as it is: a folder and items inside it are all tagged.
                if seen.insert(path.clone()) {
                    items.push(PlannedItem {
                        source: None,
                        target: path.clone(),
                        conflict: false,
                        bytes: 0,
                        source_identity: None,
                        target_identity: None,
                    });
                }
            }
            // Taking read or search away from a folder: what is inside it goes first.
            if let Request::SetMetadata { change: Change::Mode { who: Who::Owner, access }, .. } = &request
                && matches!(access, Access::WriteOnly | Access::NoAccess)
            {
                items.sort_by_key(|item| std::cmp::Reverse(item.target.components().count()));
            }
            items
        }
        Request::PutBack { items, recreate_folders } => plan_put_back(items, *recreate_folders, &mut reserved)?,
        Request::MakeAlias { paths } | Request::MakeSymlink { paths } => {
            let kind = if matches!(request, Request::MakeAlias { .. }) { LinkKind::Alias } else { LinkKind::Symlink };
            let mut items = Vec::new();
            for path in paths.iter() {
                if cancel.load(Ordering::Relaxed) {
                    return Err(OpError::Cancelled);
                }
                let source = identity(path).map_err(io_err(path))?;
                let parent = path.parent().ok_or_else(|| OpError::NotFound(path.clone()))?;
                let target = link::link_candidates(parent, file_name_os(path)?, kind)
                    .find(|p| !exists(p) && !reserved.contains_key(p))
                    .expect("an unbounded sequence has a free name");
                reserved.insert(target.clone(), ());
                items.push(PlannedItem {
                    source: Some(path.clone()),
                    target,
                    conflict: false,
                    bytes: 0,
                    source_identity: Some(source),
                    target_identity: None,
                });
            }
            items
        }
    };
    let total_bytes = items.iter().map(|i| i.bytes).sum();
    let label = match &request {
        // Counts what will really be renamed.
        Request::BatchRename { .. } => {
            format!("Rename {} item{}", items.len(), if items.len() == 1 { "" } else { "s" })
        }
        _ => request_label(&request),
    };
    Ok(Plan { request, items, label, total_bytes, compress_staged })
}

// ----- low-level moves and copies -----

/// Rename without ever replacing: fails with `AlreadyExists` if `to` exists,
/// and with `CrossesDevices` when `to` is on another volume.
pub fn rename_no_clobber(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let (f, t) = (CString::new(from.as_os_str().as_bytes())?, CString::new(to.as_os_str().as_bytes())?);
        // SAFETY: both are valid NUL-terminated paths for the duration of the call.
        if unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let (f, t) = (CString::new(from.as_os_str().as_bytes())?, CString::new(to.as_os_str().as_bytes())?);
        // SAFETY: both are valid NUL-terminated paths for the duration of the call.
        if unsafe { libc::renameat2(libc::AT_FDCWD, f.as_ptr(), libc::AT_FDCWD, t.as_ptr(), libc::RENAME_NOREPLACE) }
            == 0
        {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (from, to);
        Err(io::Error::new(io::ErrorKind::Unsupported, "no verified no-clobber rename on this platform"))
    }
}

/// Remove a file, symlink or tree. Missing is success.
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Delete `path` for good, locked items in it included: the confirmation named
/// them. Every lock is lifted before anything is removed, so one that can't be
/// leaves the whole item as it was.
pub(crate) fn remove_locked_tree(path: &Path) -> Result<(), OpError> {
    // The folder around it is not part of what was asked.
    if let Some(folder) = path.parent().filter(|folder| attributes::is_locked(folder)) {
        return Err(OpError::Locked(folder.to_path_buf()));
    }
    let mut lifted = Vec::new();
    let result = attributes::locked_within(std::slice::from_ref(&path.to_path_buf()))
        .into_iter()
        .try_for_each(|item| {
            let unlocked = attributes::write(&item, attributes::Value::Locked(false));
            unlocked.map_err(|e| metadata_error(&item, e))?;
            lifted.push(item);
            Ok(())
        })
        .and_then(|()| remove_tree(path).map_err(|e| io_error(path, e)));
    if result.is_err() {
        for item in lifted.iter().rev().filter(|item| item.symlink_metadata().is_ok()) {
            relock(item);
        }
    }
    result
}

/// crow-fs has no logging dependency; failures to clean up are rare enough for stderr.
pub(crate) fn warn(message: &str) {
    eprintln!("crow-fs: {message}");
}

// ----- undo -----

/// The identity a forwarded step should carry: the recorded one, unless a later move
/// gave the item a new object (a cross-volume copy).
fn newest(recorded: &Option<FileIdentity>, moved: Option<FileIdentity>) -> Option<FileIdentity> {
    match (recorded, moved) {
        (Some(recorded), Some(moved)) if !recorded.same_object(&moved) => Some(moved),
        _ => recorded.clone(),
    }
}

/// How strictly undo compares a path with the identity recorded for it.
#[derive(Clone, Copy)]
enum Match {
    /// Same device, inode and kind: the user may have edited the file.
    Object,
    /// Also the size and modification time a rename keeps (items in the Trash).
    AfterRename,
}

/// Whether `path` still holds the object `expected` describes. A path that is gone is
/// left to the caller (it has its own message); a step recorded without an identity
/// cannot be vouched for, so it refuses too.
fn verify(path: &Path, expected: &Option<FileIdentity>, how: Match) -> Result<(), OpError> {
    match check_item(path, expected, matches!(how, Match::AfterRename)).map_err(io_err(path))? {
        ItemState::Gone | ItemState::Same => Ok(()),
        ItemState::Changed => Err(OpError::Changed(path.to_path_buf())),
    }
}

/// Reverse `record`, newest step first. Returns the record of the reversal (undoing
/// that redoes the original). Stops at the first step it can't reverse safely;
/// the steps reversed before that stay reversed and come back in
/// [`OpError::PartlyUndone`], so the caller can keep them redoable.
pub fn undo(record: &Record, trash: &dyn Trash) -> Result<Record, OpError> {
    if !record.is_undoable() {
        return Err(OpError::NotUndoable);
    }
    let mut reversed =
        Record { label: format!("Undo {}", record.label), steps: Vec::new(), locked: record.locked.clone() };
    let mut missing = None;
    if let Err((error, kept)) = undo_steps(record, trash, &mut reversed, &mut missing) {
        // Steps run newest first, so what was not reversed is a prefix of the record.
        return Err(if reversed.steps.is_empty() {
            error
        } else {
            OpError::PartlyUndone { reversed, kept, error: Box::new(error) }
        });
    }
    if reversed.steps.is_empty()
        && let Some(path) = missing
    {
        return Err(OpError::NotFound(path));
    }
    Ok(reversed)
}

/// Reverse `record`'s steps newest first into `reversed`, stopping at the first
/// refusal. The error comes with how many leading steps were left in place.
fn undo_steps(
    record: &Record,
    trash: &dyn Trash,
    reversed: &mut Record,
    missing: &mut Option<PathBuf>,
) -> Result<(), (OpError, usize)> {
    for (at, step) in record.steps.iter().enumerate().rev() {
        undo_step(step, trash, reversed, missing).map_err(|error| (error, at + 1))?;
    }
    Ok(())
}

/// Reverse one step into `reversed`.
fn undo_step(
    step: &Step,
    trash: &dyn Trash,
    reversed: &mut Record,
    missing: &mut Option<PathBuf>,
) -> Result<(), OpError> {
    match step {
        Step::Created(path, expected) => {
            // Undoing a creation moves it to the Trash rather than deleting it.
            // An item already gone is skipped, but an undo that changes nothing fails.
            if !exists(path) {
                missing.get_or_insert_with(|| path.clone());
                return Ok(());
            }
            // The user's own edits are fine; a different object under the name is not.
            verify(path, expected, Match::Object)?;
            let trashed =
                keeping_lock(&reversed.locked, path, || trash.trash(path).map_err(io_err(path)), PathBuf::clone)?;
            let identity = identity(&trashed).ok();
            reversed.steps.push(Step::Trashed { original: path.clone(), trashed, identity });
        }
        Step::Moved { from, to, identity: expected } => {
            if exists(from) && !same_file(from, to) {
                return Err(OpError::WouldOverwrite(from.clone()));
            }
            verify(to, expected, Match::Object)?;
            if same_file(from, to) {
                std::fs::rename(to, from).map_err(io_err(to))?;
            } else {
                job::move_item(to, from, Some(trash))?;
            }
            let identity = identity(from).ok();
            reversed.steps.push(Step::Moved { from: to.clone(), to: from.clone(), identity });
        }
        Step::BatchRenamed { moves } => {
            let inverse: Vec<BatchRenameEntry> = moves
                .iter()
                .map(|entry| BatchRenameEntry {
                    source: entry.target.clone(),
                    target: entry.source.clone(),
                    identity: entry.identity.clone(),
                })
                .collect();
            let undone = execute_batch(&inverse, &|| false, &mut |_| {}, &BatchHooks::default())?;
            reversed.steps.push(Step::BatchRenamed { moves: undone });
        }
        Step::Trashed { original, trashed, identity: expected } => {
            if exists(original) {
                return Err(OpError::WouldOverwrite(original.clone()));
            }
            // Nothing edits a file in the Trash, so its content indicators must still match.
            verify(trashed, expected, Match::AfterRename)?;
            keeping_lock(&reversed.locked, trashed, || job::move_item(trashed, original, None), |_| original.clone())
                .map_err(|error| trash_refusal(error, trashed, original))?;
            let identity = identity(original).ok();
            reversed.steps.push(Step::Restored { original: original.clone(), trashed: trashed.clone(), identity });
        }
        Step::Restored { original, identity: expected, .. } => {
            // The redo of a restore: trash the item again through the Trash, so
            // it gets a fresh entry (Put Back keeps working) at whatever name is free.
            if !exists(original) {
                return Err(OpError::NotFound(original.clone()));
            }
            verify(original, expected, Match::Object)?;
            let trash_it = || trash.trash(original).map_err(io_err(original));
            let trashed = keeping_lock(&reversed.locked, original, trash_it, PathBuf::clone)?;
            let identity = identity(&trashed).ok();
            reversed.steps.push(Step::Trashed { original: original.clone(), trashed, identity });
        }
        Step::Tagged { path, before, after, identity: expected } => {
            if !exists(path) {
                return Err(OpError::NotFound(path.clone()));
            }
            verify(path, expected, Match::Object)?;
            let now = crate::tags::read(path).map_err(io_err(path))?;
            if !crate::tags::same_set(&now, after) {
                return Err(OpError::Changed(path.clone()));
            }
            crate::tags::write(path, before).map_err(|e| tag_error(path, e))?;
            let identity = identity(path).ok();
            reversed.steps.push(Step::Tagged {
                path: path.clone(),
                before: after.clone(),
                after: before.clone(),
                identity,
            });
        }
        Step::OpenWithChanged { path, before, after, identity: expected } => {
            if !exists(path) {
                return Err(OpError::NotFound(path.clone()));
            }
            verify(path, expected, Match::Object)?;
            if attributes::read_open_with(path).map_err(io_err(path))? != *after {
                return Err(OpError::Changed(path.clone()));
            }
            attributes::write_open_with(path, before.as_deref()).map_err(|e| metadata_error(path, e))?;
            let identity = identity(path).ok();
            reversed.steps.push(Step::OpenWithChanged {
                path: path.clone(),
                before: after.clone(),
                after: before.clone(),
                identity,
            });
        }
        Step::MetadataChanged { path, before, after, identity: expected } => {
            if !exists(path) {
                return Err(OpError::NotFound(path.clone()));
            }
            verify(path, expected, Match::Object)?;
            if crate::attributes::read(path, *after).map_err(io_err(path))? != *after {
                return Err(OpError::Changed(path.clone()));
            }
            crate::attributes::write(path, *before).map_err(|e| metadata_error(path, e))?;
            let identity = identity(path).ok();
            reversed.steps.push(Step::MetadataChanged { path: path.clone(), before: *after, after: *before, identity });
        }
        Step::Deleted(path) => return Err(OpError::NotFound(path.clone())),
    }
    Ok(())
}

/// Say that Full Disk Access is missing when `error`, from moving `trashed` back
/// to `original`, is macOS keeping the Trash to itself: "Operation not permitted",
/// in a folder that can't be listed either.
fn trash_refusal(error: OpError, trashed: &Path, original: &Path) -> OpError {
    let refused = matches!(&error, OpError::Io(_, cause) if cause.raw_os_error() == Some(libc::EPERM));
    let unlistable = || {
        trashed
            .parent()
            .is_some_and(|trash| fs::read_dir(trash).is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied))
    };
    if refused && unlistable() { OpError::TrashAccess(original.to_path_buf()) } else { error }
}

/// A failed attribute write, saying why: a read-only volume, a locked item or
/// someone else's.
pub(crate) fn metadata_error(path: &Path, error: io::Error) -> OpError {
    if matches!(error.raw_os_error(), Some(libc::EPERM | libc::EACCES))
        && let Ok(attributes) = crate::attributes::attributes(path)
    {
        if attributes.locked {
            return OpError::Locked(path.to_path_buf());
        }
        if !attributes.owned {
            return OpError::NotPermitted(path.to_path_buf());
        }
    }
    tag_error(path, error)
}

/// A failed tag write, with a read-only volume said plainly.
pub(crate) fn tag_error(path: &Path, error: io::Error) -> OpError {
    if error.raw_os_error() == Some(libc::EROFS) {
        OpError::ReadOnly(path.to_path_buf())
    } else {
        OpError::Io(path.to_path_buf(), Arc::new(error))
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn a_refusal_from_an_unreadable_trash_names_full_disk_access() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (trashed, original) = (dir.path().join("a 2.txt"), Path::new("/home/a.txt"));
        let eperm = || OpError::Io(trashed.clone(), Arc::new(io::Error::from_raw_os_error(libc::EPERM)));
        // A Trash that can be listed refused for some other reason.
        assert!(matches!(trash_refusal(eperm(), &trashed, original), OpError::Io(..)));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o100)).unwrap();
        let refused = trash_refusal(eperm(), &trashed, original);
        let other = trash_refusal(OpError::NotFound(trashed.clone()), &trashed, original);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            refused.to_string(),
            "Crow can't take “a.txt” out of the Trash. Allow Full Disk Access in System Settings."
        );
        assert!(matches!(other, OpError::NotFound(..)), "{other:?}");
    }
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    fn bytes_path(dir: &Path, name: &[u8]) -> PathBuf {
        dir.join(OsString::from_vec(name.to_vec()))
    }

    #[test]
    fn generated_names_keep_the_bytes_of_non_utf8_names() {
        let dir = Path::new("/crow-no-such-folder");
        let name = OsStr::from_bytes(b"foo\xfe.txt");
        let reserved = HashMap::new();
        assert_eq!(copy_name_avoiding(dir, name, false, &reserved), bytes_path(dir, b"foo\xfe copy.txt"));
        let other = copy_name_avoiding(dir, OsStr::from_bytes(b"foo\xff.txt"), false, &reserved);
        assert_ne!(copy_name_avoiding(dir, name, false, &reserved), other, "two bad names stay two names");
        assert_eq!(keep_both_candidates(dir, name, false).next().unwrap(), bytes_path(dir, b"foo\xfe 2.txt"));
        assert_eq!(suffixed(dir, OsStr::from_bytes(b"T\xfe.app"), true, " copy"), bytes_path(dir, b"T\xfe copy.app"));
    }

    #[test]
    fn pkg_is_a_package_everywhere() {
        assert_eq!(split_name("Setup.pkg", true), ("Setup", ".pkg"));
        assert!(crate::listing::is_package_name("Setup.pkg"));
        assert!(crate::listing::is_package_name("Tool.APP"));
        assert!(!crate::listing::is_package_name("v1.2"));
    }
}
