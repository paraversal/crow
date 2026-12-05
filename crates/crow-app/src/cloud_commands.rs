//! Download Now and Remove Download for iCloud items.
//!
//! These ask the system to fetch an item or drop its local copy; they move no
//! bytes Crow owns, so they do not go through `crow_fs::ops` and have no Undo.
//! The calls block, so they run on a background task. A folder's download
//! request does not recurse in the system (checked against a real iCloud Drive),
//! so Download Now on a folder asks for each placeholder file below it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crow_fs::{CloudAction, CloudCommands, CloudItem, CloudStatus};
use gpui::{App, AppContext as _, Global};

use crate::cloud_status::CloudStatusService;

/// What the system does for the two commands. Tests swap in a recorder.
pub trait CloudBackend: Send + Sync {
    /// The files at or below `root` with no local data.
    fn placeholders(&self, root: &Path) -> Vec<PathBuf>;
    fn start_download(&self, path: &Path) -> Result<(), String>;
    fn evict(&self, path: &Path) -> Result<(), String>;
}

struct SystemBackend;

impl CloudBackend for SystemBackend {
    fn placeholders(&self, root: &Path) -> Vec<PathBuf> {
        // io-ok: runs on a background task.
        crow_fs::placeholder_files(root, &crow_fs::dataless_metadata)
    }

    fn start_download(&self, path: &Path) -> Result<(), String> {
        crow_macos::cloud_start_download(path).map_err(|error| error.to_string())
    }

    fn evict(&self, path: &Path) -> Result<(), String> {
        crow_macos::cloud_evict(path).map_err(|error| error.to_string())
    }
}

#[derive(Clone)]
struct Backend(Arc<dyn CloudBackend>);

impl Global for Backend {}

pub fn init_at(cx: &mut App) {
    cx.set_global(Backend(Arc::new(SystemBackend)));
}

/// How long after a command the status is read again; the system needs about a
/// second to show `Downloading` (A0).
const FOLLOW_UP: Duration = Duration::from_millis(1200);

/// Which commands the selection offers, from the cached statuses.
pub fn available(items: &[(PathBuf, bool)], cx: &App) -> CloudCommands {
    let Some(service) = cx.try_global::<CloudStatusService>() else { return CloudCommands::default() };
    let statuses = service.0.read(cx);
    let items: Vec<CloudItem> = items
        .iter()
        .filter_map(|(path, is_dir)| Some(CloudItem { status: statuses.status(path)?, is_dir: *is_dir }))
        .collect();
    crow_fs::cloud_commands(&items)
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
                let offered = crow_fs::cloud_commands(&[CloudItem { status, is_dir: *is_dir }]);
                match action {
                    CloudAction::Download => offered.download_now,
                    CloudAction::RemoveDownload => offered.remove_download,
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
    let task = cx.background_spawn(async move {
        let mut errors = Vec::new();
        for (path, is_dir) in targets {
            let name =
                path.file_name().map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy()).into_owned();
            let result = match action {
                CloudAction::RemoveDownload => backend.evict(&path),
                CloudAction::Download if is_dir => {
                    backend.placeholders(&path).iter().try_for_each(|file| backend.start_download(file))
                }
                CloudAction::Download => backend.start_download(&path),
            };
            if let Err(error) = result {
                errors.push(crow_fs::describe_failure(action, &name, &error));
            }
        }
        errors
    });
    cx.spawn(async move |cx| {
        let errors = task.await;
        cx.update(|cx| {
            if let Some(first) = errors.first() {
                let text =
                    if errors.len() == 1 { first.clone() } else { format!("{first} (and {} more)", errors.len() - 1) };
                crate::operations::message(text, true, cx);
            }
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
}

#[cfg(test)]
impl CloudBackend for Recorder {
    fn placeholders(&self, root: &Path) -> Vec<PathBuf> {
        self.placeholders.lock().unwrap().iter().filter(|path| path.starts_with(root)).cloned().collect()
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
    });
    cx.set_global(TestRecorder(recorder.clone()));
    cx.set_global(Backend(Arc::new(SharedRecorder(recorder))));
}

/// The test recorder installed by `init_for_tests`.
#[cfg(test)]
pub fn recorder(cx: &App) -> Arc<Recorder> {
    cx.global::<TestRecorder>().0.clone()
}
