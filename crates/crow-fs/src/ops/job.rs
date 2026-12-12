//! Job execution for the file operation engine: stable job/item/attempt ids,
//! ordered events, pause/cancel gates, staging, late conflicts and Replace.
//!
//! A synchronous `execute` entry point exists for the engine's own tests.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::batch::{register_staging, unregister_staging};
use super::*;
use crate::attributes;

/// A long-lived id for one accepted job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct JobId(pub u64);

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "job-{}", self.0)
    }
}

static NEXT_JOB: AtomicU64 = AtomicU64::new(1);

fn next_job_id() -> JobId {
    JobId(NEXT_JOB.fetch_add(1, Ordering::Relaxed))
}

/// Identifies one conflict prompt. A reply for any other key is a no-op.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConflictKey {
    pub job_id: JobId,
    pub item_index: usize,
    pub attempt: u32,
}

/// Why the engine is asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictReason {
    /// The target was taken when the plan was made.
    Exists,
    /// A free target became occupied before commit.
    Appeared,
    /// The target an earlier plan or decision was based on is now a different object.
    Changed,
}

/// One conflict prompt, scoped to the exact job/item/attempt.
#[derive(Clone, Debug)]
pub struct Conflict {
    pub key: ConflictKey,
    pub source: PathBuf,
    pub target: PathBuf,
    /// No-follow identity observed for this attempt.
    pub observed: FileIdentity,
    /// The identity the plan-time choice or previous conflict decision covered, if any.
    pub previous: Option<FileIdentity>,
    pub reason: ConflictReason,
    pub choices: [Resolution; 3],
    /// The current apply-to-all policy, if the user set one.
    pub policy: Option<Resolution>,
    /// Set when that policy answered this conflict without waiting.
    pub auto: Option<Resolution>,
}

/// Everything the worker reports. Progress is coalesced; transitions are not.
#[derive(Clone, Debug)]
pub enum JobEvent {
    Started { job_id: JobId, total_items: usize, total_bytes: u64, pause_supported: bool },
    Progress { job_id: JobId, progress: Progress },
    PauseAcknowledged { job_id: JobId, progress: Progress },
    Conflict(Conflict),
    Terminal { job_id: JobId, outcome: Arc<Outcome> },
}

/// How to run a job. Existing callers can pre-resolve plan conflicts and keep
/// Keep Both as the default for anything that appears later.
#[derive(Clone)]
pub struct JobOptions {
    /// Plan-time choices, by target path.
    pub resolutions: HashMap<PathBuf, Resolution>,
    /// Used when a plan-time conflict has no entry in `resolutions`.
    pub initial_default: Option<Resolution>,
    /// Used for a conflict that appears after planning. The app leaves this `None`
    /// so every late conflict waits for the current decision.
    pub late_default: Option<Resolution>,
    /// At most one progress event per interval. Zero emits every update.
    pub progress_interval: Duration,
    /// Writes Compress's archive. The default runs `/usr/bin/ditto`.
    pub archiver: Arc<dyn Archiver>,
    /// Writes Make Alias's alias files. The default can't (it needs AppKit): the app
    /// passes `crow-macos`'s writer.
    pub alias_writer: Arc<dyn AliasWriter>,
    #[cfg(test)]
    pub(crate) hooks: Option<TestHooks>,
}

impl Default for JobOptions {
    fn default() -> Self {
        Self {
            resolutions: HashMap::new(),
            initial_default: None,
            late_default: None,
            progress_interval: Duration::from_millis(33),
            archiver: Arc::new(Ditto),
            alias_writer: Arc::new(NoAliasWriter),
            #[cfg(test)]
            hooks: None,
        }
    }
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct TestHooks {
    pub after_stage: Option<Arc<dyn Fn() + Send + Sync>>,
    pub before_commit: Option<Arc<dyn Fn() + Send + Sync>>,
    pub before_replace_trash: Option<Arc<dyn Fn() + Send + Sync>>,
    pub after_replace_trash: Option<Arc<dyn Fn() + Send + Sync>>,
    pub before_source_retire: Option<Arc<dyn Fn() + Send + Sync>>,
    pub on_first_bytes: Option<Arc<dyn Fn() + Send + Sync>>,
    pub after_commit: Option<Arc<dyn Fn() + Send + Sync>>,
    pub before_batch_stage: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    pub before_batch_place: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    pub before_batch_restore: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    /// Test-only: take the non-clone byte-copy path.
    pub no_clone: bool,
    /// Test-only: take the cross-volume move path without a second volume.
    pub force_cross_device: bool,
}

/// A running job. Dropping it does not stop the worker; call [`Job::cancel`] or
/// [`Job::wait`].
pub struct Job {
    id: JobId,
    label: String,
    control: Arc<JobControl>,
    thread: Option<JoinHandle<Arc<Outcome>>>,
}

impl Job {
    /// Start `plan` on its own transfer thread. The event sink runs on that
    /// thread, in order, and must not block on the job's own control methods.
    pub fn spawn<F>(plan: Plan, options: JobOptions, trash: Arc<dyn Trash>, mut events: F) -> io::Result<Self>
    where
        F: FnMut(JobEvent) + Send + 'static,
    {
        let id = next_job_id();
        let pause_supported =
            matches!(&plan.request, Request::Copy { .. } | Request::Move { .. } | Request::Duplicate { .. });
        let control = Arc::new(JobControl::new(id, pause_supported));
        let worker_control = control.clone();
        let label = plan.label.clone();
        let thread = std::thread::Builder::new()
            .name(format!("crow-op-{id}"))
            .spawn(move || run_job(id, &plan, &options, trash.as_ref(), &worker_control, None, &mut events))
            .map_err(|e| io::Error::other(format!("could not start the copy worker: {e}")))?;
        Ok(Self { id, label, control, thread: Some(thread) })
    }

    pub fn id(&self) -> JobId {
        self.id
    }

    pub fn pause_supported(&self) -> bool {
        self.control.pause_supported
    }

    /// Request a pause. The worker acknowledges it at the next real checkpoint;
    /// a clone acknowledges only before or after the clone, or between entries.
    pub fn pause(&self) -> bool {
        self.control.request_pause()
    }

    pub fn resume(&self) {
        self.control.resume();
    }

    pub fn cancel(&self) {
        self.control.cancel();
    }

    /// Answer the current conflict. A stale attempt key is ignored.
    pub fn resolve(&self, key: ConflictKey, choice: Resolution, apply_to_all: bool) -> bool {
        self.control.resolve(key, choice, apply_to_all)
    }

    /// Wait for the worker and return its one terminal outcome.
    pub fn wait(mut self) -> Arc<Outcome> {
        let Some(thread) = self.thread.take() else {
            return Arc::new(Outcome {
                record: Record { label: self.label.clone(), steps: Vec::new(), locked: Vec::new() },
                error: Some(OpError::Io(
                    PathBuf::from("copy job"),
                    Arc::new(io::Error::other("the copy worker is missing")),
                )),
                cancelled: false,
                skipped: SkippedSpecialFiles::default(),
                kept_source: false,
            });
        };
        match thread.join() {
            Ok(outcome) => outcome,
            Err(_) => Arc::new(Outcome {
                record: Record { label: self.label.clone(), steps: Vec::new(), locked: Vec::new() },
                error: Some(OpError::Io(
                    PathBuf::from("copy job"),
                    Arc::new(io::Error::other("the copy worker panicked")),
                )),
                cancelled: false,
                skipped: SkippedSpecialFiles::default(),
                kept_source: false,
            }),
        }
    }
}

struct ControlState {
    pause_requested: bool,
    paused: bool,
    cancel: bool,
    terminal: bool,
    waiting: Option<ConflictKey>,
    decisions: HashMap<ConflictKey, Resolution>,
    policy: Option<Resolution>,
}

struct JobControl {
    id: JobId,
    pause_supported: bool,
    state: Mutex<ControlState>,
    cv: Condvar,
}

impl JobControl {
    fn new(id: JobId, pause_supported: bool) -> Self {
        Self {
            id,
            pause_supported,
            state: Mutex::new(ControlState {
                pause_requested: false,
                paused: false,
                cancel: false,
                terminal: false,
                waiting: None,
                decisions: HashMap::new(),
                policy: None,
            }),
            cv: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ControlState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn request_pause(&self) -> bool {
        let mut state = self.lock();
        if state.terminal || state.cancel || state.paused || !self.pause_supported || state.waiting.is_some() {
            return false;
        }
        state.pause_requested = true;
        true
    }

    fn resume(&self) {
        let mut state = self.lock();
        state.pause_requested = false;
        state.paused = false;
        self.cv.notify_all();
    }

    fn cancel(&self) {
        let mut state = self.lock();
        state.cancel = true;
        self.cv.notify_all();
    }

    fn finish(&self) {
        let mut state = self.lock();
        state.terminal = true;
        state.waiting = None;
        self.cv.notify_all();
    }

    fn is_cancelled(&self) -> bool {
        self.lock().cancel
    }

    fn policy(&self) -> Option<Resolution> {
        self.lock().policy
    }

    fn resolve(&self, key: ConflictKey, choice: Resolution, apply_to_all: bool) -> bool {
        let mut state = self.lock();
        if state.waiting != Some(key) {
            return false;
        }
        if apply_to_all {
            state.policy = Some(choice);
        }
        state.decisions.insert(key, choice);
        self.cv.notify_all();
        true
    }

    /// A safe point: acknowledge a pending pause here, or report cancellation.
    fn checkpoint(&self, snapshot: &Progress, emit: &mut dyn FnMut(JobEvent)) -> Result<(), Stop> {
        let mut state = self.lock();
        if state.cancel {
            return Err(Stop::Cancelled);
        }
        if !state.pause_requested {
            return Ok(());
        }
        state.pause_requested = false;
        state.paused = true;
        drop(state);
        emit(JobEvent::PauseAcknowledged { job_id: self.id, progress: snapshot.clone() });
        let mut state = self.lock();
        while state.paused && !state.cancel {
            state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        if state.cancel {
            state.paused = false;
            return Err(Stop::Cancelled);
        }
        state.paused = false;
        Ok(())
    }

    fn await_conflict(
        &self,
        key: ConflictKey,
        conflict: Conflict,
        emit: &mut dyn FnMut(JobEvent),
    ) -> Result<Resolution, Stop> {
        let mut state = self.lock();
        if state.cancel {
            return Err(Stop::Cancelled);
        }
        state.waiting = Some(key);
        drop(state);
        emit(JobEvent::Conflict(conflict));
        let mut state = self.lock();
        loop {
            if state.cancel {
                state.waiting = None;
                return Err(Stop::Cancelled);
            }
            if let Some(choice) = state.decisions.remove(&key) {
                state.waiting = None;
                return Ok(choice);
            }
            state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[derive(Debug)]
enum Stop {
    Cancelled,
    Failed(OpError),
}

impl From<OpError> for Stop {
    fn from(error: OpError) -> Self {
        Self::Failed(error)
    }
}

fn op_io(path: &Path, error: io::Error) -> OpError {
    super::io_error(path, error)
}

fn failed<T>(error: OpError) -> Result<T, Stop> {
    Err(Stop::Failed(error))
}

#[derive(Clone, Debug)]
enum Decision {
    Fresh,
    KeepBoth,
    Replace(FileIdentity),
    Skip,
}

enum ItemResult {
    Done,
    Skipped,
}

enum Commit {
    Placed { target: PathBuf, step_index: usize },
    Skipped,
}

struct Runner<'a> {
    job_id: JobId,
    request: Request,
    items: &'a [PlannedItem],
    compress_staged: bool,
    options: &'a JobOptions,
    trash: &'a dyn Trash,
    control: &'a JobControl,
    external_cancel: Option<&'a AtomicBool>,
    emit: &'a mut dyn FnMut(JobEvent),
    record: Record,
    skipped: SkippedSpecialFiles,
    kept_source: bool,
    /// Items that failed in an operation that goes on past them (tagging): how
    /// many, and the first error.
    item_failures: (usize, Option<OpError>),
    progress: Progress,
    last_progress: Option<Instant>,
    item_index: usize,
    item_bytes: u64,
    before_bytes: u64,
    #[cfg(test)]
    first_bytes_fired: bool,
}

impl<'a> Runner<'a> {
    fn new(
        job_id: JobId,
        plan: &'a Plan,
        options: &'a JobOptions,
        trash: &'a dyn Trash,
        control: &'a JobControl,
        external_cancel: Option<&'a AtomicBool>,
        emit: &'a mut dyn FnMut(JobEvent),
    ) -> Self {
        Self {
            job_id,
            request: plan.request.clone(),
            items: &plan.items,
            compress_staged: plan.compress_staged,
            options,
            trash,
            control,
            external_cancel,
            emit,
            record: Record { label: plan.label.clone(), steps: Vec::new(), locked: Vec::new() },
            skipped: SkippedSpecialFiles::default(),
            kept_source: false,
            item_failures: (0, None),
            progress: Progress { total_items: plan.items.len(), total_bytes: plan.total_bytes, ..Progress::default() },
            last_progress: None,
            item_index: 0,
            item_bytes: 0,
            before_bytes: 0,
            #[cfg(test)]
            first_bytes_fired: false,
        }
    }

    fn run(&mut self) -> Result<(), Stop> {
        (self.emit)(JobEvent::Started {
            job_id: self.job_id,
            total_items: self.progress.total_items,
            total_bytes: self.progress.total_bytes,
            pause_supported: self.control.pause_supported,
        });
        let batch = match &self.request {
            Request::BatchRename { moves } => Some(moves.clone()),
            _ => None,
        };
        if let Some(moves) = batch {
            return self.run_batch(&moves);
        }
        for index in 0..self.items.len() {
            let item = self.items[index].clone();
            self.item_index = index;
            self.item_bytes = item.bytes;
            self.checkpoint()?;
            self.before_bytes = self.progress.done_bytes;
            self.progress.current = item.source.clone().unwrap_or_else(|| item.target.clone());
            self.emit_progress(true);
            match self.run_item(&item) {
                Ok(ItemResult::Done | ItemResult::Skipped) => {
                    self.progress.done_bytes =
                        self.before_bytes.saturating_add(item.bytes).min(self.progress.total_bytes);
                    self.progress.done_items = self.progress.done_items.saturating_add(1);
                    self.emit_progress(true);
                }
                Err(Stop::Failed(error)) if self.continues_past_failures() => {
                    self.item_failures.0 += 1;
                    self.item_failures.1.get_or_insert(error);
                    self.progress.done_items = self.progress.done_items.saturating_add(1);
                    self.emit_progress(true);
                }
                Err(stop) => return Err(stop),
            }
            self.checkpoint()?;
        }
        match self.item_failures.1.take() {
            Some(first) => {
                Err(Stop::Failed(OpError::SomeFailed { failed: self.item_failures.0, first: Box::new(first) }))
            }
            None => Ok(()),
        }
    }

    /// Tagging and Get Info's changes are per item, so one that can't be written
    /// (a read-only volume, no permission) doesn't stop the others.
    fn continues_past_failures(&self) -> bool {
        matches!(self.request, Request::SetTags { .. } | Request::SetMetadata { .. } | Request::SetOpenWith { .. })
    }

    fn checkpoint(&mut self) -> Result<(), Stop> {
        if let Some(external) = self.external_cancel
            && external.load(Ordering::Relaxed)
        {
            self.control.cancel();
        }
        let progress = self.progress.clone();
        self.control.checkpoint(&progress, self.emit)
    }

    fn run_batch(&mut self, moves: &[BatchRenameEntry]) -> Result<(), Stop> {
        let job_id = self.job_id;
        let hooks = self.batch_hooks();
        let emit = &mut *self.emit;
        let progress = &mut self.progress;
        let control = self.control;
        let external = self.external_cancel;
        let cancel = || control.is_cancelled() || external.is_some_and(|cancel| cancel.load(Ordering::Relaxed));
        let result = execute_batch(
            moves,
            &cancel,
            &mut |done| {
                progress.done_items = done;
                (emit)(JobEvent::Progress { job_id, progress: progress.clone() });
            },
            &hooks,
        );
        match result {
            Ok(committed) => {
                progress.done_items = committed.len();
                (emit)(JobEvent::Progress { job_id, progress: progress.clone() });
                self.record.steps.push(Step::BatchRenamed { moves: committed });
                Ok(())
            }
            Err(OpError::Cancelled) => Err(Stop::Cancelled),
            Err(error) => Err(Stop::Failed(error)),
        }
    }

    fn batch_hooks(&self) -> BatchHooks {
        #[cfg(test)]
        {
            let hooks = self.options.hooks.as_ref();
            BatchHooks {
                before_stage: hooks.and_then(|h| h.before_batch_stage.clone()),
                after_stage: None,
                before_place: hooks.and_then(|h| h.before_batch_place.clone()),
                before_restore: hooks.and_then(|h| h.before_batch_restore.clone()),
            }
        }
        #[cfg(not(test))]
        {
            BatchHooks::default()
        }
    }

    fn emit_progress(&mut self, force: bool) {
        let due = self.options.progress_interval.is_zero()
            || self.last_progress.is_none_or(|last| last.elapsed() >= self.options.progress_interval);
        if force || due {
            self.last_progress = Some(Instant::now());
            (self.emit)(JobEvent::Progress { job_id: self.job_id, progress: self.progress.clone() });
        }
    }

    fn on_bytes(&mut self, copied: u64) -> Result<(), OpError> {
        // copyfile reports some status events without the current file's bytes (for
        // example an xattr after the data). Progress only moves forward; a late
        // callback with a smaller total must not take the bar backwards.
        let done = self.before_bytes.saturating_add(copied.min(self.item_bytes)).min(self.progress.total_bytes);
        self.progress.done_bytes = self.progress.done_bytes.max(done);
        self.emit_progress(false);
        #[cfg(test)]
        if !self.first_bytes_fired && copied > 0 {
            self.first_bytes_fired = true;
            let hook = self.options.hooks.as_ref().and_then(|h| h.on_first_bytes.clone());
            if let Some(hook) = hook {
                hook();
            }
        }
        self.checkpoint().map_err(|stop| match stop {
            Stop::Cancelled => OpError::Cancelled,
            Stop::Failed(error) => error,
        })
    }

    fn run_item(&mut self, item: &PlannedItem) -> Result<ItemResult, Stop> {
        match self.request.clone() {
            Request::NewFolder { .. } => {
                self.checkpoint()?;
                match std::fs::create_dir(&item.target) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        return failed(OpError::NameTaken(item.target.clone()));
                    }
                    Err(e) => return failed(op_io(&item.target, e)),
                }
                self.record.steps.push(Step::Created(item.target.clone(), identity(&item.target).ok()));
                Ok(ItemResult::Done)
            }
            Request::NewFile { .. } => {
                self.checkpoint()?;
                match std::fs::OpenOptions::new().write(true).create_new(true).open(&item.target) {
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        return failed(OpError::NameTaken(item.target.clone()));
                    }
                    Err(e) => return failed(op_io(&item.target, e)),
                }
                self.record.steps.push(Step::Created(item.target.clone(), identity(&item.target).ok()));
                Ok(ItemResult::Done)
            }
            Request::Rename { path, .. } => {
                self.checkpoint()?;
                let result = if same_file(&path, &item.target) {
                    std::fs::rename(&path, &item.target)
                } else {
                    rename_no_clobber(&path, &item.target)
                };
                match result {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        return failed(OpError::NameTaken(item.target.clone()));
                    }
                    Err(e) => return failed(op_io(&path, e)),
                }
                let identity = identity(&item.target).ok();
                self.record.steps.push(Step::Moved { from: path, to: item.target.clone(), identity });
                Ok(ItemResult::Done)
            }
            Request::Trash { .. } | Request::TrashLocked { .. } => {
                self.checkpoint()?;
                if !exists(&item.target) {
                    return failed(OpError::NotFound(item.target.clone()));
                }
                let lift = matches!(self.request, Request::TrashLocked { .. }) && attributes::is_locked(&item.target);
                let trash_it = || self.trash.trash(&item.target).map_err(|e| op_io(&item.target, e));
                let trashed =
                    if lift { super::with_lock_lifted(&item.target, trash_it, PathBuf::clone)? } else { trash_it()? };
                let identity = identity(&trashed).ok();
                if lift {
                    self.record.locked.extend(identity.clone());
                }
                self.record.steps.push(Step::Trashed { original: item.target.clone(), trashed, identity });
                Ok(ItemResult::Done)
            }
            Request::DeletePermanently { .. } => {
                self.checkpoint()?;
                remove_tree(&item.target).map_err(|e| op_io(&item.target, e))?;
                self.record.steps.push(Step::Deleted(item.target.clone()));
                Ok(ItemResult::Done)
            }
            Request::BatchRename { .. } => unreachable!("a batch runs as one commit segment"),
            Request::Duplicate { .. } | Request::Copy { .. } | Request::Move { .. } => self.transfer(item),
            Request::Compress { paths } => self.compress(item, &paths),
            Request::MakeAlias { .. } => self.make_link(item, LinkKind::Alias),
            Request::MakeSymlink { .. } => self.make_link(item, LinkKind::Symlink),
            Request::SetTags { add, remove, .. } => self.set_tags(item, &add, &remove),
            Request::SetMetadata { change, .. } => self.set_metadata(item, change),
            Request::SetOpenWith { value, .. } => self.set_open_with(item, &value),
            Request::PutBack { recreate_folders, .. } => self.put_back(item, recreate_folders),
        }
    }

    /// Move one item out of the Trash to its planned target, recreating the
    /// folders on the way when the user agreed. Each recreated folder is a
    /// `Created` step before the item's `Restored` one, so Undo trashes the item
    /// again (through the system Trash, keeping Put Back working) and then them.
    fn put_back(&mut self, item: &PlannedItem, recreate_folders: bool) -> Result<ItemResult, Stop> {
        self.checkpoint()?;
        let Some(trashed) = item.source.clone() else { return failed(OpError::NotFound(item.target.clone())) };
        match identity(&trashed) {
            Ok(now) if item.source_identity.as_ref().is_some_and(|planned| planned.same_object(&now)) => {}
            Ok(_) => return failed(OpError::Changed(trashed)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return failed(OpError::NotFound(trashed)),
            Err(e) => return failed(op_io(&trashed, e)),
        }
        let Some(parent) = item.target.parent() else { return failed(OpError::NotFound(item.target.clone())) };
        let mut missing: Vec<&Path> = parent.ancestors().take_while(|folder| !exists(folder)).collect();
        if !missing.is_empty() && !recreate_folders {
            return failed(OpError::FolderGone(
                missing.last().map_or_else(|| parent.to_path_buf(), |p| p.to_path_buf()),
            ));
        }
        missing.reverse();
        for folder in missing {
            match std::fs::create_dir(folder) {
                Ok(()) => {
                    self.record.steps.push(Step::Created(folder.to_path_buf(), identity(folder).ok()));
                }
                // Made by someone else meanwhile: theirs, not part of this step.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return failed(op_io(folder, e)),
            }
        }
        // A locked item comes back locked.
        let lift = attributes::is_locked(&trashed);
        let restore = || {
            let target = item.target.clone();
            let Err(error) = move_item(&trashed, &target, None) else { return Ok(target) };
            let OpError::NameTaken(_) = error else { return Err(error) };
            // Taken since planning: the next free "Keep both" name.
            let name = target.file_name().map(std::ffi::OsStr::to_os_string).unwrap_or_default();
            let is_dir = item.source_identity.as_ref().is_some_and(|i| i.kind == EntryKind::Dir)
                && !crate::listing::read_package_path(&trashed);
            let target = keep_both_candidates(parent, &name, is_dir).find(|p| !exists(p)).unwrap_or(target);
            move_item(&trashed, &target, None)?;
            Ok(target)
        };
        let target = if lift { super::with_lock_lifted(&trashed, restore, PathBuf::clone)? } else { restore()? };
        let identity = identity(&target).ok();
        if lift {
            self.record.locked.extend(identity.clone());
        }
        self.record.steps.push(Step::Restored { original: target, trashed, identity });
        Ok(ItemResult::Done)
    }

    /// The item's tags with `add` and `remove` applied; nothing is written (and no
    /// step recorded) when that changes nothing.
    fn set_tags(&mut self, item: &PlannedItem, add: &[Tag], remove: &[String]) -> Result<ItemResult, Stop> {
        self.checkpoint()?;
        let path = &item.target;
        if !exists(path) {
            return failed(OpError::NotFound(path.clone()));
        }
        let before = crate::tags::read(path).map_err(|e| op_io(path, e))?;
        let after = crate::tags::apply(&before, add, remove);
        if after == before {
            return Ok(ItemResult::Skipped);
        }
        crate::tags::write(path, &after).map_err(|e| Stop::Failed(super::tag_error(path, e)))?;
        let identity = identity(path).ok();
        self.record.steps.push(Step::Tagged { path: path.clone(), before, after, identity });
        Ok(ItemResult::Done)
    }

    /// One Get Info change to the item; nothing is written (and no step recorded)
    /// when it already is that way.
    fn set_open_with(&mut self, item: &PlannedItem, value: &[u8]) -> Result<ItemResult, Stop> {
        self.checkpoint()?;
        let path = &item.target;
        let before = attributes::read_open_with(path).map_err(|e| op_io(path, e))?;
        if before.as_deref() != Some(value) {
            attributes::write_open_with(path, Some(value)).map_err(|e| Stop::Failed(super::metadata_error(path, e)))?;
            let identity = identity(path).ok();
            let after = Some(value.to_vec());
            self.record.steps.push(Step::OpenWithChanged { path: path.clone(), before, after, identity });
        }
        Ok(ItemResult::Done)
    }

    fn set_metadata(&mut self, item: &PlannedItem, change: Change) -> Result<ItemResult, Stop> {
        self.checkpoint()?;
        let path = &item.target;
        let now = attributes::attributes(path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => Stop::Failed(OpError::NotFound(path.clone())),
            _ => Stop::Failed(op_io(path, e)),
        })?;
        let value = match change {
            Change::Mode { who, access } => Value::Mode(attributes::with_access(now.mode, who, access, now.folder)),
            Change::Locked(locked) => Value::Locked(locked),
            Change::HideExtension(hidden) => Value::HiddenExtension(hidden),
            Change::Enclosed => {
                if !now.folder {
                    return failed(OpError::NotAFolder(path.clone()));
                }
                self.apply_enclosed(path, now.mode)?;
                return Ok(ItemResult::Done);
            }
        };
        self.write_attribute(path, value)?;
        Ok(ItemResult::Done)
    }

    fn write_attribute(&mut self, path: &Path, after: Value) -> Result<(), Stop> {
        let before = attributes::read(path, after).map_err(|e| op_io(path, e))?;
        if before != after {
            attributes::write(path, after).map_err(|e| Stop::Failed(super::metadata_error(path, e)))?;
            let identity = identity(path).ok();
            self.record.steps.push(Step::MetadataChanged { path: path.to_path_buf(), before, after, identity });
        }
        Ok(())
    }

    /// Give everything inside `folder` the permissions of `mode`. An item that
    /// can't be changed is counted and the walk goes on; links are left alone and
    /// another volume mounted inside is not entered.
    fn apply_enclosed(&mut self, folder: &Path, mode: u32) -> Result<(), Stop> {
        use std::os::unix::fs::MetadataExt;
        let meta = folder.symlink_metadata().map_err(|e| op_io(folder, e))?;
        if crate::cloud::dataless_metadata(&meta) {
            // Listing a placeholder folder would download it.
            return failed(OpError::InCloudOnly(folder.to_path_buf()));
        }
        let entries = std::fs::read_dir(folder).map_err(|e| op_io(folder, e))?;
        let mut children: Vec<PathBuf> = Vec::new();
        for entry in entries {
            children.push(entry.map_err(|e| op_io(folder, e))?.path());
        }
        children.sort();
        for child in children {
            self.checkpoint()?;
            self.progress.current = child.clone();
            self.emit_progress(false);
            let result = self.apply_to_child(&child, mode, meta.dev());
            if let Err(Stop::Failed(error)) = result {
                self.item_failures.0 += 1;
                self.item_failures.1.get_or_insert(error);
            } else {
                result?;
            }
        }
        Ok(())
    }

    /// One item inside an "Apply to Enclosed Items" walk. A folder whose new mode
    /// lets the owner read and search it changes before its contents, one that
    /// loses that changes after them, so both the walk and its Undo can get in.
    fn apply_to_child(&mut self, path: &Path, mode: u32, device: u64) -> Result<(), Stop> {
        use std::os::unix::fs::MetadataExt;
        let meta = path.symlink_metadata().map_err(|e| op_io(path, e))?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        let folder = meta.is_dir();
        let after = Value::Mode(attributes::enclosed_mode(mode, meta.mode() & 0o7777, folder));
        if !folder || meta.dev() != device {
            return self.write_attribute(path, after);
        }
        if mode & 0o500 == 0o500 {
            self.write_attribute(path, after)?;
            self.apply_enclosed(path, mode)
        } else {
            self.apply_enclosed(path, mode)?;
            self.write_attribute(path, after)
        }
    }

    /// An alias or symbolic link to the item's source at the planned name, or the next
    /// free one ("a alias 2") if that was taken since planning. Never replaces anything:
    /// a symlink is created exclusively, an alias is written in a private staging folder
    /// and renamed into place without clobbering.
    fn make_link(&mut self, item: &PlannedItem, kind: LinkKind) -> Result<ItemResult, Stop> {
        let source = item.source.as_ref().ok_or_else(|| Stop::Failed(OpError::NotFound(item.target.clone())))?;
        self.checkpoint()?;
        if !exists(source) {
            return failed(OpError::NotFound(source.clone()));
        }
        let parent = item.target.parent().ok_or_else(|| Stop::Failed(OpError::NotFound(item.target.clone())))?;
        let name = file_name_os(source)?;
        let candidates = std::iter::once(item.target.clone())
            .chain(link::link_candidates(parent, name, kind).filter(|c| *c != item.target))
            .filter(|candidate| !exists(candidate));
        // The alias is written once, in a staging folder removed when this returns.
        let (symlink_target, staged_alias) = match kind {
            LinkKind::Symlink => (Some(link::symlink_target(source).map_err(|e| op_io(source, e))?), None),
            LinkKind::Alias => {
                let stage =
                    Stage::create(&item.target, self.job_id, self.item_index).map_err(|e| op_io(&item.target, e))?;
                let written = stage.container.join("alias");
                self.options.alias_writer.write_alias(source, &written).map_err(|e| op_io(source, e))?;
                (None, Some((stage, written)))
            }
        };
        for candidate in candidates.take(MAX_COLLISION_RETRIES) {
            let result = match (&symlink_target, &staged_alias) {
                (Some(target), _) => std::os::unix::fs::symlink(target, &candidate),
                (None, Some((_, written))) => rename_no_clobber(written, &candidate),
                (None, None) => unreachable!("one of the two is set above"),
            };
            match result {
                Ok(()) => {
                    self.placed(&candidate, None);
                    return Ok(ItemResult::Done);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return failed(op_io(&candidate, e)),
            }
        }
        failed(OpError::NameTaken(item.target.clone()))
    }

    /// Archive the items into a temporary zip inside a private staging folder beside
    /// the target, then rename it to a free name. A cancel or failure leaves nothing:
    /// the staging folder (and any partial zip in it) is Crow's own and is removed.
    fn compress(&mut self, item: &PlannedItem, paths: &[PathBuf]) -> Result<ItemResult, Stop> {
        let stop = |error: OpError| match error {
            OpError::Cancelled => Stop::Cancelled,
            error => Stop::Failed(error),
        };
        self.checkpoint()?;
        let stage = Stage::create(&item.target, self.job_id, self.item_index).map_err(|e| op_io(&item.target, e))?;
        let archive = stage.container.join("archive.zip");
        let (source, keep_parent) = if self.compress_staged {
            // The items side by side in one folder, archived without that folder: they
            // land at the archive's top level, as in Finder's "Archive.zip".
            let items = stage.container.join("items");
            std::fs::create_dir(&items).map_err(|e| op_io(&items, e))?;
            for path in paths {
                self.checkpoint()?;
                let name = file_name_os(path)?;
                let is_dir = path.symlink_metadata().is_ok_and(|meta| meta.is_dir()) && !read_package_path(path);
                // Two selected items with one name (from search results) both go in.
                let dest = std::iter::once(items.join(name))
                    .chain(keep_both_candidates(&items, name, is_dir))
                    .find(|candidate| !exists(candidate))
                    .expect("an unbounded sequence has a free name");
                let skipped = copy_tree(path, &dest, self.use_clone(), &mut |_| self.on_bytes(0)).map_err(stop)?;
                self.skipped.add(skipped);
            }
            (items, false)
        } else {
            let path = paths.first().ok_or_else(|| Stop::Failed(OpError::NotFound(item.target.clone())))?;
            let is_dir = path.symlink_metadata().map_err(|e| op_io(path, e))?.is_dir();
            (path.clone(), is_dir)
        };
        let archiver = self.options.archiver.clone();
        archiver.archive(&source, keep_parent, &archive, &mut |bytes| self.on_bytes(bytes)).map_err(stop)?;
        self.on_bytes(item.bytes).map_err(stop)?;
        self.checkpoint()?;
        let parent = item.target.parent().ok_or_else(|| Stop::Failed(OpError::NotFound(item.target.clone())))?;
        let name = file_name_os(&item.target)?;
        let free = std::iter::once(item.target.clone())
            .chain(keep_both_candidates(parent, name, false))
            .filter(|candidate| !exists(candidate));
        for candidate in free.take(MAX_COLLISION_RETRIES) {
            match rename_no_clobber(&archive, &candidate) {
                Ok(()) => {
                    self.placed(&candidate, None);
                    return Ok(ItemResult::Done);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return failed(op_io(&candidate, e)),
            }
        }
        failed(OpError::NameTaken(item.target.clone()))
    }

    fn transfer(&mut self, item: &PlannedItem) -> Result<ItemResult, Stop> {
        let source = item.source.as_ref().ok_or_else(|| Stop::Failed(OpError::NotFound(item.target.clone())))?;
        self.recheck_source(source, item)?;

        let moving = matches!(self.request, Request::Move { .. });
        let cross_volume_move = moving && (self.force_cross_device() || !same_volume(source, &item.target));
        let stage_first = !moving || cross_volume_move;
        if stage_first && item.source_identity.as_ref().is_some_and(|id| id.kind == EntryKind::Other) {
            let meta = source.symlink_metadata().map_err(io_err(source))?;
            let skipped = SkippedSpecialFiles::of(meta.file_type());
            if !skipped.is_empty() {
                self.skipped.add(skipped);
                self.kept_source |= moving;
                return Ok(ItemResult::Skipped);
            }
            return failed(OpError::Unsupported(source.clone(), "copying this file type"));
        }
        let mut attempt = 0u32;
        let decision = self.initial_decision(item, source, &item.target, &mut attempt)?;
        if matches!(decision, Decision::Skip) {
            return Ok(ItemResult::Skipped);
        }

        if stage_first {
            let stage =
                Stage::create(&item.target, self.job_id, self.item_index).map_err(|e| op_io(&item.target, e))?;
            self.checkpoint()?;
            let skipped = match copy_tree(source, &stage.item, self.use_clone(), &mut |copied| self.on_bytes(copied)) {
                Ok(skipped) => skipped,
                Err(OpError::Cancelled) => return Err(Stop::Cancelled),
                Err(error) => return Err(Stop::Failed(error)),
            };
            self.on_bytes(item.bytes).map_err(|error| match error {
                OpError::Cancelled => Stop::Cancelled,
                error => Stop::Failed(error),
            })?;
            self.recheck_source(source, item)?;
            #[cfg(test)]
            self.fire_hook(|h| h.after_stage.clone());
            self.checkpoint()?;
            // copyfile carries the lock, and a locked item can't be renamed into
            // place: lift it for the rename.
            let locked = attributes::is_locked(&stage.item);
            if locked {
                let unlocked = attributes::write(&stage.item, Value::Locked(false));
                unlocked.map_err(|e| Stop::Failed(super::metadata_error(&stage.item, e)))?;
            }
            let commit = self.commit_place(item, &stage.item, None, item.target.clone(), decision, &mut attempt)?;
            if locked && let Commit::Placed { target, .. } = &commit {
                super::relock(target);
                self.record.locked.extend(identity(target).ok());
            }
            return match commit {
                Commit::Skipped => Ok(ItemResult::Skipped),
                Commit::Placed { target, step_index } if moving && skipped.is_empty() => {
                    self.retire_move_source(item, source, &target, step_index)?;
                    Ok(ItemResult::Done)
                }
                Commit::Placed { .. } => {
                    // A partial copy cannot replace the original. Its Created step
                    // already gives Undo the right behavior: trash just the copy.
                    self.skipped.add(skipped);
                    self.kept_source |= moving;
                    Ok(ItemResult::Done)
                }
            };
        }

        match self.commit_place(item, source, Some(source), item.target.clone(), decision, &mut attempt)? {
            Commit::Skipped => Ok(ItemResult::Skipped),
            Commit::Placed { .. } => Ok(ItemResult::Done),
        }
    }

    fn initial_decision(
        &mut self,
        item: &PlannedItem,
        source: &Path,
        target: &Path,
        attempt: &mut u32,
    ) -> Result<Decision, Stop> {
        let observed = match target_identity(target) {
            Ok(Some(identity)) => identity,
            Ok(None) => return Ok(Decision::Fresh),
            Err(error) => return Err(Stop::Failed(error)),
        };
        let reason = if item.target_identity.is_some() {
            if item.target_identity.as_ref() == Some(&observed) {
                ConflictReason::Exists
            } else {
                ConflictReason::Changed
            }
        } else {
            ConflictReason::Appeared
        };
        let chosen = if item.conflict && reason != ConflictReason::Changed {
            self.options.resolutions.get(target).copied().or(self.options.initial_default)
        } else {
            self.options.late_default
        };
        if let Some(choice) = chosen {
            return Ok(decision_from(choice, Some(observed)));
        }
        let (choice, approved) =
            self.wait_conflict(source, target.to_path_buf(), observed, reason, item.target_identity.clone(), attempt)?;
        Ok(decision_from(choice, approved))
    }

    #[allow(clippy::too_many_arguments)]
    fn wait_conflict(
        &mut self,
        source: &Path,
        target: PathBuf,
        observed: FileIdentity,
        reason: ConflictReason,
        previous: Option<FileIdentity>,
        attempt: &mut u32,
    ) -> Result<(Resolution, Option<FileIdentity>), Stop> {
        let mut observed = observed;
        let mut reason = reason;
        let mut previous = previous;
        loop {
            *attempt = attempt.saturating_add(1);
            let key = ConflictKey { job_id: self.job_id, item_index: self.item_index, attempt: *attempt };
            let policy = self.control.policy();
            let conflict = Conflict {
                key,
                source: source.to_path_buf(),
                target: target.clone(),
                observed: observed.clone(),
                previous: previous.clone(),
                reason,
                choices: [Resolution::KeepBoth, Resolution::Replace, Resolution::Skip],
                policy,
                auto: None,
            };
            let choice = if reason != ConflictReason::Changed
                && let Some(auto) = policy
            {
                (self.emit)(JobEvent::Conflict(Conflict { auto: Some(auto), ..conflict }));
                auto
            } else {
                self.control.await_conflict(key, conflict, self.emit).map_err(|stop| match stop {
                    Stop::Cancelled => Stop::Cancelled,
                    Stop::Failed(error) => Stop::Failed(error),
                })?
            };
            match choice {
                Resolution::Skip | Resolution::KeepBoth => return Ok((choice, Some(observed))),
                Resolution::Replace => {}
            }
            // A replacement must cover the identity at the moment it is approved.
            let now = match target_identity(&target) {
                Ok(Some(identity)) => identity,
                Ok(None) => return Ok((Resolution::Replace, None)),
                Err(error) => return Err(Stop::Failed(error)),
            };
            if now == observed {
                return Ok((Resolution::Replace, Some(now)));
            }
            previous = Some(observed);
            observed = now;
            reason = ConflictReason::Changed;
        }
    }

    fn commit_place(
        &mut self,
        item: &PlannedItem,
        place_from: &Path,
        move_source: Option<&Path>,
        target: PathBuf,
        mut decision: Decision,
        attempt: &mut u32,
    ) -> Result<Commit, Stop> {
        let source = item.source.as_deref().unwrap_or(place_from);
        loop {
            self.checkpoint()?;
            self.recheck_source(source, item)?;
            #[cfg(test)]
            self.fire_hook(|h| h.before_commit.clone());
            match decision.clone() {
                Decision::Skip => return Ok(Commit::Skipped),
                Decision::Fresh => match target_identity(&target) {
                    Ok(None) => match rename_no_clobber(place_from, &target) {
                        Ok(()) => return Ok(self.placed(&target, move_source)),
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                            let observed = match target_identity(&target) {
                                Ok(Some(identity)) => identity,
                                Ok(None) => continue,
                                Err(error) => return Err(Stop::Failed(error)),
                            };
                            decision =
                                self.conflict_for(source, &target, observed, ConflictReason::Appeared, None, attempt)?;
                        }
                        Err(e) => return failed(op_io(&target, e)),
                    },
                    Ok(Some(observed)) => {
                        decision =
                            self.conflict_for(source, &target, observed, ConflictReason::Appeared, None, attempt)?;
                    }
                    Err(error) => return Err(Stop::Failed(error)),
                },
                Decision::KeepBoth => {
                    let parent = target.parent().ok_or_else(|| Stop::Failed(OpError::NotFound(target.clone())))?;
                    let name = file_name_os(&item.target)?;
                    let is_dir = item.source_identity.as_ref().is_some_and(|source| source.kind == EntryKind::Dir)
                        && !read_package_path(source);
                    // Names already taken do not use up the retry budget; it is for
                    // names that appear while the copy is being placed.
                    let free = keep_both_candidates(parent, name, is_dir).filter(|candidate| !exists(candidate));
                    for candidate in free.take(MAX_COLLISION_RETRIES) {
                        match rename_no_clobber(place_from, &candidate) {
                            Ok(()) => return Ok(self.placed(&candidate, move_source)),
                            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                            Err(e) => return failed(op_io(&candidate, e)),
                        }
                    }
                    return failed(OpError::NameTaken(item.target.clone()));
                }
                Decision::Replace(approved) => {
                    let current = match target_identity(&target) {
                        Ok(Some(identity)) => Some(identity),
                        Ok(None) => None,
                        Err(error) => return Err(Stop::Failed(error)),
                    };
                    match current {
                        Some(current) if current != approved => {
                            decision = self.conflict_for(
                                source,
                                &target,
                                current,
                                ConflictReason::Changed,
                                Some(approved),
                                attempt,
                            )?;
                        }
                        Some(_) => {
                            // NSFileManager's Trash has no expected-identity argument.
                            // Verify immediately before and after; a swap in this
                            // window is detected below and restored no-clobber.
                            #[cfg(test)]
                            self.fire_hook(|h| h.before_replace_trash.clone());
                            let trashed = match self.trash.trash(&target) {
                                Ok(trashed) => Some(trashed),
                                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                                Err(e) => return failed(op_io(&target, e)),
                            };
                            let Some(trashed) = trashed else {
                                match rename_no_clobber(place_from, &target) {
                                    Ok(()) => return Ok(self.placed(&target, move_source)),
                                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                                        let observed = match target_identity(&target) {
                                            Ok(Some(identity)) => identity,
                                            Ok(None) => continue,
                                            Err(error) => return Err(Stop::Failed(error)),
                                        };
                                        decision = self.conflict_for(
                                            source,
                                            &target,
                                            observed,
                                            ConflictReason::Appeared,
                                            None,
                                            attempt,
                                        )?;
                                        continue;
                                    }
                                    Err(e) => return failed(op_io(&target, e)),
                                }
                            };
                            let trashed_identity = identity(&trashed).ok();
                            let verified = trashed_identity.as_ref().is_some_and(|id| id.same_after_rename(&approved));
                            if !verified {
                                match rename_no_clobber(&trashed, &target) {
                                    Ok(()) => {
                                        let observed = match target_identity(&target) {
                                            Ok(Some(identity)) => identity,
                                            Ok(None) => continue,
                                            Err(error) => return Err(Stop::Failed(error)),
                                        };
                                        decision = self.conflict_for(
                                            source,
                                            &target,
                                            observed,
                                            ConflictReason::Changed,
                                            Some(approved),
                                            attempt,
                                        )?;
                                        continue;
                                    }
                                    Err(restore_error) => {
                                        self.record.steps.push(Step::Trashed {
                                            original: target.clone(),
                                            trashed: trashed.clone(),
                                            identity: trashed_identity.clone(),
                                        });
                                        return failed(OpError::RestoreBlocked {
                                            target,
                                            trashed,
                                            error: Arc::new(restore_error),
                                        });
                                    }
                                }
                            }
                            self.record.steps.push(Step::Trashed {
                                original: target.clone(),
                                trashed: trashed.clone(),
                                identity: trashed_identity,
                            });
                            let trash_index = self.record.steps.len() - 1;
                            #[cfg(test)]
                            self.fire_hook(|h| h.after_replace_trash.clone());
                            match rename_no_clobber(place_from, &target) {
                                Ok(()) => return Ok(self.placed(&target, move_source)),
                                Err(place_error) => match rename_no_clobber(&trashed, &target) {
                                    Ok(()) => {
                                        self.record.steps.remove(trash_index);
                                        return failed(op_io(&target, place_error));
                                    }
                                    Err(restore_error) => {
                                        return failed(OpError::RestoreBlocked {
                                            target,
                                            trashed,
                                            error: Arc::new(restore_error),
                                        });
                                    }
                                },
                            }
                        }
                        None => match rename_no_clobber(place_from, &target) {
                            Ok(()) => return Ok(self.placed(&target, move_source)),
                            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                                let observed = match target_identity(&target) {
                                    Ok(Some(identity)) => identity,
                                    Ok(None) => continue,
                                    Err(error) => return Err(Stop::Failed(error)),
                                };
                                decision = self.conflict_for(
                                    source,
                                    &target,
                                    observed,
                                    ConflictReason::Appeared,
                                    None,
                                    attempt,
                                )?;
                            }
                            Err(e) => return failed(op_io(&target, e)),
                        },
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn conflict_for(
        &mut self,
        source: &Path,
        target: &Path,
        observed: FileIdentity,
        reason: ConflictReason,
        previous: Option<FileIdentity>,
        attempt: &mut u32,
    ) -> Result<Decision, Stop> {
        let (choice, approved) =
            self.wait_conflict(source, target.to_path_buf(), observed, reason, previous, attempt)?;
        Ok(decision_from(choice, approved))
    }

    fn placed(&mut self, target: &Path, move_source: Option<&Path>) -> Commit {
        let identity = identity(target).ok();
        let step = match move_source {
            Some(source) => Step::Moved { from: source.to_path_buf(), to: target.to_path_buf(), identity },
            None => Step::Created(target.to_path_buf(), identity),
        };
        self.record.steps.push(step);
        #[cfg(test)]
        self.fire_hook(|h| h.after_commit.clone());
        Commit::Placed { target: target.to_path_buf(), step_index: self.record.steps.len() - 1 }
    }

    fn force_cross_device(&self) -> bool {
        #[cfg(test)]
        if let Some(hooks) = &self.options.hooks
            && hooks.force_cross_device
        {
            return true;
        }
        force_cross_device()
    }

    fn use_clone(&self) -> bool {
        #[cfg(test)]
        if let Some(hooks) = &self.options.hooks
            && hooks.no_clone
        {
            return false;
        }
        true
    }

    fn retire_move_source(
        &mut self,
        item: &PlannedItem,
        source: &Path,
        target: &Path,
        step_index: usize,
    ) -> Result<(), Stop> {
        #[cfg(test)]
        self.fire_hook(|h| h.before_source_retire.clone());
        let expected = identity(source).map_err(io_err(source))?;
        if item.source_identity.as_ref().is_some_and(|planned| *planned != expected) {
            return failed(OpError::SourceChanged(source.to_path_buf()));
        }
        match trash_move_source(source, &expected, self.trash) {
            Ok(_) => {
                if let Some(step) = self.record.steps.get_mut(step_index)
                    && let Step::Created(to, identity) = step
                {
                    let (to, identity) = (to.clone(), identity.clone());
                    *step = Step::Moved { from: source.to_path_buf(), to, identity };
                }
                Ok(())
            }
            Err(OpError::Io(_, error)) => {
                failed(OpError::SourceKept { source: source.to_path_buf(), target: target.to_path_buf(), error })
            }
            Err(error) => failed(error),
        }
    }

    fn recheck_source(&self, source: &Path, item: &PlannedItem) -> Result<(), Stop> {
        let Some(planned) = &item.source_identity else { return Ok(()) };
        match identity(source) {
            Ok(now) if now == *planned => Ok(()),
            Ok(_) => failed(OpError::SourceChanged(source.to_path_buf())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => failed(OpError::NotFound(source.to_path_buf())),
            Err(error) => failed(op_io(source, error)),
        }
    }

    #[cfg(test)]
    fn fire_hook(&self, pick: impl FnOnce(&TestHooks) -> Option<Arc<dyn Fn() + Send + Sync>>) {
        let hook = self.options.hooks.as_ref().and_then(pick);
        if let Some(hook) = hook {
            hook();
        }
    }
}

fn decision_from(choice: Resolution, approved: Option<FileIdentity>) -> Decision {
    match choice {
        Resolution::KeepBoth => Decision::KeepBoth,
        Resolution::Skip => Decision::Skip,
        Resolution::Replace => match approved {
            Some(identity) => Decision::Replace(identity),
            None => Decision::Fresh,
        },
    }
}

const MAX_COLLISION_RETRIES: usize = 64;

fn same_volume(source: &Path, target: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let source_dev = source.symlink_metadata().map(|m| m.dev());
    let target_dev = target.parent().and_then(|parent| parent.metadata().ok()).map(|m| m.dev());
    matches!((source_dev, target_dev), (Ok(a), Some(b)) if a == b)
}

#[cfg(test)]
fn force_cross_device() -> bool {
    FORCE_CROSS_DEVICE.get()
}

#[cfg(not(test))]
fn force_cross_device() -> bool {
    false
}

#[cfg(test)]
std::thread_local! {
    /// Force the cross-volume branch for a synchronous test without changing
    /// the semantics of another test running on a different thread.
    pub(crate) static FORCE_CROSS_DEVICE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct Stage {
    container: PathBuf,
    item: PathBuf,
}

impl Stage {
    fn create(target: &Path, job_id: JobId, item_index: usize) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let parent = target.parent().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        for n in 0..MAX_COLLISION_RETRIES {
            let container = parent.join(format!(".crow-partial-{}-{}-{item_index}-{n}", std::process::id(), job_id.0));
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&container) {
                Ok(()) => {
                    register_staging(container.clone());
                    return Ok(Self { item: container.join("item"), container });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "no private staging name was free"))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        // Only the container this job created, and only when it is ours: create_dir
        // was exclusive, so a pre-existing path never reaches this.
        unregister_staging(&self.container);
        if let Err(e) = remove_tree(&self.container).or_else(|_| remove_unprotected(&self.container)) {
            warn(&format!("could not remove staging folder {}: {e}", self.container.display()));
        }
    }
}

/// Remove a tree that holds read-only folders (a copied `0555` directory): give the
/// owner back write access on every real folder first, never following a symlink.
fn remove_unprotected(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fn open_up(path: &Path) {
        if attributes::is_locked(path)
            && let Err(e) = attributes::write(path, Value::Locked(false))
        {
            warn(&format!("could not unlock staged {}: {e}", path.display()));
        }
        let Ok(meta) = path.symlink_metadata() else { return };
        if !meta.is_dir() {
            return;
        }
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.filter_map(Result::ok) {
                open_up(&entry.path());
            }
        }
    }
    open_up(path);
    remove_tree(path)
}

fn run_job(
    job_id: JobId,
    plan: &Plan,
    options: &JobOptions,
    trash: &dyn Trash,
    control: &JobControl,
    external_cancel: Option<&AtomicBool>,
    emit: &mut dyn FnMut(JobEvent),
) -> Arc<Outcome> {
    let (result, mut record, skipped, kept_source) = {
        let mut runner = Runner::new(job_id, plan, options, trash, control, external_cancel, emit);
        let result = runner.run();
        (result, runner.record, runner.skipped, runner.kept_source)
    };
    let (error, cancelled) = match result {
        Ok(()) => (None, false),
        Err(Stop::Cancelled) => (None, true),
        Err(Stop::Failed(error)) => (Some(error), control.is_cancelled()),
    };
    record.name_creation(&plan.request);
    if let Request::SetTags { add, remove, .. } = &plan.request {
        // Name only the items whose tags changed: the ones Undo puts back.
        let changed: Vec<PathBuf> = record
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::Tagged { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        if !changed.is_empty() {
            record.label = super::tags_label(&changed, add, remove);
        }
    }
    if let Request::SetOpenWith { .. } = &plan.request {
        let changed: Vec<PathBuf> = record
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::OpenWithChanged { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        if !changed.is_empty() {
            record.label = super::open_with_label(&changed);
        }
    }
    if let Request::SetMetadata { change, .. } = &plan.request
        && *change != Change::Enclosed
    {
        let changed: Vec<PathBuf> = record
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::MetadataChanged { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        if !changed.is_empty() {
            record.label = super::metadata_label(&changed, *change);
        }
    }
    if kept_source
        && record.steps.iter().any(|step| matches!(step, Step::Created(..)))
        && !record.steps.iter().any(|step| matches!(step, Step::Moved { .. }))
    {
        record.label = part_label("Copy", &record.steps, false);
    }
    let outcome = Arc::new(Outcome { record, error, cancelled, skipped, kept_source });
    control.finish();
    emit(JobEvent::Terminal { job_id, outcome: outcome.clone() });
    outcome
}

/// A synchronous run for the engine's tests: no pause, plan-time choices by
/// path and Keep Both for anything that appears later.
#[cfg(test)]
pub fn execute(
    plan: &Plan,
    resolutions: &HashMap<PathBuf, Resolution>,
    trash: &dyn Trash,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&Progress),
) -> Outcome {
    let options = JobOptions {
        resolutions: resolutions.clone(),
        initial_default: Some(Resolution::KeepBoth),
        late_default: Some(Resolution::KeepBoth),
        progress_interval: Duration::ZERO,
        archiver: Arc::new(Ditto),
        alias_writer: Arc::new(NoAliasWriter),
        #[cfg(test)]
        hooks: None,
    };
    let id = next_job_id();
    let control = JobControl::new(id, false);
    let mut emit = |event: JobEvent| {
        if let JobEvent::Progress { progress: p, .. } = event {
            progress(&p);
        }
    };
    let outcome = run_job(id, plan, &options, trash, &control, Some(cancel), &mut emit);
    match Arc::try_unwrap(outcome) {
        Ok(outcome) => outcome,
        Err(outcome) => (*outcome).clone(),
    }
}

/// Move without replacing anything. For Undo/Redo across volumes, stage first
/// and then send the source to the Trash before publishing. A restore from the
/// Trash already has its original there and leaves it recoverable there.
pub(super) fn move_item(from: &Path, to: &Path, trash: Option<&dyn Trash>) -> Result<(), OpError> {
    let renamed = if force_cross_device() {
        Err(io::Error::from(io::ErrorKind::CrossesDevices))
    } else {
        rename_no_clobber(from, to)
    };
    match renamed {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            let meta = from.symlink_metadata().map_err(io_err(from))?;
            let skipped = SkippedSpecialFiles::of(meta.file_type());
            if !skipped.is_empty() {
                return Err(OpError::WouldSkipSpecialFiles(from.to_path_buf(), skipped));
            }
            let expected = identity(from).map_err(io_err(from))?;
            let stage = Stage::create(to, JobId(0), 0).map_err(|e| op_io(to, e))?;
            let skipped = copy_tree(from, &stage.item, true, &mut |_| Ok(()))?;
            if !skipped.is_empty() {
                return Err(OpError::WouldSkipSpecialFiles(from.to_path_buf(), skipped));
            }
            if identity(from).map_err(io_err(from))? != expected {
                return Err(OpError::SourceChanged(from.to_path_buf()));
            }
            let trashed = trash.map(|trash| trash_move_source(from, &expected, trash)).transpose().map_err(
                |error| match error {
                    OpError::Io(_, cause) => OpError::CannotTrashSource(from.to_path_buf(), cause),
                    error => error,
                },
            )?;
            if let Err(error) = rename_no_clobber(&stage.item, to) {
                if let Some(trashed) = trashed {
                    restore_move_source(from, trashed)?;
                }
                return Err(op_io(to, error));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(OpError::NameTaken(to.to_path_buf())),
        Err(e) => Err(op_io(from, e)),
    }
}

/// Any descendants that changed while the tree was being copied remain in the
/// Trash. If the root itself was swapped while trashing, put it back unmodified.
fn trash_move_source(source: &Path, expected: &FileIdentity, trash: &dyn Trash) -> Result<PathBuf, OpError> {
    let trashed = trash.trash(source).map_err(io_err(source))?;
    if identity(&trashed).is_ok_and(|now| now.same_object(expected)) {
        return Ok(trashed);
    }
    restore_move_source(source, trashed)?;
    Err(OpError::SourceChanged(source.to_path_buf()))
}

fn restore_move_source(source: &Path, trashed: PathBuf) -> Result<(), OpError> {
    rename_no_clobber(&trashed, source).map_err(|error| OpError::RestoreBlocked {
        target: source.to_path_buf(),
        trashed,
        error: Arc::new(error),
    })
}

#[cfg(target_os = "macos")]
fn copy_tree(
    source: &Path,
    dest: &Path,
    clone: bool,
    checkpoint: &mut dyn FnMut(u64) -> Result<(), OpError>,
) -> Result<SkippedSpecialFiles, OpError> {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;

    struct Context<'a> {
        checkpoint: &'a mut dyn FnMut(u64) -> Result<(), OpError>,
        source: PathBuf,
        skipped: SkippedSpecialFiles,
        finished_files: u64,
        stopped: Option<OpError>,
    }

    fn callback_path(path: *const c_char) -> Option<PathBuf> {
        if path.is_null() {
            return None;
        }
        // SAFETY: copyfile passes a valid NUL-terminated path for the callback.
        let path = unsafe { CStr::from_ptr(path) };
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes())))
    }

    fn source_size(path: *const c_char) -> u64 {
        callback_path(path).and_then(|path| std::fs::symlink_metadata(path).ok()).map_or(0, |m| m.len())
    }

    extern "C" fn callback(
        what: c_int,
        stage: c_int,
        state: libc::copyfile_state_t,
        src: *const c_char,
        dst: *const c_char,
        ctx: *mut c_void,
    ) -> c_int {
        // SAFETY: ctx is the Boxed Context passed below, alive for the whole copyfile call.
        let ctx = unsafe { &mut *ctx.cast::<Context>() };
        let mut copied: libc::off_t = 0;
        // SAFETY: state is valid during the callback; COPIED writes one off_t.
        unsafe { libc::copyfile_state_get(state, libc::COPYFILE_STATE_COPIED as u32, (&raw mut copied).cast()) };
        let copied = copied.max(0) as u64;
        if ctx.stopped.is_some() {
            // Already stopping (a cancel or an earlier failure): copyfile reports the
            // stop itself back as an error, which must not replace the reason.
            return libc::COPYFILE_QUIT;
        }
        if stage == libc::COPYFILE_ERR || what == libc::COPYFILE_RECURSE_ERROR {
            // An item copyfile could not copy stops the whole copy: continuing would
            // report success for a tree with holes, and a move would then remove the
            // source, losing the item. errno says why when the callback runs.
            let error = io::Error::last_os_error();
            let path = callback_path(src).unwrap_or_else(|| ctx.source.clone());
            let error = if error.raw_os_error().is_some_and(|code| code != 0) {
                error
            } else {
                io::Error::other("the item could not be copied")
            };
            ctx.stopped = Some(OpError::Io(path, Arc::new(error)));
            return libc::COPYFILE_QUIT;
        }
        // A clone gives a folder its lock before its contents are in, which then
        // cannot be written. Lift it here; copyfile sets it again on the way out.
        if what == libc::COPYFILE_RECURSE_DIR
            && stage == libc::COPYFILE_FINISH
            && let Some(path) = callback_path(dst)
            && attributes::is_locked(&path)
            && let Err(error) = attributes::write(&path, Value::Locked(false))
        {
            ctx.stopped = Some(super::metadata_error(&path, error));
            return libc::COPYFILE_QUIT;
        }
        if what == libc::COPYFILE_RECURSE_FILE && stage == libc::COPYFILE_FINISH {
            ctx.finished_files = ctx.finished_files.saturating_add(source_size(src));
        }
        let total = if what == libc::COPYFILE_COPY_DATA && stage == libc::COPYFILE_PROGRESS {
            ctx.finished_files.saturating_add(copied)
        } else {
            ctx.finished_files
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (ctx.checkpoint)(total)));
        let error = match result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some(OpError::Io(ctx.source.clone(), Arc::new(io::Error::other("copy callback panicked")))),
        };
        if let Some(error) = error {
            ctx.stopped = Some(error);
            return libc::COPYFILE_QUIT;
        }
        if what == libc::COPYFILE_RECURSE_FILE
            && stage == libc::COPYFILE_START
            && let Some(path) = callback_path(src)
        {
            match path.symlink_metadata() {
                Ok(meta) => {
                    let skipped = SkippedSpecialFiles::of(meta.file_type());
                    if !skipped.is_empty() {
                        ctx.skipped.add(skipped);
                        return libc::COPYFILE_SKIP;
                    }
                    if !meta.is_file() && !meta.is_symlink() {
                        ctx.stopped = Some(OpError::Unsupported(path, "copying this file type"));
                        return libc::COPYFILE_QUIT;
                    }
                }
                Err(error) => {
                    ctx.stopped = Some(op_io(&path, error));
                    return libc::COPYFILE_QUIT;
                }
            }
        }
        libc::COPYFILE_CONTINUE
    }

    let (src, dst) = (
        CString::new(source.as_os_str().as_bytes()).map_err(|e| op_io(source, e.into()))?,
        CString::new(dest.as_os_str().as_bytes()).map_err(|e| op_io(dest, e.into()))?,
    );
    let mut ctx = Box::new(Context {
        checkpoint,
        source: source.to_path_buf(),
        skipped: SkippedSpecialFiles::default(),
        finished_files: 0,
        stopped: None,
    });
    let mut flags = libc::COPYFILE_METADATA
        | libc::COPYFILE_DATA
        | libc::COPYFILE_RECURSIVE
        | libc::COPYFILE_NOFOLLOW
        | libc::COPYFILE_EXCL;
    if clone {
        flags |= libc::COPYFILE_CLONE;
    }
    // SAFETY: the state and Boxed context outlive the copyfile call.
    let rc = unsafe {
        let state = libc::copyfile_state_alloc();
        if state.is_null() {
            return Err(op_io(source, io::Error::last_os_error()));
        }
        libc::copyfile_state_set(state, libc::COPYFILE_STATE_STATUS_CB as u32, callback as *const c_void);
        libc::copyfile_state_set(state, libc::COPYFILE_STATE_STATUS_CTX as u32, (&raw mut *ctx).cast());
        let rc = libc::copyfile(src.as_ptr(), dst.as_ptr(), state, flags);
        // errno is read before the state is freed: freeing may overwrite it.
        let error = (rc != 0).then(io::Error::last_os_error);
        libc::copyfile_state_free(state);
        (rc, error)
    };
    let (rc, os_error) = rc;
    if let Some(error) = ctx.stopped.take() {
        return Err(error);
    }
    if rc == 0 { Ok(ctx.skipped) } else { Err(op_io(source, os_error.unwrap_or_else(io::Error::last_os_error))) }
}

#[cfg(not(target_os = "macos"))]
fn copy_tree(
    source: &Path,
    dest: &Path,
    _clone: bool,
    checkpoint: &mut dyn FnMut(u64) -> Result<(), OpError>,
) -> Result<SkippedSpecialFiles, OpError> {
    use std::io::{Read, Write};

    fn copy_entry(
        source: &Path,
        dest: &Path,
        copied: &mut u64,
        skipped: &mut SkippedSpecialFiles,
        checkpoint: &mut dyn FnMut(u64) -> Result<(), OpError>,
    ) -> Result<(), OpError> {
        let meta = source.symlink_metadata().map_err(io_err(source))?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(source).map_err(io_err(source))?;
            std::os::unix::fs::symlink(target, dest).map_err(io_err(dest))?;
            checkpoint(*copied)?;
            return Ok(());
        }
        if meta.is_dir() {
            std::fs::create_dir(dest).map_err(io_err(dest))?;
            for entry in std::fs::read_dir(source).map_err(io_err(source))? {
                let entry = entry.map_err(io_err(source))?;
                copy_entry(&entry.path(), &dest.join(entry.file_name()), copied, skipped, checkpoint)?;
            }
            std::fs::set_permissions(dest, meta.permissions()).map_err(io_err(dest))?;
            checkpoint(*copied)?;
            return Ok(());
        }
        if !meta.is_file() {
            let special = SkippedSpecialFiles::of(meta.file_type());
            if !special.is_empty() {
                skipped.add(special);
                return checkpoint(*copied);
            }
            return Err(OpError::Unsupported(source.to_path_buf(), "copying this file type"));
        }
        let mut input = std::fs::File::open(source).map_err(io_err(source))?;
        let mut output = std::fs::OpenOptions::new().write(true).create_new(true).open(dest).map_err(io_err(dest))?;
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            let read = input.read(&mut buffer).map_err(io_err(source))?;
            if read == 0 {
                break;
            }
            output.write_all(&buffer[..read]).map_err(io_err(dest))?;
            *copied = copied.saturating_add(read as u64);
            checkpoint(*copied)?;
        }
        output.set_permissions(meta.permissions()).map_err(io_err(dest))?;
        if let (Ok(accessed), Ok(modified)) = (meta.accessed(), meta.modified()) {
            let times = std::fs::FileTimes::new().set_accessed(accessed).set_modified(modified);
            output.set_times(times).map_err(io_err(dest))?;
        }
        checkpoint(*copied)?;
        Ok(())
    }

    let mut copied = 0;
    let mut skipped = SkippedSpecialFiles::default();
    copy_entry(source, dest, &mut copied, &mut skipped, checkpoint)?;
    Ok(skipped)
}

#[cfg(test)]
mod stage_cleanup_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_dropped_stage_removes_a_copied_read_only_folder() {
        let parent = tempfile::tempdir().expect("temp dir");
        let stage = Stage::create(&parent.path().join("target"), JobId(1), 0).expect("stage");
        let locked = stage.item.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("file.txt"), "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let container = stage.container.clone();
        drop(stage);
        assert!(!container.exists(), "the staging folder is gone, nothing is stranded");
    }
}

#[cfg(all(test, target_os = "macos"))]
mod copy_tree_tests {
    use super::*;

    fn os_error(result: Result<SkippedSpecialFiles, OpError>) -> i32 {
        match result {
            Err(OpError::Io(_, error)) => error.raw_os_error().expect("an OS error"),
            other => panic!("expected an I/O error, got {other:?}"),
        }
    }

    /// FS-3: a copyfile that fails reports the error copyfile set (errno is read
    /// before `copyfile_state_free`). Freeing the state happens not to touch errno
    /// on current macOS, so this guards the error path rather than the order alone.
    #[test]
    fn a_failed_copy_reports_copyfiles_own_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let missing = dir.path().join("missing.txt");
        let result = copy_tree(&missing, &dir.path().join("copy.txt"), false, &mut |_| Ok(()));
        assert_eq!(os_error(result), libc::ENOENT, "the source's own error, not 0 or another errno");
    }

    /// SF7: an item copyfile cannot read stops the copy with an error naming it.
    /// Before, the callback recorded it and continued, and copyfile returned 0.
    #[test]
    fn an_unreadable_item_stops_the_copy_and_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let tree = dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("a.txt"), "a").unwrap();
        let secret = tree.join("secret.txt");
        std::fs::write(&secret, "s").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = copy_tree(&tree, &dir.path().join("copy"), false, &mut |_| Ok(()));
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
        match &result {
            Err(OpError::Io(path, error)) => {
                assert_eq!(path, &secret, "the item, not the tree");
                assert_eq!(error.raw_os_error(), Some(libc::EACCES), "{error}");
            }
            other => panic!("expected the item's error, got {other:?}"),
        }
    }
}
