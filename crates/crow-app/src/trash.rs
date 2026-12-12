//! The folders Finder's Empty Trash covers and the status line's wording.
//! The deleting itself is `crow_fs::trash`, run off the main thread.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crow_fs::trash::Report;

/// The home Trash and each mounted volume's `.Trashes/<uid>`. Reads the home's
/// metadata for the uid, so call it off the main thread.
pub fn folders(home: &Path, volumes: &[PathBuf]) -> Vec<PathBuf> {
    let mut folders = vec![home.join(".Trash")];
    // io-ok: called from the empty-trash background count and removal tasks.
    let Ok(metadata) = std::fs::metadata(home) else { return folders };
    let uid = metadata.uid();
    for volume in volumes {
        let folder = volume.join(".Trashes").join(uid.to_string());
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders
}

/// The folders the Trash view lists: the home Trash, then each mounted volume's
/// `.Trashes/<uid>` (missing ones list as empty). No disk I/O: the uid is the
/// process's, which owns the home Trash.
pub fn view_folders(cx: &gpui::App) -> (PathBuf, Vec<PathBuf>) {
    let ui = cx.global::<crate::ui::Ui>();
    let home = ui.home.join(".Trash");
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let jail = cx.try_global::<crate::operations::Operations>().and_then(|ops| ops.jail().map(Path::to_path_buf));
    let extra = ui
        .volumes
        .iter()
        .filter(|volume| volume.path != Path::new("/"))
        .map(|volume| volume.path.join(".Trashes").join(uid.to_string()))
        .collect();
    (home, in_jail(extra, jail.as_deref()))
}

/// Internal drags allow moving. Only external drags own the native operation mask.
pub fn accepts_drag(window: &gpui::Window, cx: &gpui::App) -> bool {
    !window.modifiers().alt
        && (cx.active_drag_value::<gpui::ExternalPaths>().is_none() || window.file_drop_operations().move_)
}

/// Capture the mounted Trash folders once per drag event, even for large selections.
pub fn outside_trash(cx: &gpui::App) -> impl Fn(&Path) -> bool + use<> {
    let (home, extra) = view_folders(cx);
    move |path| !path.starts_with(&home) && !extra.iter().any(|dir| path.starts_with(dir))
}

/// Count the Trash folders off the main thread and update the sidebar's full or
/// empty Trash icon when that changed.
pub fn refresh_fill(cx: &mut gpui::App) {
    use gpui::AppContext as _;
    let (home, extra) = view_folders(cx);
    let task = cx.background_spawn(async move {
        let mut folders = vec![home];
        folders.extend(extra);
        crow_fs::trash::has_items(&folders)
    });
    cx.spawn(async move |cx| {
        let full = task.await;
        cx.update(|cx| {
            let ui = cx.global_mut::<crate::ui::Ui>();
            if ui.trash_full != full {
                ui.trash_full = full;
                cx.refresh_windows();
            }
        });
    })
    .detach();
}

/// Where each item in the Trash came from, by its path in the Trash: Finder's
/// Put Back records first, then Crow's own History for items it trashed. Read
/// off the main thread when the Trash view lists or changes; rendering and Put
/// Back only look here.
#[derive(Default)]
pub struct TrashOrigins {
    by_trashed: Arc<HashMap<PathBuf, PathBuf>>,
    generation: u64,
}

impl gpui::Global for TrashOrigins {}

impl TrashOrigins {
    /// The original path (folder and name) of the item at `trashed`, if known.
    pub fn original(cx: &gpui::App, trashed: &Path) -> Option<PathBuf> {
        cx.try_global::<TrashOrigins>()?.by_trashed.get(trashed).cloned()
    }
}

/// The volume a Trash folder belongs to, which Finder's records are relative to:
/// `/` for the home Trash, `/Volumes/X` for `/Volumes/X/.Trashes/<uid>`.
pub fn volume_root(trash: &Path) -> PathBuf {
    match trash.parent() {
        Some(trashes) if trashes.file_name().is_some_and(|name| name == ".Trashes") => {
            trashes.parent().map_or_else(|| PathBuf::from("/"), Path::to_path_buf)
        }
        _ => PathBuf::from("/"),
    }
}

/// A column's header in a list: in the Trash, Date Added reads "Date Trashed".
pub fn column_title(column: &dyn crow_core::Column, in_trash: bool) -> &str {
    if in_trash && column.id() == "added" { "Date Trashed" } else { column.title() }
}

/// The Original Location column's text for a row in the Trash: the folder it came
/// from, home-relative. Only items directly in a Trash folder have one.
pub fn origin_labels(cx: &gpui::App) -> impl Fn(&crow_fs::Entry) -> Option<String> + use<> {
    let home = cx.global::<crate::ui::Ui>().home.clone();
    let origins = cx.try_global::<TrashOrigins>().map(|origins| origins.by_trashed.clone()).unwrap_or_default();
    move |entry| Some(crate::style::display_path(origins.get(&entry.path)?.parent()?, &home))
}

/// Read the Trash folders' Put Back records again, off the main thread, and fill
/// the gaps from History.
pub fn refresh_origins(cx: &mut gpui::App) {
    use gpui::AppContext as _;
    let (home, extra) = view_folders(cx);
    let mut folders = vec![home];
    folders.extend(extra);
    // Crow's own trashes, newest last so a later trash of the same name wins.
    let history: Vec<(PathBuf, PathBuf)> = cx
        .try_global::<crate::operations::Operations>()
        .map(|ops| {
            ops.log
                .iter()
                .filter(|entry| !entry.undone)
                .flat_map(|entry| entry.record.steps.iter())
                .filter_map(|step| match step {
                    crow_fs::ops::Step::Trashed { original, trashed, .. } => Some((trashed.clone(), original.clone())),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let generation = {
        let origins = cx.default_global::<TrashOrigins>();
        origins.generation += 1;
        origins.generation
    };
    let task = cx.background_spawn(async move {
        let mut by_trashed: HashMap<PathBuf, PathBuf> = history.into_iter().collect();
        for folder in &folders {
            let Ok(origins) = crow_fs::put_back::Origins::read(folder, &volume_root(folder)) else { continue };
            // io-ok: refresh_origins lists the Trash on the background executor.
            let Ok(entries) = std::fs::read_dir(folder) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name();
                if let Some(original) = name.to_str().and_then(|name| origins.get(name)) {
                    by_trashed.insert(entry.path(), original.to_path_buf());
                }
            }
        }
        by_trashed
    });
    cx.spawn(async move |cx| {
        let by_trashed = task.await;
        cx.update(|cx| {
            let origins = cx.default_global::<TrashOrigins>();
            if origins.generation == generation {
                origins.by_trashed = Arc::new(by_trashed);
                cx.refresh_windows();
            }
        });
    })
    .detach();
}

/// The folders a jailed run (the fuzzer) may touch: only ones inside its tree.
/// Production has no jail. Mounted-volume trashes would otherwise be the user's
/// real Trash during a fuzz run.
pub fn in_jail(folders: Vec<PathBuf>, jail: Option<&Path>) -> Vec<PathBuf> {
    match jail {
        Some(jail) => folders.into_iter().filter(|folder| folder.starts_with(jail)).collect(),
        None => folders,
    }
}

/// Full Disk Access, where the user lets Crow read the Trash.
pub const PRIVACY_SETTINGS_URL: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles";

/// Said instead of "already empty" when a Trash folder cannot be listed and
/// there is no Finder fallback (a jailed run).
pub fn denied_message(denied: &[PathBuf]) -> String {
    match denied.first() {
        Some(path) => {
            format!("Crow can't read the Trash {}. Allow Full Disk Access in System Settings.", quoted_name(path))
        }
        None => "Crow can't read the Trash. Allow Full Disk Access in System Settings.".to_owned(),
    }
}

/// Finder's own refusal (often a declined Automation prompt), kept readable.
pub fn finder_failure(error: &str) -> String {
    format!("Finder could not empty the Trash: {}", error.lines().next().unwrap_or("unknown error"))
}

/// What the status line says after `empty`. The second item is "this is an
/// error (red, stays)"; a partial failure is still an error.
pub fn message(report: &Report) -> (String, bool) {
    if report.is_empty() {
        return ("The Trash is already empty.".to_owned(), false);
    }
    let mut text = match report.removed {
        0 => "Could not empty the Trash".to_owned(),
        1 => "Emptied the Trash: 1 item".to_owned(),
        n => format!("Emptied the Trash: {n} items"),
    };
    if report.failed.is_empty() {
        text.push('.');
        return (text, false);
    }
    let names: Vec<String> = report.failed.iter().take(3).map(|failure| quoted_name(&failure.path)).collect();
    let more = report.failed.len().saturating_sub(names.len());
    text.push_str(&format!(
        "{} {} could not be removed: {}{}.",
        if report.removed == 0 { "." } else { ";" },
        report.failed.len(),
        names.join(", "),
        if more > 0 { format!(", and {more} more") } else { String::new() }
    ));
    (text, true)
}

fn quoted_name(path: &Path) -> String {
    let name = path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned());
    format!("“{}”", crate::style::display_text(&name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crow_fs::trash::Failure;

    #[test]
    fn an_empty_trash_says_so_without_an_error() {
        assert_eq!(message(&Report::default()), ("The Trash is already empty.".to_owned(), false));
    }

    #[test]
    fn removed_items_are_counted_in_singular_and_plural() {
        assert_eq!(
            message(&Report { removed: 1, failed: Vec::new() }),
            ("Emptied the Trash: 1 item.".to_owned(), false)
        );
        assert_eq!(
            message(&Report { removed: 12, failed: Vec::new() }),
            ("Emptied the Trash: 12 items.".to_owned(), false)
        );
    }

    #[test]
    fn failures_are_named_and_capped() {
        let failed = |name: &str| Failure { path: PathBuf::from("/tmp").join(name), error: "denied".into() };
        let report =
            Report { removed: 2, failed: vec![failed("a.txt"), failed("b.txt"), failed("c.txt"), failed("d.txt")] };
        assert_eq!(
            message(&report),
            (
                "Emptied the Trash: 2 items; 4 could not be removed: “a.txt”, “b.txt”, “c.txt”, and 1 more.".to_owned(),
                true
            )
        );
    }

    #[test]
    fn nothing_removed_is_an_error() {
        let report =
            Report { removed: 0, failed: vec![Failure { path: PathBuf::from("/tmp/x"), error: "denied".into() }] };
        assert_eq!(message(&report), ("Could not empty the Trash. 1 could not be removed: “x”.".to_owned(), true));
    }

    #[test]
    fn a_jail_keeps_only_folders_inside_it() {
        let folders = vec![PathBuf::from("/tmp/crow-tree/.Trash"), PathBuf::from("/Volumes/One/.Trashes/501")];
        assert_eq!(in_jail(folders.clone(), None), folders);
        assert_eq!(in_jail(folders, Some(Path::new("/tmp/crow-tree"))), vec![PathBuf::from("/tmp/crow-tree/.Trash")]);
    }

    #[test]
    fn folders_cover_home_and_every_volume_for_this_user() {
        let home = tempfile::Builder::new().prefix("crow-trash-home-").tempdir().expect("create home");
        let uid = std::fs::metadata(home.path()).expect("stat home").uid();
        let folders = folders(home.path(), &[PathBuf::from("/Volumes/One"), PathBuf::from("/Volumes/Two")]);
        assert_eq!(folders[0], home.path().join(".Trash"));
        assert!(folders.contains(&PathBuf::from(format!("/Volumes/One/.Trashes/{uid}"))), "{folders:?}");
        assert!(folders.contains(&PathBuf::from(format!("/Volumes/Two/.Trashes/{uid}"))), "{folders:?}");
        assert_eq!(folders.len(), 3, "no duplicates");
    }
}
