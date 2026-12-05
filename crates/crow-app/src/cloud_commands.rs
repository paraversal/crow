//! Download Now, Remove Download and Keep Downloaded for iCloud items.
//!
//! These ask the system to fetch an item, drop its local copy or keep it; they
//! move no bytes Crow owns, so they do not go through `crow_fs::ops` and have no
//! Undo. The calls block, so they run on a background task. A folder's download
//! request does not recurse in the system (checked against a real iCloud Drive),
//! so Download Now on a folder asks for each placeholder file below it, and a
//! `DownloadJobs` entry counts the files still arriving for the bottom bar.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crow_fs::{CloudAction, CloudCommands, CloudItem, CloudStatus};
use gpui::{App, AppContext as _, Global};

use crate::cloud_status::CloudStatusService;

/// What the system does for the commands. Tests swap in a recorder.
pub trait CloudBackend: Send + Sync {
    /// The files at or below `root` with no local data.
    fn placeholders(&self, root: &Path) -> Vec<PathBuf>;
    /// How many of `files` still have no local data, and whether any of them is
    /// being downloaded now (checked on a sample).
    fn remaining(&self, files: &[PathBuf]) -> Remaining;
    fn start_download(&self, path: &Path) -> Result<(), String>;
    fn evict(&self, path: &Path) -> Result<(), String>;
    /// Mark or unmark Keep Downloaded and read the mark back.
    fn set_pinned(&self, path: &Path, pinned: bool) -> Result<(), String>;
}

/// What a folder download still has to fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Remaining {
    pub left: usize,
    /// Some file still without data reports `Downloading`.
    pub active: bool,
}

/// How many of the files still without data are asked about their status.
const ACTIVE_SAMPLE: usize = 50;

struct SystemBackend;

impl CloudBackend for SystemBackend {
    fn placeholders(&self, root: &Path) -> Vec<PathBuf> {
        // io-ok: runs on a background task.
        crow_fs::placeholder_files(root, &crow_fs::dataless_metadata)
    }

    fn remaining(&self, files: &[PathBuf]) -> Remaining {
        let left: Vec<&PathBuf> = files
            .iter()
            // io-ok: runs on a background task.
            .filter(|file| std::fs::symlink_metadata(file).is_ok_and(|meta| crow_fs::dataless_metadata(&meta)))
            .collect();
        let sample: Vec<PathBuf> = left.iter().take(ACTIVE_SAMPLE).map(|file| (*file).clone()).collect();
        // io-ok: runs on a background task.
        let active = crow_macos::cloud_status_batch(&sample).contains(&CloudStatus::Downloading);
        Remaining { left: left.len(), active }
    }

    fn start_download(&self, path: &Path) -> Result<(), String> {
        crow_macos::cloud_start_download(path).map_err(|error| error.to_string())
    }

    fn evict(&self, path: &Path) -> Result<(), String> {
        crow_macos::cloud_evict(path).map_err(|error| error.to_string())
    }

    fn set_pinned(&self, path: &Path, pinned: bool) -> Result<(), String> {
        crow_macos::cloud_set_pinned(path, pinned).map_err(|error| error.to_string())
    }
}

#[derive(Clone)]
struct Backend(Arc<dyn CloudBackend>);

impl Global for Backend {}

pub fn init_at(cx: &mut App) {
    cx.set_global(Backend(Arc::new(SystemBackend)));
    cx.set_global(DownloadJobs::default());
}

/// How long after a command the status is read again; the system needs about a
/// second to show `Downloading` (A0).
const FOLLOW_UP: Duration = Duration::from_millis(1200);
/// A folder download shows in the bottom bar only after this long, like the sizing line.
pub const DOWNLOAD_LINE_AFTER: Duration = Duration::from_millis(300);
/// How often a folder download counts what is left.
const JOB_POLL: Duration = Duration::from_secs(1);
/// A folder download is not judged idle before this long: the system takes about a
/// second to report `Downloading` for a file it was asked for.
const JOB_GRACE: Duration = Duration::from_secs(5);
/// Polls in a row with nothing downloading (after the grace) that end a job.
const JOB_IDLE_POLLS: u32 = 2;

/// Which commands the selection offers, from the cached statuses.
pub fn available(items: &[(PathBuf, bool)], cx: &App) -> CloudCommands {
    let Some(service) = cx.try_global::<CloudStatusService>() else { return CloudCommands::default() };
    let statuses = service.0.read(cx);
    let items: Vec<CloudItem> = items
        .iter()
        .filter_map(|(path, is_dir)| {
            Some(CloudItem { status: statuses.status(path)?, is_dir: *is_dir, pinned: statuses.pinned(path) })
        })
        .collect();
    crow_fs::cloud_commands(&items)
}

/// The folder downloads under way: one entry per Download Now on a folder.
#[derive(Default)]
pub struct DownloadJobs {
    jobs: Vec<Job>,
    next: u64,
}

impl Global for DownloadJobs {}

struct Job {
    id: u64,
    remaining: usize,
    started: Instant,
    /// Polls in a row that found files left but none downloading.
    idle_polls: u32,
}

/// The files still arriving for the bottom bar's "Downloading n items", once a
/// folder download has lasted `DOWNLOAD_LINE_AFTER`.
pub fn downloading(cx: &App) -> Option<usize> {
    let jobs = cx.try_global::<DownloadJobs>()?;
    let total: usize = jobs
        .jobs
        .iter()
        .filter(|job| crate::clock::elapsed(job.started) >= DOWNLOAD_LINE_AFTER)
        .map(|job| job.remaining)
        .sum();
    (total > 0).then_some(total)
}

/// Follow a folder download until its files are in, or no file is downloading any more
/// (refused, or iCloud has stopped): then the line goes away.
fn track_job(backend: Arc<dyn CloudBackend>, files: Vec<PathBuf>, cx: &mut App) {
    if files.is_empty() {
        return;
    }
    let now = crate::clock::now();
    let id = {
        let jobs = cx.default_global::<DownloadJobs>();
        jobs.next += 1;
        let id = jobs.next;
        jobs.jobs.push(Job { id, remaining: files.len(), started: now, idle_polls: 0 });
        id
    };
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        // The line appears after its delay even if no count changes by then.
        cx.background_executor().timer(DOWNLOAD_LINE_AFTER).await;
        cx.update(|cx| cx.refresh_windows());
        loop {
            cx.background_executor().timer(JOB_POLL).await;
            let (files, counting) = (files.clone(), backend.clone());
            let state = cx.background_spawn(async move { counting.remaining(&files) }).await;
            let finished = cx.update(|cx| {
                let jobs = cx.default_global::<DownloadJobs>();
                let Some(position) = jobs.jobs.iter().position(|job| job.id == id) else { return true };
                let job = &mut jobs.jobs[position];
                job.remaining = state.left;
                let idle = state.left > 0 && !state.active && crate::clock::elapsed(job.started) >= JOB_GRACE;
                job.idle_polls = if idle { job.idle_polls + 1 } else { 0 };
                let done = state.left == 0 || job.idle_polls >= JOB_IDLE_POLLS;
                if done {
                    jobs.jobs.remove(position);
                }
                cx.refresh_windows();
                done
            });
            if finished {
                break;
            }
        }
    })
    .detach();
}

/// Run `action` on the items that can take it. Errors go to the status line and
/// name the item. Returns the number of items it started on.
pub fn run(action: CloudAction, items: Vec<(PathBuf, bool)>, cx: &mut App) -> usize {
    let Some(backend) = cx.try_global::<Backend>().map(|backend| backend.0.clone()) else { return 0 };
    let Some(service) = cx.try_global::<CloudStatusService>().map(|service| service.0.clone()) else { return 0 };
    let targets: Vec<(PathBuf, bool)> = {
        let statuses = service.read(cx);
        items
            .into_iter()
            .filter(|(path, is_dir)| {
                let Some(status) = statuses.status(path) else { return false };
                let offered =
                    crow_fs::cloud_commands(&[CloudItem { status, is_dir: *is_dir, pinned: statuses.pinned(path) }]);
                match action {
                    CloudAction::Download => offered.download_now,
                    CloudAction::RemoveDownload => offered.remove_download,
                    CloudAction::Pin | CloudAction::Unpin => offered.keep_downloaded,
                }
            })
            .collect()
    };
    if targets.is_empty() {
        return 0;
    }
    if action == CloudAction::Download {
        let files: Vec<PathBuf> = targets
            .iter()
            .filter(|(path, is_dir)| !is_dir && service.read(cx).status(path) == Some(CloudStatus::NotDownloaded))
            .map(|(path, _)| path.clone())
            .collect();
        service.update(cx, |service, cx| service.mark_download_requested(&files, cx));
    }
    let count = targets.len();
    let paths: Vec<PathBuf> = targets.iter().map(|(path, _)| path.clone()).collect();
    let worker = backend.clone();
    let task = cx.background_spawn(async move {
        let backend = worker;
        let mut errors = Vec::new();
        let mut done: Vec<PathBuf> = Vec::new();
        let mut folder_files: Vec<PathBuf> = Vec::new();
        for (path, is_dir) in targets {
            let name =
                path.file_name().map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy()).into_owned();
            let result = match action {
                CloudAction::RemoveDownload => backend.evict(&path),
                CloudAction::Pin => backend.set_pinned(&path, true),
                CloudAction::Unpin => backend.set_pinned(&path, false),
                CloudAction::Download if is_dir => {
                    let files = backend.placeholders(&path);
                    let mut first_error = None;
                    for file in files {
                        match backend.start_download(&file) {
                            Ok(()) => folder_files.push(file),
                            Err(error) => {
                                first_error.get_or_insert(error);
                            }
                        }
                    }
                    first_error.map_or(Ok(()), Err)
                }
                CloudAction::Download => backend.start_download(&path),
            };
            match result {
                Ok(()) => done.push(path),
                Err(error) => errors.push(crow_fs::describe_failure(action, &name, &error)),
            }
        }
        (errors, done, folder_files)
    });
    cx.spawn(async move |cx| {
        let (errors, done, folder_files) = task.await;
        cx.update(|cx| {
            if let Some(first) = errors.first() {
                let text =
                    if errors.len() == 1 { first.clone() } else { format!("{first} (and {} more)", errors.len() - 1) };
                crate::operations::message(text, true, cx);
            }
            if matches!(action, CloudAction::Pin | CloudAction::Unpin) {
                service.update(cx, |service, cx| service.set_pins(&done, action == CloudAction::Pin, cx));
            }
            track_job(backend, folder_files, cx);
            refresh_after(&service, &paths, cx);
        });
        cx.background_executor().timer(FOLLOW_UP).await;
        cx.update(|cx| refresh_after(&service, &paths, cx));
    })
    .detach();
    count
}

fn refresh_after(service: &gpui::Entity<crate::cloud_status::CloudStatuses>, paths: &[PathBuf], cx: &mut App) {
    service.update(cx, |service, cx| {
        for path in paths {
            service.invalidate_under(path, cx);
        }
    });
}

/// A recorder for tests: the calls the commands made, in order.
#[cfg(test)]
pub struct Recorder {
    pub calls: std::sync::Mutex<Vec<String>>,
    pub placeholders: std::sync::Mutex<Vec<PathBuf>>,
    pub fail: std::sync::Mutex<Option<String>>,
    /// What `remaining` answers; the file count when unset.
    pub remaining: std::sync::Mutex<Option<usize>>,
    /// What `remaining` says about downloads under way; true when unset.
    pub active: std::sync::Mutex<Option<bool>>,
    /// The system's side of the pin: what the status service reads back.
    pub pins: crate::cloud_status::TestPins,
}

#[cfg(test)]
impl CloudBackend for Recorder {
    fn placeholders(&self, root: &Path) -> Vec<PathBuf> {
        self.placeholders.lock().unwrap().iter().filter(|path| path.starts_with(root)).cloned().collect()
    }

    fn remaining(&self, files: &[PathBuf]) -> Remaining {
        Remaining {
            left: self.remaining.lock().unwrap().unwrap_or(files.len()),
            active: self.active.lock().unwrap().unwrap_or(true),
        }
    }

    fn set_pinned(&self, path: &Path, pinned: bool) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("{} {}", if pinned { "pin" } else { "unpin" }, path.display()));
        let failed = self.fail.lock().unwrap().clone();
        if failed.is_none() {
            self.pins.set(path, pinned);
        }
        failed.map_or(Ok(()), Err)
    }

    fn start_download(&self, path: &Path) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("download {}", path.display()));
        self.fail.lock().unwrap().clone().map_or(Ok(()), Err)
    }

    fn evict(&self, path: &Path) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("evict {}", path.display()));
        self.fail.lock().unwrap().clone().map_or(Ok(()), Err)
    }
}

#[cfg(test)]
struct SharedRecorder(Arc<Recorder>);

#[cfg(test)]
impl CloudBackend for SharedRecorder {
    fn placeholders(&self, root: &Path) -> Vec<PathBuf> {
        self.0.placeholders(root)
    }

    fn remaining(&self, files: &[PathBuf]) -> Remaining {
        self.0.remaining(files)
    }

    fn set_pinned(&self, path: &Path, pinned: bool) -> Result<(), String> {
        self.0.set_pinned(path, pinned)
    }

    fn start_download(&self, path: &Path) -> Result<(), String> {
        self.0.start_download(path)
    }

    fn evict(&self, path: &Path) -> Result<(), String> {
        self.0.evict(path)
    }
}

#[cfg(test)]
#[derive(Clone)]
struct TestRecorder(Arc<Recorder>);

#[cfg(test)]
impl Global for TestRecorder {}

#[cfg(test)]
pub fn init_for_tests(cx: &mut App) {
    let recorder = Arc::new(Recorder {
        calls: std::sync::Mutex::new(Vec::new()),
        placeholders: std::sync::Mutex::new(Vec::new()),
        fail: std::sync::Mutex::new(None),
        remaining: std::sync::Mutex::new(None),
        active: std::sync::Mutex::new(None),
        pins: cx.global::<crate::cloud_status::TestPins>().clone(),
    });
    cx.set_global(DownloadJobs::default());
    cx.set_global(TestRecorder(recorder.clone()));
    cx.set_global(Backend(Arc::new(SharedRecorder(recorder))));
}

/// The test recorder installed by `init_for_tests`.
#[cfg(test)]
pub fn recorder(cx: &App) -> Arc<Recorder> {
    cx.global::<TestRecorder>().0.clone()
}
