//! Lazy folder sizes: the visible-row scheduler, two low-QoS workers, the disk
//! cache and the FSEvents history that keeps it honest. The cache holds what the
//! rows show; the index beside it lets a walk read only the folders that changed.
//!
//! Panes report the folder rows their `uniform_list` shows; the scheduler keeps
//! the union of every pane's ranges, cancels rows that scrolled away and asks for
//! the rest nearest-the-top first. Measured sizes go into the cache and back to
//! the main thread through a channel; nothing here measures on the main thread.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crow_core::{FolderSizesMode, KnownSize};
use crow_fs::sizes::{Cache, Cancel, Index, MAX_ENTRIES, Measured};
use crow_macos::{Batch, DiskEvents, Event};
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::{App, AppContext as _, Context, Entity, Global};

use crate::ui::Ui;

/// FSEvents coalesces for a second; the app does not need faster.
pub const FSEVENTS_LATENCY: Duration = Duration::from_secs(1);
/// Wait this long after the last change before writing the cache.
pub const SAVE_DEBOUNCE: Duration = Duration::from_secs(10);
/// A steady stream of FSEvents (any activity on the boot volume signals a save)
/// must not postpone the write forever: save at least this often. The whole file is
/// rewritten each time, so often adds up to gigabytes a day. Quitting saves too.
pub const SAVE_MAX_DELAY: Duration = Duration::from_secs(300);
/// The index is several times bigger and only saves work after a launch, so it is
/// written this often at most (and when quitting).
const SAVE_INDEX_EVERY: Duration = Duration::from_secs(1800);
/// Queued FSEvents batches are merged into one pass of at most about this many events...
const MERGE_LIMIT: usize = 4096;
/// ...and the window gets this long to draw and take input before the next pass.
const EVENT_PAUSE: Duration = Duration::from_millis(50);
/// How often the system load is read, and how often a paused worker looks again.
const LOAD_EVERY: Duration = Duration::from_secs(2);
/// A pane that stops reporting (a closed window) stops keeping its rows alive.
const SOURCE_TTL: Duration = Duration::from_secs(5);
const WORKERS: usize = 2;
/// The bottom bar's "Sizing n of m folders" waits this long, so a quick fill doesn't flash it.
pub const SIZING_SHOWS_AFTER: Duration = Duration::from_millis(300);
/// A stale size is not walked again sooner than this after its last measurement...
const REMEASURE_MIN: Duration = Duration::from_secs(30);
/// ...or sooner than this many times the last walk's duration, if that is longer.
const REMEASURE_WALK_FACTOR: u32 = 10;

/// A pane's rows: `(source id, 0)` for its list, `(source id, k + 1)` for column k.
pub type SourceKey = (u64, usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeView {
    pub bytes: u64,
    pub stale: bool,
    pub version: u64,
}

impl From<SizeView> for KnownSize {
    fn from(size: SizeView) -> Self {
        KnownSize { bytes: size.bytes, stale: size.stale, version: size.version }
    }
}

struct Request {
    path: PathBuf,
    cancel: Cancel,
    generation: u64,
    /// Asked for by hand: walked even while the Mac is busy.
    manual: bool,
}

struct Outcome {
    path: PathBuf,
    generation: u64,
    measured: Option<Measured>,
    /// How long the walk took; scales the re-measure throttle.
    walk: Duration,
}

/// The size to show for a folder: measured automatically when the setting is on,
/// or measured once by View ▸ Calculate Folder Sizes. One rule for every view.
pub fn visible_size(path: &Path, cx: &gpui::App) -> Option<SizeView> {
    let service = cx.try_global::<SizeService>()?.0.read(cx);
    let automatic = cx.global::<Ui>().settings.folder_sizes == FolderSizesMode::Visible;
    (automatic || service.manual(path)).then(|| service.size(path)).flatten()
}

pub(crate) trait Sizer: Send + Sync {
    fn measure(&self, path: &Path, cancel: &Cancel) -> Option<Measured>;

    /// Whether `measure` has the answer without a walk.
    fn known(&self, _path: &Path) -> bool {
        false
    }
}

/// The index, and whether the disk is being watched: without the events it goes out of
/// date unnoticed, so it must not answer.
#[derive(Default)]
struct Tracked {
    index: Mutex<Index>,
    watching: AtomicBool,
}

impl Tracked {
    /// From the FSEvents queue, before the batch goes to the main thread.
    fn apply(&self, batch: &Batch) {
        let mut index = self.index.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if batch.events.iter().any(|event| event.flags.dropped()) {
            index.clear();
        }
        let changes: Vec<(PathBuf, bool)> =
            batch.events.iter().map(|event| (event.path.clone(), event.flags.must_scan_subdirs())).collect();
        index.apply(&changes);
        index.set_last_event_id(batch.resume);
    }
}

struct RealSizer(Arc<Tracked>);

impl Sizer for RealSizer {
    fn measure(&self, path: &Path, cancel: &Cancel) -> Option<Measured> {
        if self.0.watching.load(Ordering::Relaxed) {
            crow_fs::sizes::measure_indexed(path, cancel, &self.0.index)
        } else {
            crow_fs::sizes::measure(path, cancel)
        }
    }

    fn known(&self, path: &Path) -> bool {
        self.0.watching.load(Ordering::Relaxed) && crow_fs::sizes::known(path, &self.0.index).is_some()
    }
}

/// Whether the Mac is too busy to start a walk. Asked from the workers and the main thread.
type Busy = Arc<dyn Fn() -> bool + Send + Sync>;

fn system_busy() -> Busy {
    let last = Mutex::new((None::<Instant>, false));
    Arc::new(move || {
        let mut last = last.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.0.is_none_or(|at| at.elapsed() >= LOAD_EVERY) {
            let load = crow_macos::system_load();
            let busy = crow_core::load::busy(last.1, load.per_core, load.hot);
            if busy != last.1 {
                tracing::debug!(target: "crow::sizes", "walks {}: {load:?}", if busy { "paused" } else { "resumed" });
            }
            *last = (Some(Instant::now()), busy);
        }
        last.1
    })
}

struct Source {
    paths: Vec<PathBuf>,
    seen: Instant,
}

#[derive(Default)]
struct Scheduler {
    sources: HashMap<SourceKey, Source>,
    visible: Vec<PathBuf>,
    visible_set: HashSet<PathBuf>,
    cancels: HashMap<PathBuf, Cancel>,
    inflight: HashMap<PathBuf, u64>,
    /// In-flight walks an event touched (inside the walked folder): their result
    /// is out of date when it arrives. Events elsewhere on the disk don't count.
    touched: HashSet<PathBuf>,
    /// When each folder was last measured in this session, and how long it took.
    measured: HashMap<PathBuf, (Instant, Duration)>,
    /// Paths whose walk failed (unreadable, or a symlink): do not retry until the
    /// row leaves the screen or an event touches it.
    failed: HashSet<PathBuf>,
    sizes: HashMap<PathBuf, SizeView>,
    next_generation: u64,
    version: u64,
}

impl Scheduler {
    /// Show what the cache holds. A size measured in this session before the saved
    /// cache finished loading stays: the loaded file is older.
    fn seed(&mut self, cache: &Cache) {
        for (path, entry) in cache.entries() {
            self.sizes.entry(path.to_path_buf()).or_insert(SizeView {
                bytes: entry.bytes,
                stale: entry.stale,
                version: 0,
            });
        }
    }

    fn observe(&mut self, source: SourceKey, paths: &[PathBuf], cache: &Cache) -> Vec<Request> {
        if self.sources.get(&source).is_none_or(|old| old.paths != paths) {
            tracing::debug!(target: "crow::sizes", "source {source:?} reports {} rows", paths.len());
        }
        self.sources.insert(source, Source { paths: paths.to_vec(), seen: Instant::now() });
        self.sources.retain(|_, source| source.seen.elapsed() < SOURCE_TTL);
        let mut ordered: Vec<&Source> = self.sources.values().collect();
        ordered.sort_by_key(|source| std::cmp::Reverse(source.seen));
        let mut seen = HashSet::new();
        let mut visible = Vec::new();
        for source in ordered {
            for path in &source.paths {
                if seen.insert(path.clone()) {
                    visible.push(path.clone());
                }
            }
        }
        let visible_set: HashSet<PathBuf> = visible.iter().cloned().collect();
        for path in self.visible_set.difference(&visible_set) {
            tracing::debug!(target: "crow::sizes", "row left the screen: {}", path.display());
            if let Some(cancel) = self.cancels.remove(path) {
                cancel.cancel();
            }
            self.inflight.remove(path);
            self.touched.remove(path);
            self.failed.remove(path);
        }
        self.visible_set = visible_set;
        let mut requests = Vec::new();
        for path in &visible {
            if let Some(request) = self.request(path, cache, false) {
                requests.push(request);
            }
        }
        self.visible = visible;
        requests
    }

    /// Queue one path unless it is fresh, in flight or known to fail.
    ///
    /// `manual` (View ▸ Calculate Folder Sizes) ignores the re-measure throttle.
    fn request(&mut self, path: &Path, cache: &Cache, manual: bool) -> Option<Request> {
        if let Some(entry) = cache.get(path) {
            if let Some(view) = self.sizes.get_mut(path) {
                view.bytes = entry.bytes;
                view.stale = entry.stale;
            } else {
                self.sizes.insert(path.to_path_buf(), SizeView { bytes: entry.bytes, stale: entry.stale, version: 0 });
            }
        }
        if self.sizes.get(path).is_some_and(|size| !size.stale) {
            return None;
        }
        if self.inflight.contains_key(path) || self.failed.contains(path) {
            return None;
        }
        if !manual && self.throttled(path) {
            return None;
        }
        tracing::debug!(
            target: "crow::sizes",
            "request {} ({})",
            path.display(),
            if self.sizes.contains_key(path) { "stale" } else { "new" }
        );
        let cancel = Cancel::new();
        self.next_generation += 1;
        let generation = self.next_generation;
        self.cancels.insert(path.to_path_buf(), cancel.clone());
        self.inflight.insert(path.to_path_buf(), generation);
        Some(Request { path: path.to_path_buf(), cancel, generation, manual })
    }

    /// A stale size measured recently keeps showing; it is walked again once
    /// `max(30 s, 10 x its last walk)` has passed.
    fn throttled(&self, path: &Path) -> bool {
        self.measured
            .get(path)
            .is_some_and(|(at, walk)| at.elapsed() < REMEASURE_MIN.max(*walk * REMEASURE_WALK_FACTOR))
    }

    fn complete(&mut self, outcome: Outcome) -> bool {
        if self.inflight.get(&outcome.path) != Some(&outcome.generation) {
            return false;
        }
        self.inflight.remove(&outcome.path);
        self.cancels.remove(&outcome.path);
        tracing::debug!(
            target: "crow::sizes",
            "outcome {}: {}",
            outcome.path.display(),
            match (&outcome.measured, self.touched.contains(&outcome.path)) {
                (Some(_), false) => "fresh",
                (Some(_), true) => "stale (event inside the folder during the walk)",
                (None, _) => "failed",
            }
        );
        let stale = self.touched.remove(&outcome.path);
        match outcome.measured {
            Some(measured) => {
                self.failed.remove(&outcome.path);
                self.measured.insert(outcome.path.clone(), (Instant::now(), outcome.walk));
                self.version += 1;
                self.sizes.insert(outcome.path, SizeView { bytes: measured.bytes, stale, version: self.version });
                true
            }
            None => {
                if self.visible_set.contains(&outcome.path) {
                    self.failed.insert(outcome.path);
                }
                false
            }
        }
    }

    /// Copy the cache's staleness to the views a batch of changes reaches, and
    /// only those: going over every view for every batch froze the window.
    fn sync_stale(&mut self, changes: &[(PathBuf, bool)], cache: &Cache) -> bool {
        let mut changed = false;
        for path in cache.covered(changes) {
            if let (Some(entry), Some(size)) = (cache.get(path), self.sizes.get_mut(path)) {
                changed |= size.stale != entry.stale;
                size.stale = entry.stale;
            }
        }
        changed
    }

    /// The cache already marked what the events reach; sync the views and let
    /// the next `observe` re-request the visible stale rows.
    /// One pass for a whole batch of event paths, not one per event.
    fn mark_stale(&mut self, events: &[(PathBuf, bool)], cache: &Cache) -> bool {
        let mut changed = self.sync_stale(events, cache);
        let failed_before = self.failed.len();
        self.failed
            .retain(|failed| !events.iter().any(|(path, _)| failed.starts_with(path) || path.starts_with(failed)));
        changed |= self.failed.len() != failed_before;
        // A walk is out of date when something changed inside the folder it walks
        // (or, for a subtree rescan, somewhere above it).
        for walked in self.inflight.keys() {
            if events.iter().any(|(path, subtree)| path.starts_with(walked) || (*subtree && walked.starts_with(path))) {
                self.touched.insert(walked.clone());
            }
        }
        changed
    }

    /// The cache belongs to another volume: forget every size.
    fn forget_sizes(&mut self) {
        for cancel in self.cancels.values() {
            cancel.cancel();
        }
        self.cancels.clear();
        self.inflight.clear();
        self.touched.clear();
        self.failed.clear();
        self.sizes.clear();
    }

    /// These folders were replaced since the cache was saved: keep the bytes, mark them stale.
    fn mark_all_stale_in(&mut self, paths: &[PathBuf]) {
        for path in paths {
            if let Some(size) = self.sizes.get_mut(path) {
                size.stale = true;
            }
        }
    }

    /// Dropped events: stop the walks (they may have missed changes) and keep every
    /// size, stale, so the rows keep showing it until a walk replaces it.
    fn mark_all_stale(&mut self, cache: &Cache) {
        for cancel in self.cancels.values() {
            cancel.cancel();
        }
        self.cancels.clear();
        self.inflight.clear();
        self.touched.clear();
        self.failed.clear();
        for size in self.sizes.values_mut() {
            size.stale = true;
        }
        for (path, entry) in cache.entries() {
            if let Some(size) = self.sizes.get_mut(path) {
                size.bytes = entry.bytes;
            }
        }
    }

    /// The setting turned off: stop every request and forget the visible rows,
    /// keeping the measured sizes for when it turns on again.
    fn clear_visible(&mut self) {
        for cancel in self.cancels.values() {
            cancel.cancel();
        }
        self.cancels.clear();
        self.inflight.clear();
        self.touched.clear();
        self.failed.clear();
        self.visible.clear();
        self.visible_set.clear();
        self.sources.clear();
    }

    fn size(&self, path: &Path) -> Option<SizeView> {
        self.sizes.get(path).copied()
    }

    fn waiting(&self, path: &Path) -> bool {
        !self.sizes.contains_key(path) && !self.failed.contains(path)
    }

    /// `(still waiting, visible)`: rows with no size yet, or a stale one to be walked
    /// again (not throttled), against every visible folder row.
    fn progress(&self) -> (usize, usize) {
        let (waiting, total) = self.waiting_and_total();
        (total - waiting, total)
    }

    fn waiting_and_total(&self) -> (usize, usize) {
        let waiting = self
            .visible
            .iter()
            .filter(|path| {
                !self.failed.contains(*path)
                    && self.sizes.get(*path).is_none_or(|size| size.stale && !self.throttled(path))
            })
            .count();
        (waiting, self.visible.len())
    }

    /// Every visible row has a fresh size (or a walk that failed, which will not
    /// produce one). Q3: the list re-sorts once, here.
    fn visible_complete(&self) -> bool {
        self.visible.iter().all(|path| {
            self.failed.contains(path) || self.sizes.get(path).is_some_and(|size| !size.stale || self.throttled(path))
        })
    }
}

/// The app-wide folder-size service. Panes hold its entity; the window and the
/// Info pane observe it so a size that arrives repaints them.
pub struct FolderSizes {
    scheduler: Scheduler,
    cache: Arc<RwLock<Cache>>,
    workers: Option<[Sender<Request>; WORKERS]>,
    next_worker: usize,
    results: Option<UnboundedReceiver<Outcome>>,
    events: Option<UnboundedReceiver<Batch>>,
    events_tx: Option<UnboundedSender<Batch>>,
    fsevents: Option<DiskEvents>,
    tracked: Arc<Tracked>,
    /// The newest event when the service started: a first watch covers every walk.
    first_event: u64,
    save: Option<Sender<()>>,
    cache_path: PathBuf,
    watcher: bool,
    loaded: bool,
    generation: u64,
    next_source: Cell<u64>,
    /// Paths the one-off command measured while the setting is off; the Size
    /// column shows these even though automatic measuring is off.
    manual: HashSet<PathBuf>,
    /// Since when visible rows have waited for a size (on the motion clock).
    busy_since: Option<Instant>,
    busy: Busy,
    /// Whether rows are waiting while the workers hold back, as last seen.
    paused: bool,
    /// Tests measure synchronously on the main thread with this fake sizer.
    #[cfg(test)]
    test_sizer: Option<Arc<dyn Sizer>>,
    /// Requests a test's render queued; `measure_now` runs them.
    #[cfg(test)]
    pending: Vec<Request>,
}

/// How many folders of a finished Space scan go into the size cache.
const SPACE_FEED_LIMIT: usize = 5_000;

#[derive(Clone)]
pub struct SizeService(pub Entity<FolderSizes>);

impl Global for SizeService {}

/// `cache_dir` holds `folder-sizes.json`; `watcher` starts the FSEvents stream
/// (off in tests, which drive the scheduler directly).
pub fn init_at(cx: &mut App, cache_dir: PathBuf, watcher: bool) {
    let cache = Arc::new(RwLock::new(Cache::default()));
    let (results_tx, results_rx) = unbounded();
    let (events_tx, events_rx) = unbounded();
    let (save_tx, save_rx) = channel();
    let busy = system_busy();
    let tracked = Arc::new(Tracked::default());
    let workers = spawn_workers(cache.clone(), results_tx, Arc::new(RealSizer(tracked.clone())), busy.clone());
    spawn_saver(cache.clone(), tracked.clone(), cache_dir.join("folder-sizes.json"), save_rx);
    let entity = cx.new(|_| FolderSizes {
        scheduler: Scheduler::default(),
        cache,
        workers: Some(workers),
        next_worker: 0,
        results: Some(results_rx),
        events: Some(events_rx),
        events_tx: Some(events_tx),
        fsevents: None,
        tracked,
        first_event: crow_macos::current_event_id(),
        save: Some(save_tx),
        cache_path: cache_dir.join("folder-sizes.json"),
        watcher,
        loaded: false,
        generation: 0,
        next_source: Cell::new(0),
        manual: HashSet::new(),
        busy_since: None,
        busy,
        paused: false,
        #[cfg(test)]
        test_sizer: None,
        #[cfg(test)]
        pending: Vec::new(),
    });
    entity.update(cx, |service, cx| service.start(cx));
    // Saves are minutes apart, so quitting writes what is still only in memory.
    let quitting = entity.clone();
    cx.on_app_quit(move |cx| {
        let service = quitting.read(cx);
        let (cache, tracked, path) = (service.cache.clone(), service.tracked.clone(), service.cache_path.clone());
        cx.background_spawn(async move {
            save(&cache, &path);
            save_index(&tracked, &path);
        })
    })
    .detach();
    cx.set_global(SizeService(entity));
}

/// A service for tests: no threads, no FSEvents, and `sizer` runs on the main
/// thread when `observe` asks for a row. The pane tests draw twice to see the
/// value, which is what a real result's notify would do.
#[cfg(test)]
pub fn init_for_tests(cx: &mut App, sizer: Arc<dyn Sizer>) {
    let entity = cx.new(|_| FolderSizes {
        scheduler: Scheduler::default(),
        cache: Arc::new(RwLock::new(Cache::default())),
        workers: None,
        next_worker: 0,
        results: None,
        events: None,
        events_tx: None,
        fsevents: None,
        tracked: Arc::default(),
        first_event: 0,
        save: None,
        cache_path: PathBuf::new(),
        watcher: false,
        loaded: true,
        generation: 0,
        next_source: Cell::new(0),
        manual: HashSet::new(),
        busy_since: None,
        busy: Arc::new(|| false),
        paused: false,
        test_sizer: Some(sizer),
        pending: Vec::new(),
    });
    cx.set_global(SizeService(entity));
}

impl FolderSizes {
    /// A finished Space scan measured every folder it walked: put the biggest into the cache
    /// and show them in the Size column (as fresh measurements; an FSEvents change after
    /// `start_event` marks them stale as usual).
    pub fn feed_space(&mut self, tree: &crow_fs::space::SpaceTree, start_event: u64, cx: &mut Context<Self>) {
        let mut all = tree.folder_measures();
        all.sort_by(|a, b| b.2.bytes.cmp(&a.2.bytes).then_with(|| a.0.cmp(&b.0)));
        all.truncate(SPACE_FEED_LIMIT);
        {
            let mut cache = self.cache.write().unwrap_or_else(|poisoned| poisoned.into_inner());
            for (path, inode, measured) in &all {
                cache.insert(path, *inode, measured, start_event, now());
            }
            cache.prune(MAX_ENTRIES);
        }
        for (path, _, measured) in all {
            self.scheduler.version += 1;
            let version = self.scheduler.version;
            self.scheduler.sizes.insert(path, SizeView { bytes: measured.bytes, stale: false, version });
        }
        if let Some(save) = &self.save {
            save.send(()).ok();
        }
        self.generation += 1;
        cx.notify();
    }

    pub fn source(&self) -> u64 {
        let id = self.next_source.get();
        self.next_source.set(id + 1);
        id
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn size(&self, path: &Path) -> Option<SizeView> {
        self.scheduler.size(path)
    }

    /// A folder row whose first size has not arrived and whose walk did not fail:
    /// the Size column shows a placeholder, not `--`.
    pub fn waiting(&self, path: &Path) -> bool {
        self.scheduler.waiting(path)
    }

    /// `(done, total)` visible folder rows while some still wait for a size, once
    /// that has lasted `SIZING_SHOWS_AFTER`: a fast fill never shows it.
    pub fn sizing(&self) -> Option<(usize, usize)> {
        let since = self.busy_since?;
        (crate::clock::elapsed(since) >= SIZING_SHOWS_AFTER).then(|| self.scheduler.progress())
    }

    /// Whether the rows `sizing` counts are waiting for the Mac to calm down.
    pub fn sizing_paused(&self) -> bool {
        self.paused
    }

    /// Start or stop the "busy" clock behind `sizing`. When it starts, wake the
    /// panes once the delay has passed so the line can appear.
    fn track_busy(&mut self, cx: &mut Context<Self>) {
        let (waiting, _) = self.scheduler.waiting_and_total();
        if waiting == 0 {
            self.paused = false;
            if self.busy_since.take().is_some() {
                cx.notify();
            }
            return;
        }
        if self.busy_since.is_none() {
            let since = crate::clock::now();
            self.busy_since = Some(since);
            self.paused = (self.busy)();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SIZING_SHOWS_AFTER).await;
                this.update(cx, |_, cx| cx.notify()).ok();
                // While this wait lasts, say when the walks pause or resume.
                loop {
                    cx.background_executor().timer(LOAD_EVERY).await;
                    let waiting = this.update(cx, |service, cx| {
                        let paused = (service.busy)();
                        if service.busy_since == Some(since) && std::mem::replace(&mut service.paused, paused) != paused
                        {
                            cx.notify();
                        }
                        service.busy_since == Some(since)
                    });
                    if !waiting.unwrap_or(false) {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    /// Whether every visible row's size is in (or its walk failed). The pane
    /// re-sorts by size when this turns true.
    pub fn visible_complete(&self) -> bool {
        self.scheduler.visible_complete()
    }

    /// A path the one-off command measured while automatic sizes are off.
    pub fn manual(&self, path: &Path) -> bool {
        self.manual.contains(path)
    }

    /// The setting turned off: cancel the visible requests and stop reporting.
    pub fn pause(&mut self) {
        self.scheduler.clear_visible();
        // Off keeps no stream open: it watches `/` and wakes the process for every
        // change on the disk. `observe` starts it again when sizes come back.
        self.fsevents = None;
        self.tracked.watching.store(false, Ordering::Relaxed);
    }

    /// View ▸ Calculate Folder Sizes: measure `paths` once, regardless of the
    /// setting, and remember them so the Size column shows the result.
    pub fn measure_once(&mut self, paths: &[PathBuf], _cx: &mut Context<Self>) {
        let cache = self.cache.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut requests = Vec::new();
        let busy = (self.busy)();
        for path in paths {
            // A walk held back by load is asked for again, by hand this time.
            if busy
                && self.scheduler.inflight.remove(path).is_some()
                && let Some(cancel) = self.scheduler.cancels.remove(path)
            {
                cancel.cancel();
            }
            self.manual.insert(path.clone());
            self.scheduler.failed.remove(path);
            if let Some(request) = self.scheduler.request(path, &cache, true) {
                requests.push(request);
            }
        }
        drop(cache);
        #[cfg(test)]
        if self.test_sizer.is_some() {
            self.pending.extend(requests);
            return;
        }
        for request in requests {
            self.dispatch(request);
        }
    }

    /// Called from a pane's row renderer with the rows it shows. Enqueues only;
    /// never notifies, so it cannot make the render loop.
    pub fn observe(&mut self, source: SourceKey, paths: &[PathBuf], cx: &mut Context<Self>) {
        self.ensure_watcher(cx);
        if !self.loaded {
            // The rows are asked for again once the index is there to spare the walks.
            return;
        }
        let cache = self.cache.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        let requests = self.scheduler.observe(source, paths, &cache);
        drop(cache);
        self.track_busy(cx);
        #[cfg(test)]
        if self.test_sizer.is_some() {
            self.pending.extend(requests);
            return;
        }
        for request in requests {
            self.dispatch(request);
        }
    }

    /// A size the saved cache would have held when the app started.
    #[cfg(test)]
    pub fn seed_for_tests(&mut self, path: &Path, bytes: u64) {
        let mut cache = self.cache.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        // io-ok: test seeding; the inode must match the folder or validation would stale it.
        let inode = std::fs::metadata(path).map(|meta| inode(&meta)).unwrap_or(0);
        cache.insert(path, inode, &Measured { bytes, ..Default::default() }, 0, 1);
        self.scheduler.seed(&cache);
    }

    /// How many rows the panes' reports leave visible, and how many walks are queued
    /// and not cancelled, and how many were cancelled.
    #[cfg(test)]
    pub fn visible_and_live_requests(&self) -> (usize, usize, usize) {
        let live = self.pending.iter().filter(|request| !request.cancel.is_cancelled()).count();
        (self.scheduler.visible.len(), live, self.pending.len() - live)
    }

    /// Run the requests a test's render queued. Tests call this between draws so
    /// the before/after states are deterministic.
    #[cfg(test)]
    pub fn measure_now(&mut self, cx: &mut Context<Self>) {
        let Some(sizer) = self.test_sizer.clone() else { return };
        let pending = std::mem::take(&mut self.pending);
        let mut changed = false;
        for request in pending {
            if request.cancel.is_cancelled() {
                continue;
            }
            let measured = sizer.measure(&request.path, &request.cancel);
            let outcome =
                Outcome { path: request.path, generation: request.generation, measured, walk: Duration::ZERO };
            if self.scheduler.complete(outcome) {
                changed = true;
            }
        }
        if changed {
            self.generation += 1;
            self.track_busy(cx);
            cx.notify();
        }
    }

    fn dispatch(&mut self, request: Request) {
        let Some(workers) = &mut self.workers else { return };
        let worker = self.next_worker;
        self.next_worker = (self.next_worker + 1) % WORKERS;
        workers[worker].send(request).ok();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let mut results = self.results.take().expect("started once");
        cx.spawn(async move |this, cx| {
            while let Some(outcome) = results.next().await {
                this.update(cx, |service, cx| service.on_outcome(outcome, cx)).ok();
            }
        })
        .detach();

        let mut events = self.events.take().expect("started once");
        cx.spawn(async move |this, cx| {
            while let Some(mut batch) = events.next().await {
                // A backlog (a replay at launch, a busy disk) is handled in merged
                // passes with a breath between them, not batch after batch.
                while batch.events.len() < MERGE_LIMIT
                    && let Ok(more) = events.try_recv()
                {
                    batch.events.extend(more.events);
                    batch.resume = more.resume;
                }
                let batch = Batch { events: merge_events(batch.events), ..batch };
                this.update(cx, |service, cx| service.on_events(batch, cx)).ok();
                cx.background_executor().timer(EVENT_PAUSE).await;
            }
        })
        .detach();

        // Startup load (the one disk read allowed on the main thread): the cache is a
        // few KB, so the first window paints the sizes it holds. Checking that the
        // folders are still the same ones happens in the background afterwards.
        let started = Instant::now();
        let loaded = Cache::load(&self.cache_path);
        tracing::debug!(
            target: "crow::sizes",
            "cache loaded: {} entries in {} ms",
            loaded.len(),
            started.elapsed().as_millis()
        );
        {
            let mut cache = self.cache.write().unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.absorb_loaded(loaded);
            self.scheduler.seed(&cache);
        }
        let index_path = index_path(&self.cache_path);
        let snapshot = self.cache.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        cx.spawn(async move |this, cx| {
            let (replaced, uuid, index) = cx
                .background_spawn(async move {
                    let started = Instant::now();
                    // io-ok: inside background_spawn; a recreated folder must not show the old inode's size.
                    let replaced = snapshot.replaced_paths();
                    tracing::debug!(
                        target: "crow::sizes",
                        "validated {} entries in {} ms, {} replaced",
                        snapshot.len(),
                        started.elapsed().as_millis(),
                        replaced.len()
                    );
                    // io-ok: inside background_spawn
                    let dev = std::fs::metadata("/").map(|meta| device(&meta)).unwrap_or(0);
                    let current = crow_macos::volume_uuid(dev);
                    let started = Instant::now();
                    // io-ok: inside background_spawn
                    let index = Index::load(&index_path);
                    tracing::debug!(
                        target: "crow::sizes",
                        "index loaded: {} entries in {} ms",
                        index.len(),
                        started.elapsed().as_millis()
                    );
                    (replaced, (snapshot.volume_uuid().map(str::to_owned), current), index)
                })
                .await;
            let (stored, current) = uuid;
            this.update(cx, |service, cx| {
                {
                    let mut cache = service.cache.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let (Some(stored), Some(current)) = (stored.as_deref(), current.as_deref())
                        && stored != current
                    {
                        // A different volume: the sizes and the event history belong to another disk.
                        cache.reset_history();
                        service.scheduler.forget_sizes();
                    } else {
                        cache.mark_paths_stale(&replaced);
                        service.scheduler.mark_all_stale_in(&replaced);
                    }
                    if cache.volume_uuid().is_none() {
                        cache.set_volume_uuid(current.clone());
                    }
                }
                {
                    let mut live = service.tracked.index.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if index.volume_uuid() == current.as_deref() && index.last_event_id() != 0 {
                        live.absorb_loaded(index);
                    }
                    live.set_volume_uuid(current);
                }
                service.loaded = true;
                service.ensure_watcher(cx);
                service.generation += 1;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Start the FSEvents stream once the cache is loaded and the setting asks
    /// for visible sizes. Off keeps the stream off (and the bench deterministic).
    fn ensure_watcher(&mut self, cx: &mut Context<Self>) {
        if !self.watcher || !self.loaded || self.fsevents.is_some() {
            return;
        }
        if cx.global::<Ui>().settings.folder_sizes != FolderSizesMode::Visible {
            return;
        }
        let since = {
            let cache = self.cache.read().unwrap_or_else(|poisoned| poisoned.into_inner());
            let index = self.tracked.index.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // The two files are written at different times: start from the older one.
            let saved = [cache.last_event_id(), index.last_event_id()];
            saved.into_iter().filter(|id| *id != 0).min().unwrap_or(self.first_event)
        };
        let Some(tx) = self.events_tx.clone() else { return };
        tracing::debug!(
            target: "crow::sizes",
            "watcher start since event {since} (now {})",
            crow_macos::current_event_id()
        );
        let tracked = self.tracked.clone();
        self.fsevents = crow_macos::watch_disk(since, FSEVENTS_LATENCY, move |batch| {
            tracked.apply(&batch);
            tx.unbounded_send(batch).ok();
        });
        self.tracked.watching.store(self.fsevents.is_some(), Ordering::Relaxed);
    }

    fn on_outcome(&mut self, outcome: Outcome, cx: &mut Context<Self>) {
        let path = outcome.path.clone();
        if self.scheduler.complete(outcome) {
            if self.scheduler.size(&path).is_some_and(|size| size.stale) {
                // The worker stored it fresh; an event inside the folder came
                // while it walked.
                let mut cache = self.cache.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                cache.mark_stale(&path);
                self.scheduler.sync_stale(&[(path.clone(), false)], &cache);
            }
            self.generation += 1;
            if let Some(save) = &self.save {
                save.send(()).ok();
            }
            self.track_busy(cx);
            cx.notify();
        }
    }

    fn on_events(&mut self, batch: Batch, cx: &mut Context<Self>) {
        // `changed`: something to save. `visible`: a size changed state or a failed
        // row may be retried; only then does the service wake the panes.
        let mut changed = false;
        let mut visible = false;
        let mut restart = false;
        let mut touched = Vec::new();
        {
            let mut cache = self.cache.write().unwrap_or_else(|poisoned| poisoned.into_inner());
            for event in batch.events {
                if event.flags.dropped() {
                    tracing::debug!(
                        target: "crow::sizes",
                        "dropped events flag on {} (keeping {} entries, stale)",
                        event.path.display(),
                        cache.len()
                    );
                    // Events were lost: any size may be out of date, none is wrong
                    // enough to hide. Keep the bytes, show them dimmed, measure again.
                    visible |= cache.mark_all_stale();
                    self.scheduler.mark_all_stale(&cache);
                    changed = true;
                    continue;
                }
                if event.flags.root_changed() {
                    tracing::debug!(target: "crow::sizes", "root changed: {}", event.path.display());
                    // The root the stream watches is gone or renamed: start a new one.
                    restart = true;
                    changed = true;
                    continue;
                }
                if event.flags.history_done() {
                    // The marker only says the replay is complete; it is not a
                    // changed folder and must not make anything stale.
                    continue;
                }
                let subtree = event.flags.must_scan_subdirs();
                if subtree {
                    tracing::debug!(target: "crow::sizes", "must-scan {}", event.path.display());
                }
                touched.push((event.path, subtree));
                changed = true;
            }
            cache.set_last_event_id(batch.resume);
            visible |= cache.mark_changed(&touched);
            visible |= self.scheduler.mark_stale(&touched, &cache);
        }
        if restart {
            self.fsevents = None;
            self.ensure_watcher(cx);
        }
        if changed && let Some(save) = &self.save {
            save.send(()).ok();
        }
        if visible {
            self.generation += 1;
            self.track_busy(cx);
            cx.notify();
        }
    }
}

/// One event per changed folder and flag set, the latest kept, in order.
fn merge_events(events: Vec<Event>) -> Vec<Event> {
    let mut seen = HashSet::new();
    let mut kept: Vec<Event> =
        events.into_iter().rev().filter(|event| seen.insert((event.path.clone(), event.flags.0))).collect();
    kept.reverse();
    kept
}

fn spawn_workers(
    cache: Arc<RwLock<Cache>>,
    results: UnboundedSender<Outcome>,
    sizer: Arc<dyn Sizer>,
    busy: Busy,
) -> [Sender<Request>; WORKERS] {
    let mut senders = Vec::with_capacity(WORKERS);
    for index in 0..WORKERS {
        let (tx, rx) = channel();
        let cache = cache.clone();
        let results = results.clone();
        let sizer = sizer.clone();
        let busy = busy.clone();
        std::thread::Builder::new()
            .name(format!("crow-sizes-{index}"))
            .spawn(move || {
                crow_fs::sizes::set_low_qos();
                worker(rx, cache, results, sizer, busy);
            })
            .ok();
        senders.push(tx);
    }
    [senders.remove(0), senders.remove(0)]
}

/// The next request to act on. While the Mac is busy only cancelled ones (answered
/// without a walk), those asked for by hand and those that need none get through; the
/// rest wait here.
/// `None` once the service is gone.
fn next_request(
    rx: &Receiver<Request>,
    queue: &mut VecDeque<Request>,
    busy: &Busy,
    sizer: &dyn Sizer,
) -> Option<Request> {
    loop {
        if queue.is_empty() {
            queue.push_back(rx.recv().ok()?);
        }
        queue.extend(rx.try_iter());
        let paused = busy();
        let ready = queue.iter().position(|request| {
            !paused || request.manual || request.cancel.is_cancelled() || sizer.known(&request.path)
        });
        if let Some(ready) = ready {
            return queue.remove(ready);
        }
        match rx.recv_timeout(LOAD_EVERY) {
            Ok(request) => queue.push_back(request),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn worker(
    rx: Receiver<Request>,
    cache: Arc<RwLock<Cache>>,
    results: UnboundedSender<Outcome>,
    sizer: Arc<dyn Sizer>,
    busy: Busy,
) {
    let mut queue = VecDeque::new();
    while let Some(request) = next_request(&rx, &mut queue, &busy, &*sizer) {
        if request.cancel.is_cancelled() {
            results
                .unbounded_send(Outcome {
                    path: request.path,
                    generation: request.generation,
                    measured: None,
                    walk: Duration::ZERO,
                })
                .ok();
            continue;
        }
        let start_event = cache.read().unwrap_or_else(|poisoned| poisoned.into_inner()).last_event_id();
        // io-ok: size worker thread
        let inode = std::fs::metadata(&request.path).map(|meta| inode(&meta)).unwrap_or(0);
        let walk_started = Instant::now();
        let measured = sizer.measure(&request.path, &request.cancel);
        tracing::debug!(
            target: "crow::sizes",
            "walk {}: {} ms, {}",
            request.path.display(),
            walk_started.elapsed().as_millis(),
            if measured.is_some() { "measured" } else { "no result" }
        );
        if let Some(measured) = &measured {
            let mut cache = cache.write().unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.insert(&request.path, inode, measured, start_event, now());
            cache.prune(MAX_ENTRIES);
        }
        let walk = walk_started.elapsed();
        results.unbounded_send(Outcome { path: request.path, generation: request.generation, measured, walk }).ok();
    }
}

fn spawn_saver(cache: Arc<RwLock<Cache>>, tracked: Arc<Tracked>, path: PathBuf, rx: Receiver<()>) {
    std::thread::Builder::new()
        .name("crow-sizes-save".into())
        .spawn(move || {
            let mut index_saved = None::<Instant>;
            loop {
                match rx.recv() {
                    Ok(()) => {
                        let connected = wait_for_save(&rx, SAVE_DEBOUNCE, SAVE_MAX_DELAY);
                        save(&cache, &path);
                        if index_saved.is_none_or(|at| at.elapsed() >= SAVE_INDEX_EVERY) {
                            save_index(&tracked, &path);
                            index_saved = Some(Instant::now());
                        }
                        if !connected {
                            break;
                        }
                    }
                    Err(_) => {
                        save(&cache, &path);
                        break;
                    }
                }
            }
        })
        .ok();
}

/// Wait for a quiet `debounce` window, but never past `max` from the first
/// signal: FSEvents on the boot volume can keep signalling forever, and a cache
/// that is only written on quit loses every measurement if the app crashes.
/// Returns false when the sender is gone.
fn wait_for_save(rx: &Receiver<()>, debounce: Duration, max: Duration) -> bool {
    wait_for_save_with(|timeout| rx.recv_timeout(timeout), Instant::now, debounce, max)
}

fn wait_for_save_with(
    mut receive: impl FnMut(Duration) -> Result<(), RecvTimeoutError>,
    now: impl Fn() -> Instant,
    debounce: Duration,
    max: Duration,
) -> bool {
    let deadline = now() + max;
    loop {
        let left = deadline.saturating_duration_since(now());
        if left.is_zero() {
            return true;
        }
        match receive(left.min(debounce)) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => return true,
            Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}

fn save(cache: &RwLock<Cache>, path: &Path) {
    // The saver thread and the quit hook share one temporary file.
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let snapshot = cache.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    snapshot.save(path).ok();
}

fn index_path(cache_path: &Path) -> PathBuf {
    cache_path.with_file_name("folder-index.json")
}

fn save_index(tracked: &Tracked, cache_path: &Path) {
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let snapshot = tracked.index.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    // Never watched: nothing in it can be trusted later.
    if snapshot.last_event_id() != 0 {
        snapshot.save(&index_path(cache_path)).ok();
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs())
}

// io-ok: type only
fn inode(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

// io-ok: type only
fn device(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.dev()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    fn cache_with(path: &str, bytes: u64, stale: bool) -> Cache {
        let mut cache = Cache::default();
        cache.insert(Path::new(path), 1, &Measured { bytes, ..Default::default() }, 0, 1);
        if stale {
            cache.mark_stale(Path::new(path));
        }
        cache
    }

    struct NoSizer;

    impl Sizer for NoSizer {
        fn measure(&self, _: &Path, _: &Cancel) -> Option<Measured> {
            None
        }
    }

    #[gpui::test]
    fn turning_sizes_off_closes_the_disk_wide_stream(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| init_for_tests(cx, Arc::new(NoSizer)));
        let service = cx.update(|cx| cx.global::<SizeService>().0.clone());
        service.update(cx, |service, _| {
            service.fsevents = crow_macos::watch_disk(0, FSEVENTS_LATENCY, |_| {});
            service.tracked.watching.store(true, Ordering::Relaxed);
            assert!(service.fsevents.is_some(), "the stream starts while sizes are visible");
            service.pause();
            assert!(service.fsevents.is_none(), "off closes it");
            assert!(!service.tracked.watching.load(Ordering::Relaxed), "and the index stops answering");
        });
    }

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn requests_are_nearest_the_top_and_deduplicated() {
        let mut scheduler = Scheduler::default();
        let cache = Cache::default();
        let requests = scheduler.observe((0, 0), &paths(&["/a", "/b", "/a", "/c"]), &cache);
        let asked: Vec<&Path> = requests.iter().map(|request| request.path.as_path()).collect();
        assert_eq!(asked, [Path::new("/a"), Path::new("/b"), Path::new("/c")]);
        assert!(scheduler.observe((0, 0), &paths(&["/a", "/b", "/c"]), &cache).is_empty(), "in flight");
    }

    #[test]
    fn scrolling_away_cancels_and_ignores_the_result() {
        let mut scheduler = Scheduler::default();
        let cache = Cache::default();
        let requests = scheduler.observe((0, 0), &paths(&["/a", "/b"]), &cache);
        let a = requests.iter().find(|request| request.path == Path::new("/a")).unwrap();
        assert!(!a.cancel.is_cancelled());
        scheduler.observe((0, 0), &paths(&["/b"]), &cache);
        assert!(a.cancel.is_cancelled());
        assert!(!scheduler.complete(Outcome {
            path: PathBuf::from("/a"),
            generation: a.generation,
            measured: Some(Measured { bytes: 10, ..Default::default() }),
            walk: Duration::ZERO,
        }));
        assert_eq!(scheduler.size(Path::new("/a")), None);
    }

    #[test]
    fn a_fresh_cache_entry_shows_at_once_and_a_stale_one_is_remeasured() {
        let mut scheduler = Scheduler::default();
        let cache = cache_with("/a", 42, false);
        assert!(scheduler.observe((0, 0), &paths(&["/a"]), &cache).is_empty());
        assert_eq!(scheduler.size(Path::new("/a")), Some(SizeView { bytes: 42, stale: false, version: 0 }));
        let stale = cache_with("/a", 42, true);
        let requests = scheduler.observe((0, 0), &paths(&["/a"]), &stale);
        assert_eq!(requests.len(), 1);
        assert!(scheduler.complete(Outcome {
            path: PathBuf::from("/a"),
            generation: requests[0].generation,
            measured: Some(Measured { bytes: 50, ..Default::default() }),
            walk: Duration::ZERO,
        }));
        assert_eq!(scheduler.size(Path::new("/a")), Some(SizeView { bytes: 50, stale: false, version: 1 }));
    }

    #[test]
    fn a_walk_that_saw_a_change_stays_stale_and_seeding_keeps_newer_sizes() {
        let mut scheduler = Scheduler::default();
        let cache = Cache::default();
        let requests = scheduler.observe((0, 0), &paths(&["/a"]), &cache);
        scheduler.mark_stale(&[(PathBuf::from("/a/inner"), false)], &cache);
        assert!(scheduler.complete(Outcome {
            path: PathBuf::from("/a"),
            generation: requests[0].generation,
            measured: Some(Measured { bytes: 7, ..Default::default() }),
            walk: Duration::ZERO,
        }));
        assert_eq!(scheduler.size(Path::new("/a")).map(|size| (size.bytes, size.stale)), Some((7, true)));
        // The saved cache finishes loading after the measurement: it must not erase it.
        scheduler.seed(&cache_with("/a", 1, false));
        scheduler.seed(&cache_with("/b", 2, false));
        assert_eq!(scheduler.size(Path::new("/a")).map(|size| size.bytes), Some(7));
        assert_eq!(scheduler.size(Path::new("/b")).map(|size| size.bytes), Some(2));
    }

    #[test]
    fn one_batch_of_events_clears_every_failed_path_it_touches() {
        let mut scheduler = Scheduler::default();
        scheduler.failed.insert(PathBuf::from("/x/a"));
        scheduler.failed.insert(PathBuf::from("/y/b"));
        scheduler.failed.insert(PathBuf::from("/z/c"));
        scheduler.mark_stale(&[(PathBuf::from("/x"), false), (PathBuf::from("/y/b/deep"), false)], &Cache::default());
        assert_eq!(scheduler.failed.len(), 1);
        assert!(scheduler.failed.contains(Path::new("/z/c")));
    }

    #[test]
    fn a_failed_walk_is_not_retried_until_the_row_leaves() {
        let mut scheduler = Scheduler::default();
        let cache = Cache::default();
        let requests = scheduler.observe((0, 0), &paths(&["/locked"]), &cache);
        assert_eq!(requests.len(), 1);
        assert!(!scheduler.complete(Outcome {
            path: PathBuf::from("/locked"),
            generation: requests[0].generation,
            measured: None,
            walk: Duration::ZERO,
        }));
        assert!(scheduler.observe((0, 0), &paths(&["/locked"]), &cache).is_empty());
        scheduler.observe((0, 0), &[], &cache);
        assert_eq!(scheduler.observe((0, 0), &paths(&["/locked"]), &cache).len(), 1, "scrolling back retries");
    }

    #[test]
    fn two_panes_share_the_visible_union() {
        let mut scheduler = Scheduler::default();
        let cache = Cache::default();
        scheduler.observe((0, 0), &paths(&["/a", "/b"]), &cache);
        let column = scheduler.observe((0, 1), &paths(&["/c"]), &cache);
        assert_eq!(column.len(), 1);
        assert_eq!(scheduler.visible, paths(&["/c", "/a", "/b"]), "the newest source is first");
        scheduler.observe((0, 0), &paths(&["/b"]), &cache);
        assert_eq!(scheduler.visible, paths(&["/b", "/c"]));
    }

    struct FakeSizer {
        seen: Mutex<Vec<PathBuf>>,
        bytes: u64,
    }

    impl Sizer for FakeSizer {
        fn measure(&self, path: &Path, _: &Cancel) -> Option<Measured> {
            self.seen.lock().unwrap().push(path.to_path_buf());
            Some(Measured { bytes: self.bytes, items: 1, ..Default::default() })
        }
    }

    #[test]
    fn a_worker_measures_in_order_and_fills_the_cache() {
        let cache = Arc::new(RwLock::new(Cache::default()));
        let (results_tx, mut results_rx) = unbounded();
        let fake = Arc::new(FakeSizer { seen: Mutex::new(Vec::new()), bytes: 7 });
        let (tx, rx) = mpsc::channel();
        let worker_cache = cache.clone();
        let worker_fake = fake.clone();
        std::thread::spawn(move || worker(rx, worker_cache, results_tx, worker_fake, Arc::new(|| false)));
        for path in ["/a", "/b"] {
            tx.send(Request { path: PathBuf::from(path), cancel: Cancel::new(), generation: 1, manual: false })
                .unwrap();
        }
        let first = futures::executor::block_on(results_rx.recv()).unwrap();
        let second = futures::executor::block_on(results_rx.recv()).unwrap();
        assert_eq!(first.path, PathBuf::from("/a"));
        assert_eq!(second.path, PathBuf::from("/b"));
        assert_eq!(*fake.seen.lock().unwrap(), paths(&["/a", "/b"]));
        assert_eq!(cache.read().unwrap().get(Path::new("/a")).unwrap().bytes, 7);
    }

    #[test]
    fn a_cancelled_request_is_not_measured() {
        let cache = Arc::new(RwLock::new(Cache::default()));
        let (results_tx, mut results_rx) = unbounded();
        let fake = Arc::new(FakeSizer { seen: Mutex::new(Vec::new()), bytes: 7 });
        let (tx, rx) = mpsc::channel();
        let worker_cache = cache.clone();
        let worker_fake = fake.clone();
        std::thread::spawn(move || worker(rx, worker_cache, results_tx, worker_fake, Arc::new(|| false)));
        let cancel = Cancel::new();
        cancel.cancel();
        tx.send(Request { path: PathBuf::from("/a"), cancel, generation: 1, manual: false }).unwrap();
        let outcome = futures::executor::block_on(results_rx.recv()).unwrap();
        assert!(outcome.measured.is_none());
        assert!(fake.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_busy_mac_holds_walks_back_except_those_asked_for_by_hand() {
        let (results_tx, mut results_rx) = unbounded();
        let fake = Arc::new(FakeSizer { seen: Mutex::new(Vec::new()), bytes: 7 });
        let calm = Arc::new(AtomicBool::new(false));
        let gate = calm.clone();
        let (tx, rx) = mpsc::channel();
        let sizer = fake.clone();
        std::thread::spawn(move || {
            worker(rx, Arc::default(), results_tx, sizer, Arc::new(move || !gate.load(Ordering::SeqCst)))
        });
        for (path, manual) in [("/auto", false), ("/by-hand", true)] {
            tx.send(Request { path: PathBuf::from(path), cancel: Cancel::new(), generation: 1, manual }).unwrap();
        }
        let first = futures::executor::block_on(results_rx.recv()).unwrap();
        assert_eq!(first.path, PathBuf::from("/by-hand"));
        assert_eq!(*fake.seen.lock().unwrap(), paths(&["/by-hand"]));
        calm.store(true, Ordering::SeqCst);
        let second = futures::executor::block_on(results_rx.recv()).unwrap();
        assert_eq!(second.path, PathBuf::from("/auto"));
    }

    #[test]
    fn a_busy_mac_still_answers_what_needs_no_walk() {
        struct Known;
        impl Sizer for Known {
            fn measure(&self, _: &Path, _: &Cancel) -> Option<Measured> {
                Some(Measured::default())
            }
            fn known(&self, path: &Path) -> bool {
                path == Path::new("/known")
            }
        }
        let (tx, rx) = mpsc::channel();
        for path in ["/walk", "/known"] {
            tx.send(Request { path: PathBuf::from(path), cancel: Cancel::new(), generation: 1, manual: false })
                .unwrap();
        }
        let busy: Busy = Arc::new(|| true);
        let mut queue = VecDeque::new();
        assert_eq!(next_request(&rx, &mut queue, &busy, &Known).unwrap().path, Path::new("/known"));
        assert_eq!(queue.len(), 1, "the other still waits");
    }

    #[test]
    fn the_index_answers_only_while_the_disk_is_watched_and_forgets_after_a_loss() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("file"), b"12345").unwrap();
        let sizer = RealSizer(Arc::default());
        let bytes = || sizer.measure(&root, &Cancel::new()).map(|sums| sums.bytes);
        assert_eq!(bytes(), Some(5));
        assert!(!sizer.known(&root), "not watched: nothing is kept");
        sizer.0.watching.store(true, Ordering::Relaxed);
        assert_eq!(bytes(), Some(5));
        assert!(sizer.known(&root));
        let batch = |path: &Path, flags: u32| Batch {
            events: vec![Event { path: path.to_path_buf(), flags: crow_macos::EventFlags(flags), id: 9 }],
            resume: 8,
        };
        std::fs::write(root.join("file"), b"1234567").unwrap();
        sizer.0.apply(&batch(&root, 0));
        assert_eq!(bytes(), Some(7));
        sizer.0.apply(&batch(Path::new("/"), crow_macos::EventFlags::KERNEL_DROPPED.0));
        assert!(!sizer.known(&root));
        assert_eq!(sizer.0.index.lock().unwrap().last_event_id(), 8);
    }

    #[test]
    fn merged_events_keep_the_last_of_each_folder_and_flag() {
        let event = |path: &str, flags: u32, id: u64| Event {
            path: PathBuf::from(path),
            flags: crow_macos::EventFlags(flags),
            id,
        };
        let merged = merge_events(vec![event("/a", 0, 1), event("/b", 0, 2), event("/a", 1, 3), event("/a", 0, 4)]);
        assert_eq!(merged, [event("/b", 0, 2), event("/a", 1, 3), event("/a", 0, 4)]);
    }

    #[test]
    fn a_quiet_channel_saves_after_the_debounce() {
        let (tx, rx) = mpsc::channel();
        tx.send(()).unwrap();
        let started = Instant::now();
        assert!(wait_for_save(&rx, Duration::from_millis(30), Duration::from_secs(1)));
        assert!(started.elapsed() >= Duration::from_millis(25), "waited for quiet: {:?}", started.elapsed());
    }

    #[test]
    fn a_steady_stream_of_signals_saves_at_the_cap_not_never() {
        let started = Instant::now();
        let elapsed = std::cell::Cell::new(Duration::ZERO);
        let cap = Duration::from_millis(100);
        let signal_interval = Duration::from_millis(7);

        let receive = |timeout: Duration| {
            assert!(elapsed.get() < cap, "waited for another signal after the cap");
            elapsed.set(elapsed.get() + timeout.min(signal_interval));
            if timeout < signal_interval { Err(RecvTimeoutError::Timeout) } else { Ok(()) }
        };

        assert!(wait_for_save_with(receive, || started + elapsed.get(), Duration::from_millis(30), cap));
        assert_eq!(elapsed.get(), cap, "saved at the cap while signals were still arriving");
    }

    #[test]
    fn a_closed_channel_stops_the_saver() {
        let (tx, rx) = mpsc::channel::<()>();
        drop(tx);
        assert!(!wait_for_save(&rx, Duration::from_millis(30), Duration::from_secs(1)));
    }

    fn finish(scheduler: &mut Scheduler, request: &Request) -> SizeView {
        assert!(scheduler.complete(Outcome {
            path: request.path.clone(),
            generation: request.generation,
            measured: Some(Measured { bytes: 5, ..Default::default() }),
            walk: Duration::ZERO,
        }));
        scheduler.size(&request.path).expect("sized")
    }

    #[test]
    fn an_event_elsewhere_during_a_walk_leaves_it_fresh() {
        let mut scheduler = Scheduler::default();
        let cache = Cache::default();
        let requests = scheduler.observe((0, 0), &paths(&["/home/a"]), &cache);
        // Library caches, a sibling folder and the parent directory itself changed.
        scheduler.mark_stale(
            &[(PathBuf::from("/home/b/x"), false), (PathBuf::from("/home"), false), (PathBuf::from("/other"), false)],
            &cache,
        );
        assert!(!finish(&mut scheduler, &requests[0]).stale);
    }

    #[test]
    fn an_event_inside_the_walked_folder_makes_it_stale() {
        let mut scheduler = Scheduler::default();
        let cache = Cache::default();
        let requests = scheduler.observe((0, 0), &paths(&["/home/a"]), &cache);
        scheduler.mark_stale(&[(PathBuf::from("/home/a/deep/file"), false)], &cache);
        assert!(finish(&mut scheduler, &requests[0]).stale);
    }

    #[test]
    fn a_subtree_rescan_above_the_walked_folder_makes_it_stale() {
        let mut scheduler = Scheduler::default();
        let cache = Cache::default();
        let requests = scheduler.observe((0, 0), &paths(&["/home/a"]), &cache);
        scheduler.mark_stale(&[(PathBuf::from("/home"), true)], &cache);
        assert!(finish(&mut scheduler, &requests[0]).stale);
    }

    #[test]
    fn dropped_events_keep_the_sizes_and_mark_them_stale() {
        let mut scheduler = Scheduler::default();
        let mut cache = cache_with("/a", 42, false);
        scheduler.seed(&cache);
        cache.mark_all_stale();
        scheduler.mark_all_stale(&cache);
        assert_eq!(scheduler.size(Path::new("/a")), Some(SizeView { bytes: 42, stale: true, version: 0 }));
        let requests = scheduler.observe((0, 0), &paths(&["/a"]), &cache);
        assert_eq!(requests.len(), 1, "a stale size is measured again");
    }

    #[test]
    fn a_stale_size_is_not_walked_again_until_the_throttle_passes() {
        let mut scheduler = Scheduler::default();
        let cache = Cache::default();
        let requests = scheduler.observe((0, 0), &paths(&["/a"]), &cache);
        scheduler.mark_stale(&[(PathBuf::from("/a/x"), false)], &cache);
        finish(&mut scheduler, &requests[0]);
        assert!(scheduler.size(Path::new("/a")).is_some_and(|size| size.stale));
        assert!(scheduler.observe((0, 0), &paths(&["/a"]), &cache).is_empty(), "just measured: keeps showing");
        assert!(scheduler.visible_complete(), "a throttled stale size does not hold the re-sort back");
        // 31 s later a quick walk may be repeated.
        let old = Instant::now() - Duration::from_secs(31);
        scheduler.measured.insert(PathBuf::from("/a"), (old, Duration::from_millis(50)));
        assert_eq!(scheduler.observe((0, 0), &paths(&["/a"]), &cache).len(), 1);
    }

    #[test]
    fn the_throttle_grows_with_the_walk_time_and_manual_requests_bypass_it() {
        let mut scheduler = Scheduler::default();
        let cache = Cache::default();
        scheduler.observe((0, 0), &paths(&["/a"]), &cache);
        scheduler.inflight.clear();
        scheduler.sizes.insert(PathBuf::from("/a"), SizeView { bytes: 1, stale: true, version: 1 });
        // A 10 s walk 60 s ago: the throttle is 100 s.
        let at = Instant::now() - Duration::from_secs(60);
        scheduler.measured.insert(PathBuf::from("/a"), (at, Duration::from_secs(10)));
        assert!(scheduler.request(Path::new("/a"), &cache, false).is_none());
        assert!(scheduler.request(Path::new("/a"), &cache, true).is_some(), "Calculate Folder Sizes ignores it");
    }

    #[test]
    fn an_event_that_changes_no_size_state_reports_no_change() {
        let mut scheduler = Scheduler::default();
        let mut cache = cache_with("/a", 5, false);
        scheduler.seed(&cache);
        assert!(!cache.mark_stale(Path::new("/elsewhere")));
        assert!(!scheduler.mark_stale(&[(PathBuf::from("/elsewhere"), false)], &cache), "nothing visible changed");
        assert!(cache.mark_stale(Path::new("/a/x")));
        assert!(scheduler.mark_stale(&[(PathBuf::from("/a/x"), false)], &cache), "a cached size went stale");
    }
}
