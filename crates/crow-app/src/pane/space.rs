//! The Space view: what takes the room in a folder or on a volume.
//!
//! It is a temporary look at the pane's List listing, never a remembered view: it is not a
//! `ViewMode`, `views.toml` never hears of it, and Esc (or choosing any other view) returns to
//! the folder's own view. The rows are drawn from a [`crow_fs::space`] scan instead of the
//! listing's own columns, but selection, the cursor, Open, Trash, the context menu and Back all
//! still belong to the pane's listing, so every command works on the selected row as it does in
//! any other view. Drilling into a folder is the pane's own `navigate`; leaving the scanned
//! root (sidebar, Go to, the path bar above it) ends Space.
//!
//! Until the scan finishes the rows are the root's folders in name order, with the size each
//! has so far; when it finishes they are sorted by size once.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use crow_core::ViewMode;
use crow_core::motion::Look;
use crow_fs::human_size;
use crow_fs::sizes::Cancel;
use crow_fs::space::{LeafKind, Node, Progress, SpaceTree};
use crow_macos::FsEvents;
use futures::StreamExt;
use futures::channel::mpsc::unbounded;
use gpui::{
    AnyElement, App, ClickEvent, Context, Global, IntoElement, MouseButton, MouseDownEvent, Role, SharedString,
    UniformListScrollHandle, Window, div, prelude::*, px, uniform_list,
};

use super::{LIST_SIDE_INSET, Pane, ROW_HEIGHT, row_icon};
use crate::folder_sizes::SizeService;
use crate::style::{active_selection, color, color_alpha, display_text, inactive_selection};
use crate::ui::Ui;

/// Height of the header (what the folder holds) and of the footer line (the scan, or what could
/// not be read). Both are fixed so numbers arriving never move the rows.
const HEADER_HEIGHT: f32 = 44.0;
const FOOTER_HEIGHT: f32 = 28.0;
/// The bar column's width, and the window width below which it is dropped.
const BAR_WIDTH: f32 = 180.0;
const BAR_MIN_PANE: f32 = 520.0;
const SIZE_WIDTH: f32 = 76.0;
const PERCENT_WIDTH: f32 = 44.0;

static NEXT_RUN: AtomicU64 = AtomicU64::new(1);

/// Finished scans, kept while Crow runs. Each has a watcher that marks it out of date at the
/// first change under its root.
#[derive(Default)]
pub(crate) struct SpaceStore(HashMap<PathBuf, Stored>);

impl Global for SpaceStore {}

struct Stored {
    ready: Ready,
    _watch: Option<FsEvents>,
}

#[derive(Clone)]
struct Ready {
    tree: Arc<SpaceTree>,
    stale: Arc<AtomicBool>,
    /// (capacity, free) when the root is a volume.
    volume: Option<(u64, u64)>,
}

enum Phase {
    Scanning(Progress),
    Ready(Ready),
    /// Cancelled, or the root itself could not be read.
    Stopped,
}

impl Drop for SpaceSession {
    /// However a session ends (Esc, a view change, a closed tab), the walk behind it stops.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(super) struct SpaceSession {
    root: PathBuf,
    /// The view to go back to when the folder has no view of its own to apply.
    prev_mode: ViewMode,
    phase: Phase,
    cancel: Cancel,
    run: u64,
    start_event: u64,
    /// Items the user trashed from the view: hidden (and left out of the totals) while the
    /// listing no longer has them, shown again by an Undo.
    trashed: HashSet<PathBuf>,
    /// The root's (capacity, free) while the scan runs, for its progress ring.
    volume: Option<(u64, u64)>,
    scroll: UniformListScrollHandle,
}

enum Msg {
    Progress(Progress),
    /// (capacity, free) when the root is a volume, sent first so the scan can show a total.
    Volume(Option<(u64, u64)>),
    Done(Option<Box<SpaceTree>>, Option<(u64, u64)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowKind {
    Folder,
    File,
    Package,
    Symlink,
    /// "n smaller files": the files a folder's top list left out.
    Smaller,
    /// What a volume holds beyond the scanned files (system, snapshots, purgeable space).
    Other,
}

impl RowKind {
    fn selectable(self) -> bool {
        !matches!(self, RowKind::Smaller | RowKind::Other)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SpaceRow {
    pub path: PathBuf,
    pub name: String,
    pub kind: RowKind,
    pub alloc: u64,
    pub cloud: u64,
}

impl SpaceRow {
    /// What the row weighs for ordering and bars: what is on disk and what is in iCloud.
    fn weight(&self) -> u64 {
        self.alloc + self.cloud
    }
}

/// The rows of `node` in the order Space shows them: by size, "smaller files" and "Other" last.
pub(crate) fn node_rows(dir: &Path, node: &Node) -> Vec<SpaceRow> {
    let mut rows: Vec<SpaceRow> = node
        .children
        .iter()
        .map(|child| SpaceRow {
            path: dir.join(&child.name),
            name: child.name.to_string_lossy().into_owned(),
            kind: RowKind::Folder,
            alloc: child.totals.alloc,
            cloud: child.totals.cloud,
        })
        .chain(node.files.iter().map(|leaf| SpaceRow {
            path: dir.join(&leaf.name),
            name: leaf.name.to_string_lossy().into_owned(),
            kind: match leaf.kind {
                LeafKind::File => RowKind::File,
                LeafKind::Symlink => RowKind::Symlink,
                LeafKind::Package => RowKind::Package,
            },
            alloc: leaf.alloc,
            cloud: leaf.cloud,
        }))
        .collect();
    rows.sort_by(|a, b| b.weight().cmp(&a.weight()).then_with(|| a.name.cmp(&b.name)));
    if node.rest.count > 0 {
        rows.push(SpaceRow {
            path: dir.to_path_buf(),
            name: if node.rest.count == 1 {
                "1 smaller file".into()
            } else {
                format!("{} smaller files", node.rest.count)
            },
            kind: RowKind::Smaller,
            alloc: node.rest.alloc,
            cloud: node.rest.cloud,
        });
    }
    rows
}

/// The root's folders while the scan runs: name order, so nothing moves as numbers arrive.
/// (One sort by size happens when it finishes.)
fn scanning_rows(dir: &Path, progress: &Progress) -> Vec<SpaceRow> {
    let mut children: Vec<_> = progress.children.iter().collect();
    children.sort_by(|a, b| crow_fs::natural_cmp(&a.name.to_string_lossy(), &b.name.to_string_lossy()));
    children
        .into_iter()
        .map(|child| SpaceRow {
            path: dir.join(&child.name),
            name: child.name.to_string_lossy().into_owned(),
            kind: RowKind::Folder,
            alloc: child.alloc,
            cloud: child.cloud,
        })
        .collect()
}

fn prune_store(cx: &mut App) {
    if cx.try_global::<SpaceStore>().is_some() {
        cx.global_mut::<SpaceStore>().0.retain(|_, stored| Arc::strong_count(&stored.ready.tree) > 1);
    }
}

/// A closed tab or window: its scan stops walking and its kept result goes at once (unless
/// another pane shows it).
pub(super) fn free_on_release(cx: &mut Context<Pane>) {
    cx.on_release(|pane, cx| {
        drop(pane.space.take());
        prune_store(cx);
    })
    .detach();
}

fn volume_of(root: &Path) -> Option<(u64, u64)> {
    crow_macos::volumes().into_iter().find(|volume| volume.path == root).map(|v| (v.total_bytes, v.free_bytes))
}

fn percent_text(part: u64, whole: u64) -> String {
    if whole == 0 || part == 0 {
        return String::new();
    }
    let percent = part as f64 * 100.0 / whole as f64;
    if percent < 1.0 { "<1%".to_owned() } else { format!("{:.0}%", percent) }
}

/// "18%" reads as "18 percent"; "<1%" as "less than 1 percent".
fn spoken_percent(text: &str) -> String {
    match text.strip_prefix('<') {
        Some(rest) => format!("less than {} percent", rest.trim_end_matches('%')),
        None => format!("{} percent", text.trim_end_matches('%')),
    }
}

impl Pane {
    pub fn space_active(&self) -> bool {
        self.space.is_some()
    }

    /// Show the Space view for `dir`: the folder itself, or a volume. Goes there first when the
    /// pane is somewhere else; a scan the app already holds is shown at once.
    pub fn show_space(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if self.location().as_folder().is_none() {
            return;
        }
        let prev_mode = self.space.as_ref().map_or(self.mode, |session| session.prev_mode);
        if let Some(old) = self.space.take() {
            old.cancel.cancel();
            drop(old);
            Self::prune_space_store(cx);
        }
        if self.dir() != dir {
            self.navigate(dir.clone(), cx);
        }
        self.apply_mode(ViewMode::List, cx);
        let stored =
            cx.try_global::<SpaceStore>().and_then(|store| store.0.get(&dir)).map(|stored| stored.ready.clone());
        self.space = Some(SpaceSession {
            root: dir,
            prev_mode,
            phase: stored.clone().map_or(Phase::Scanning(Progress::default()), Phase::Ready),
            cancel: Cancel::new(),
            run: 0,
            start_event: 0,
            trashed: HashSet::new(),
            volume: None,
            scroll: UniformListScrollHandle::new(),
        });
        self.sync_hidden(cx);
        if stored.is_none() {
            self.start_space_scan(cx);
        }
        cx.notify();
    }

    /// ⌘5: Space for the folder shown.
    pub fn show_space_here(&mut self, cx: &mut Context<Self>) {
        let dir = self.current_dir(cx);
        self.show_space(dir, cx);
    }

    /// Show Space Used: the selected folder, or the folder shown.
    pub fn show_space_used(&mut self, cx: &mut Context<Self>) {
        let target = match self.selected_entries(cx).as_slice() {
            [(path, true)] if !crow_fs::is_package_path(path) => path.clone(),
            _ => self.current_dir(cx),
        };
        self.show_space(target, cx);
    }

    /// Esc, or any other view: back to the folder's own view. False when Space was not on.
    pub fn exit_space(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(session) = self.space.take() else { return false };
        session.cancel.cancel();
        let prev_mode = session.prev_mode;
        drop(session);
        Self::prune_space_store(cx);
        self.sync_hidden(cx);
        self.restore_view_after_space(prev_mode, cx);
        cx.notify();
        true
    }

    fn restore_view_after_space(&mut self, prev_mode: ViewMode, cx: &mut Context<Self>) {
        if cx.global::<Ui>().settings.view_per_folder {
            self.applied_view = None;
            self.apply_view(cx);
        } else {
            self.apply_mode(prev_mode, cx);
        }
    }

    /// The pane is about to show `dir`: Space ends when that is outside the scanned root. Going
    /// into a folder below it (or back out to a folder above, still inside) keeps Space on.
    pub(super) fn space_entering(&mut self, dir: &Path, cx: &mut Context<Self>) {
        let outside = self.space.as_ref().is_some_and(|session| !dir.starts_with(&session.root));
        if outside && let Some(session) = self.space.take() {
            session.cancel.cancel();
            let prev_mode = session.prev_mode;
            drop(session);
            Self::prune_space_store(cx);
            self.sync_hidden(cx);
            // The folder being entered applies its own view; a window that keeps one view for
            // every folder gets the one it had.
            self.applied_view = None;
            if !cx.global::<Ui>().settings.view_per_folder {
                self.apply_mode(prev_mode, cx);
            }
        }
    }

    /// Stop a running scan; the view stays, saying so, with Rescan.
    /// False when no scan was running.
    pub fn cancel_space_scan(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(session) = self.space.as_mut()
            && matches!(session.phase, Phase::Scanning(_))
        {
            session.cancel.cancel();
            session.run = 0;
            session.phase = Phase::Stopped;
            cx.notify();
            return true;
        }
        false
    }

    /// What the bottom bar's indicator shows while a scan runs: the words, and how far along it
    /// is when that is known (a volume root knows how many bytes it will find).
    pub fn space_scan_activity(&self) -> Option<(String, Option<f32>)> {
        let session = self.space.as_ref()?;
        let Phase::Scanning(progress) = &session.phase else { return None };
        let name = session.root.file_name().map_or_else(|| "/".to_owned(), |n| n.to_string_lossy().into_owned());
        match session.volume {
            Some((total, free)) if total > free => {
                let fraction = (progress.alloc as f32 / (total - free) as f32).clamp(0.0, 0.99);
                Some((format!("Scanning {name} · {:.0}%", fraction * 100.0), Some(fraction)))
            }
            _ => Some((format!("Scanning {name} · {} items", crate::bottom_bar::grouped(progress.items)), None)),
        }
    }

    /// Forget the kept scan of `root` (its watcher goes with it). A pane that still shows it
    /// keeps its own copy until it leaves Space.
    fn drop_stored_space(&mut self, root: &Path, cx: &mut Context<Self>) {
        if cx.try_global::<SpaceStore>().is_some() {
            cx.global_mut::<SpaceStore>().0.remove(root);
        }
    }

    /// Drop every kept scan that no pane shows any more (a closed tab or window, or Space left).
    fn prune_space_store(cx: &mut App) {
        prune_store(cx);
    }

    /// The running scan's cancel flag, to see that a closed tab ends the walk.
    #[cfg(test)]
    pub fn space_cancel_for_test(&self) -> Option<Cancel> {
        self.space.as_ref().map(|session| session.cancel.clone())
    }

    /// Show a scan in progress that no task feeds: `alloc` bytes found, `volume` (capacity, free).
    #[cfg(test)]
    pub fn hold_space_scanning_for_test(&mut self, alloc: u64, volume: Option<(u64, u64)>, cx: &mut Context<Self>) {
        if let Some(session) = self.space.as_mut() {
            session.run = 0;
            session.volume = volume;
            session.phase = Phase::Scanning(Progress { alloc, items: 1234, ..Progress::default() });
        }
        cx.notify();
    }

    /// How many finished scans the app keeps.
    #[cfg(test)]
    pub fn kept_space_scans(cx: &gpui::App) -> usize {
        cx.try_global::<SpaceStore>().map_or(0, |store| store.0.len())
    }

    /// Mark the scan out of date, as the first change under its root does.
    #[cfg(test)]
    pub fn mark_space_stale_for_test(&mut self, cx: &mut Context<Self>) {
        if let Some(Phase::Ready(ready)) = self.space.as_ref().map(|session| &session.phase) {
            ready.stale.store(true, Ordering::Relaxed);
        }
        cx.notify();
    }

    /// Scan the root again, dropping what was kept for it.
    pub fn rescan_space(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.space.as_mut() else { return };
        session.cancel.cancel();
        session.trashed.clear();
        let root = session.root.clone();
        if cx.try_global::<SpaceStore>().is_some() {
            cx.global_mut::<SpaceStore>().0.remove(&root);
        }
        if let Some(session) = self.space.as_mut() {
            session.phase = Phase::Scanning(Progress::default());
        }
        self.start_space_scan(cx);
        cx.notify();
    }

    fn start_space_scan(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.space.as_mut() else { return };
        let run = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
        let cancel = Cancel::new();
        session.cancel.cancel();
        session.cancel = cancel.clone();
        session.run = run;
        session.start_event = crow_macos::current_event_id();
        let root = session.root.clone();
        let (tx, mut rx) = unbounded::<Msg>();
        cx.background_spawn(async move {
            let progress = tx.clone();
            let _ = tx.unbounded_send(Msg::Volume(volume_of(&root)));
            let tree = crow_fs::space::scan(&root, &cancel, &mut |snapshot| {
                let _ = progress.unbounded_send(Msg::Progress(snapshot.clone()));
            });
            let volume = tree.as_ref().and_then(|_| volume_of(&root));
            let _ = tx.unbounded_send(Msg::Done(tree.map(Box::new), volume));
        })
        .detach();
        cx.spawn(async move |this, cx| {
            while let Some(msg) = rx.next().await {
                if this.update(cx, |pane, cx| pane.space_message(run, msg, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn space_message(&mut self, run: u64, msg: Msg, cx: &mut Context<Self>) {
        let Some(session) = self.space.as_mut().filter(|session| session.run == run) else { return };
        match msg {
            Msg::Progress(progress) => {
                if matches!(session.phase, Phase::Scanning(_)) {
                    session.phase = Phase::Scanning(progress);
                }
            }
            Msg::Volume(volume) => session.volume = volume,
            Msg::Done(None, _) => session.phase = Phase::Stopped,
            Msg::Done(Some(tree), volume) => {
                let start_event = session.start_event;
                let root = session.root.clone();
                let tree = Arc::new(*tree);
                let stale = Arc::new(AtomicBool::new(false));
                let ready = Ready { tree: tree.clone(), stale: stale.clone(), volume };
                session.phase = Phase::Ready(ready.clone());
                let watch = self.watch_space_root(&root, stale, cx);
                if cx.try_global::<SpaceStore>().is_none() {
                    cx.set_global(SpaceStore::default());
                }
                cx.global_mut::<SpaceStore>().0.insert(root, Stored { ready, _watch: watch });
                if let Some(service) = cx.try_global::<SizeService>().cloned() {
                    service.0.update(cx, |sizes, cx| sizes.feed_space(&tree, start_event, cx));
                }
            }
        }
        cx.notify();
    }

    /// An FSEvents stream under the scanned root: the first change marks the scan out of date.
    /// Crow's own cache and config writes do not count.
    fn watch_space_root(&self, root: &Path, stale: Arc<AtomicBool>, cx: &mut Context<Self>) -> Option<FsEvents> {
        // A real stream wakes the test scheduler from another thread; tests mark a scan stale by hand.
        if cfg!(test) {
            return None;
        }
        let stored_root = root.to_path_buf();
        let (tx, mut rx) = unbounded::<()>();
        let own = [crow_core::cache_dir(), crow_core::state_dir(), crow_core::config_dir()];
        let home = cx.global::<Ui>().home.clone();
        let watch = crow_macos::watch_under(
            root.to_str()?,
            crow_macos::current_event_id(),
            Duration::from_secs(1),
            move |events| {
                let changed = events.iter().any(|event| {
                    !event.flags.history_done() && !crow_fs::space::is_quiet_change(&event.path, &home, &own)
                });
                if changed && !stale.swap(true, Ordering::Relaxed) {
                    let _ = tx.unbounded_send(());
                }
            },
        )?;
        cx.spawn(async move |this, cx| {
            if rx.next().await.is_some() {
                // An out-of-date result is not worth keeping for the next visit.
                let _ = this.update(cx, |pane, cx| {
                    pane.drop_stored_space(&stored_root, cx);
                    cx.notify();
                });
            }
        })
        .detach();
        Some(watch)
    }

    /// Remember what a Trash or Delete is about to take out, so its rows go and the totals drop.
    pub(super) fn space_note_removed(&mut self, paths: &[PathBuf]) {
        if let Some(session) = self.space.as_mut() {
            session.trashed.extend(paths.iter().cloned());
        }
    }

    /// The rows of the folder shown, without the ones the user trashed.
    pub(crate) fn space_rows(&self, cx: &gpui::App) -> Vec<SpaceRow> {
        let mut rows = self.space_rows_all(cx);
        if let Some(session) = self.space.as_ref().filter(|session| !session.trashed.is_empty()) {
            let folder = self.folders[0].read(cx);
            if !folder.is_loading() {
                let entries = folder.entries();
                rows.retain(|row| {
                    !(row.kind.selectable()
                        && session.trashed.contains(&row.path)
                        && !entries.iter().any(|entry| entry.path == row.path))
                });
            }
        }
        rows
    }

    /// What the trashed rows weighed: the header takes it off the folder's total.
    fn space_removed(&self, cx: &gpui::App) -> (u64, u64) {
        let kept = self.space_rows(cx);
        self.space_rows_all(cx)
            .iter()
            .filter(|row| row.kind.selectable() && !kept.iter().any(|k| k.path == row.path && k.kind == row.kind))
            .fold((0, 0), |(alloc, cloud), row| (alloc + row.alloc, cloud + row.cloud))
    }

    fn space_rows_all(&self, cx: &gpui::App) -> Vec<SpaceRow> {
        let Some(session) = &self.space else { return Vec::new() };
        let dir = self.current_dir(cx);
        match &session.phase {
            Phase::Scanning(progress) if dir == session.root => scanning_rows(&dir, progress),
            Phase::Ready(ready) => {
                let Some(node) = ready.tree.node(&dir) else { return Vec::new() };
                let mut rows = node_rows(&dir, node);
                if dir == session.root
                    && let Some((total, free)) = ready.volume
                {
                    let other = total.saturating_sub(free).saturating_sub(ready.tree.root.totals.alloc);
                    if other > 0 {
                        rows.push(SpaceRow {
                            path: dir.clone(),
                            name: "Other".into(),
                            kind: RowKind::Other,
                            alloc: other,
                            cloud: 0,
                        });
                    }
                }
                rows
            }
            _ => Vec::new(),
        }
    }

    /// Up and Down in Space follow the rows' size order, not the listing's name order.
    pub(super) fn space_step(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        if self.space.is_none() {
            return false;
        }
        let rows = self.space_rows(cx);
        let folder = self.folders[0].clone();
        let cursor = folder.read(cx).cursor_entry().map(|entry| entry.path.clone());
        let reachable: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.kind.selectable() && folder.read(cx).row_of_path(&row.path).is_some())
            .map(|(ix, _)| ix)
            .collect();
        let current = cursor.and_then(|path| reachable.iter().position(|&ix| rows[ix].path == path));
        let next = match (current, delta.signum()) {
            (Some(at), 1) => (at + 1).min(reachable.len().saturating_sub(1)),
            (Some(at), _) => at.saturating_sub(1),
            (None, 1) => 0,
            (None, _) => reachable.len().saturating_sub(1),
        };
        let Some(&row_ix) = reachable.get(next) else { return true };
        let path = rows[row_ix].path.clone();
        if let Some(session) = &self.space {
            session.scroll.scroll_to_item(row_ix, gpui::ScrollStrategy::Nearest);
        }
        folder.update(cx, |folder, cx| {
            if let Some(ix) = folder.row_of_path(&path) {
                folder.select_only(ix, cx);
            }
        });
        true
    }

    fn space_press(&mut self, path: PathBuf, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ix = self.folders[0].read(cx).row_of_path(&path);
        if let Some(ix) = ix {
            self.press(0, ix, event, window, cx);
        }
    }

    fn space_context(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let ix = self.folders[0].read(cx).row_of_path(&path);
        self.context_press(0, ix, window, cx);
    }

    pub(super) fn render_space(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.global::<Ui>().theme.clone();
        let rows = self.space_rows(cx);
        let count = rows.len();
        let dir = self.current_dir(cx);
        let title: SharedString = match dir.file_name() {
            Some(name) => display_text(&name.to_string_lossy()).into_owned().into(),
            None => "/".into(),
        };
        let removed = self.space_removed(cx);
        let session = self.space.as_ref().expect("render_space runs with a session");
        let scroll = session.scroll.clone();
        let stale = matches!(&session.phase, Phase::Ready(ready) if ready.stale.load(Ordering::Relaxed));
        let (summary, footer) = match &session.phase {
            Phase::Scanning(progress) => (format!("Scanning… {} so far", human_size(progress.alloc)), None::<String>),
            Phase::Stopped => ("Scan stopped".to_owned(), None),
            Phase::Ready(ready) => {
                let node = ready.tree.node(&dir);
                let mut totals = node.map(|node| node.totals.clone()).unwrap_or_default();
                totals.alloc = totals.alloc.saturating_sub(removed.0);
                totals.cloud = totals.cloud.saturating_sub(removed.1);
                let mut parts = vec![format!("{} on disk", human_size(totals.alloc))];
                if totals.cloud > 0 {
                    parts.push(format!("{} in iCloud", human_size(totals.cloud)));
                }
                if totals.logical > 0 && totals.logical.abs_diff(totals.alloc) * 50 > totals.alloc.max(1) {
                    parts.push(format!("{} of files", human_size(totals.logical)));
                }
                if dir == session.root
                    && let Some((total, free)) = ready.volume
                {
                    parts.push(format!("{} free of {}", human_size(free), human_size(total)));
                }
                let mut notes = Vec::new();
                if ready.tree.root.totals.unreadable > 0 {
                    let n = ready.tree.root.totals.unreadable;
                    notes.push(if n == 1 {
                        "1 folder could not be read".to_owned()
                    } else {
                        format!("{n} folders could not be read")
                    });
                }
                if !ready.tree.skipped.is_empty() {
                    let n = ready
                        .tree
                        .skipped
                        .iter()
                        .filter(|skipped| skipped.reason == crow_fs::space::SkipReason::OtherVolume)
                        .count();
                    if n > 0 {
                        notes.push(if n == 1 {
                            "1 other volume not included".to_owned()
                        } else {
                            format!("{n} other volumes not included")
                        });
                    }
                }
                (parts.join(" · "), (!notes.is_empty()).then(|| notes.join(" · ")))
            }
        };
        let unreadable = matches!(&session.phase, Phase::Ready(ready) if ready.tree.root.totals.unreadable > 0);
        let scanning = match &session.phase {
            Phase::Scanning(progress) => Some(progress.folders),
            _ => None,
        };
        let stopped = matches!(session.phase, Phase::Stopped);
        let whole: u64 = rows.iter().filter(|row| row.kind != RowKind::Other).map(SpaceRow::weight).sum();
        let whole = match &session.phase {
            Phase::Ready(ready) => {
                ready.volume.map_or(whole, |(total, _)| if dir == session.root { total } else { whole })
            }
            _ => whole,
        };
        let fg = color(theme.role("fg"));
        let muted = color(theme.role("fg-muted"));
        let button = |id: &'static str, label: &'static str, aria: String| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .role(Role::Button)
                .aria_label(aria)
                .h(px(20.))
                .px(px(8.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .text_color(fg)
                .bg(color(theme.role("surface-raised")))
                .hover({
                    let hover = color_alpha(theme.role("fg"), 0x14);
                    move |style| style.bg(hover)
                })
                .child(label)
        };
        let header = div()
            .id("space-header")
            .debug_selector(|| "space-header".into())
            .role(Role::Group)
            .aria_label(format!("Space used, {title}, {summary}{}", if stale { ", out of date" } else { "" }))
            .h(px(HEADER_HEIGHT))
            .flex_none()
            .mx(px(LIST_SIDE_INSET))
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().text_color(fg).truncate().child(title.clone()))
                    .child(div().text_color(muted).truncate().child(summary.clone())),
            )
            .when(stale, |header| {
                header.child(div().text_color(muted).child("Out of date")).child(
                    button("space-rescan", "Rescan", format!("Rescan {title}"))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.rescan_space(cx))),
                )
            })
            .when(stopped, |header| {
                header.child(
                    button("space-rescan", "Rescan", format!("Rescan {title}"))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.rescan_space(cx))),
                )
            });
        let footer_line = div()
            .id("space-footer")
            .debug_selector(|| "space-footer".into())
            .h(px(FOOTER_HEIGHT))
            .flex_none()
            .mx(px(LIST_SIDE_INSET))
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(8.))
            .text_color(muted)
            .when_some(footer, |line, text| {
                line.child(div().flex_1().truncate().child(text)).when(unreadable, |line| {
                    line.child(
                        button("space-privacy", "Open Privacy Settings", "Open Privacy Settings".to_owned())
                            .on_click(|_, _, cx| cx.open_url(crate::trash::PRIVACY_SETTINGS_URL)),
                    )
                })
            });
        let empty = (count == 0).then(|| {
            let text = match scanning {
                Some(_) => "Scanning…",
                None if stopped => "The scan was stopped",
                None => "Nothing here",
            };
            div().flex_1().flex().items_center().justify_center().text_color(muted).child(text)
        });
        let list = (count > 0).then(|| {
            let total = whole;
            uniform_list(
                "space-rows",
                count,
                cx.processor(move |this, range: Range<usize>, window, cx| {
                    this.render_space_rows(range, total, window, cx)
                }),
            )
            .track_scroll(&scroll)
            .pt(px(super::LIST_TOP_INSET))
            .flex_1()
        });
        let _ = window;
        div()
            .id("space")
            .debug_selector(|| "space".into())
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .children(empty)
            .children(list)
            .child(footer_line)
            .into_any_element()
    }

    fn render_space_rows(
        &mut self,
        range: Range<usize>,
        whole: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.global::<Ui>().theme.clone();
        let rows = self.space_rows(cx);
        let total = rows.len();
        let dir_name = self
            .dir()
            .file_name()
            .map_or_else(|| "the disk".to_owned(), |name| display_text(&name.to_string_lossy()).into_owned());
        let active = self.focus.is_focused(window);
        let selection_bg = if active { active_selection(&theme) } else { inactive_selection(&theme) };
        let wide = f32::from(self.content_width) >= BAR_MIN_PANE;
        let icons = self.icon_resolver(0, cx);
        let folder = self.folders[0].read(cx);
        let cursor = folder.cursor_entry().map(|entry| entry.path.clone());
        let fg = color(theme.role("fg"));
        let muted = color(theme.role("fg-muted"));
        let stripe = color_alpha(theme.role("surface"), 0x70);
        let track = color_alpha(theme.role("fg"), 0x14);
        let solid = color_alpha(theme.role("fg-muted"), 0xb0);
        let light = color_alpha(theme.role("fg-muted"), 0x48);
        let mut out = Vec::with_capacity(range.len());
        for ix in range {
            let Some(row) = rows.get(ix).cloned() else { continue };
            let selected = row.kind.selectable() && folder.is_selected(&row.path);
            let entry =
                row.kind.selectable().then(|| folder.row_of_path(&row.path).and_then(|at| folder.row(at))).flatten();
            let share = |part: u64| if whole == 0 { 0.0 } else { (part as f32 / whole as f32).clamp(0.0, 1.0) };
            let solid_w = if row.alloc > 0 { (BAR_WIDTH * share(row.alloc)).max(2.0) } else { 0.0 };
            let light_w = if row.cloud > 0 { (BAR_WIDTH * share(row.cloud)).max(2.0) } else { 0.0 };
            let percent = percent_text(row.alloc, whole);
            let mut spoken = format!("{}, {}", display_text(&row.name), human_size(row.alloc));
            if row.cloud > 0 {
                spoken.push_str(&format!(", {} in iCloud", human_size(row.cloud)));
            }
            if !percent.is_empty() {
                spoken.push_str(&format!(", {} of {dir_name}", spoken_percent(&percent)));
            }
            let icon = match (&entry, row.kind) {
                (Some((entry, _)), _) => row_icon(entry, Look::default(), &theme, 1.0, None, &icons),
                (None, RowKind::Folder) => div().size(px(16.)).flex_none().child(crate::icons::glyph(
                    crate::icons::Glyph::Folder,
                    16.,
                    "fg-muted",
                    &theme,
                )),
                (None, _) => div().size(px(16.)).flex_none(),
            };
            let path = row.path.clone();
            let context_path = row.path.clone();
            let selectable = row.kind.selectable();
            let element = div()
                .id(("space-row", ix))
                .debug_selector({
                    let name = row.name.clone();
                    move || format!("space-row-{name}")
                })
                .role(Role::ListBoxOption)
                .aria_label(spoken)
                .aria_position_in_set(ix + 1)
                .aria_size_of_set(total)
                .aria_selected(selected)
                .when(cursor.as_deref() == Some(row.path.as_path()) && selectable, |row| row.aria_active_descendant())
                .h(px(ROW_HEIGHT))
                .w_full()
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(8.))
                .when(ix % 2 == 1 && !selected, |element| element.bg(stripe).rounded_md())
                .when(selected, |element| element.bg(selection_bg).rounded_md())
                .when(selectable, |element| {
                    element
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                this.space_press(path.clone(), event, window, cx)
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                this.space_context(context_path.clone(), window, cx)
                            }),
                        )
                        .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                            if event.click_count() == 2 {
                                this.open_selected(cx);
                            }
                        }))
                })
                .child(icon)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(if selectable { fg } else { muted })
                        .child(display_text(&row.name).into_owned()),
                )
                .when(wide, |element| {
                    element.child(
                        div()
                            .w(px(BAR_WIDTH))
                            .h(px(6.))
                            .flex_none()
                            .flex()
                            .rounded(px(3.))
                            .overflow_hidden()
                            .bg(track)
                            .child(div().w(px(solid_w)).h_full().bg(solid))
                            .child(div().w(px(light_w)).h_full().bg(light)),
                    )
                })
                .child(
                    div()
                        .w(px(SIZE_WIDTH))
                        .flex_none()
                        .flex()
                        .justify_end()
                        .text_color(fg)
                        .child(human_size(row.alloc)),
                )
                .child(div().w(px(PERCENT_WIDTH)).flex_none().flex().justify_end().text_color(muted).child(percent));
            out.push(div().w_full().px(px(LIST_SIDE_INSET)).child(element).into_any_element());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crow_fs::space::{Leaf, Rest, Totals};
    use std::ffi::OsString;

    fn node(name: &str, alloc: u64) -> Node {
        Node {
            name: OsString::from(name),
            inode: 0,
            totals: Totals { alloc, logical: alloc, ..Totals::default() },
            children: Vec::new(),
            files: Vec::new(),
            rest: Rest::default(),
        }
    }

    #[test]
    fn rows_are_sorted_by_size_with_the_smaller_files_last() {
        let mut parent = node("p", 0);
        parent.children = vec![node("a-folder", 100), node("z-folder", 5_000)];
        parent.files =
            vec![Leaf { name: OsString::from("mid.bin"), kind: LeafKind::File, logical: 900, alloc: 1_000, cloud: 0 }];
        parent.rest = Rest { count: 3, logical: 30, alloc: 40, cloud: 0 };
        let rows = node_rows(Path::new("/p"), &parent);
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["z-folder", "mid.bin", "a-folder", "3 smaller files"]);
        assert!(!rows[3].kind.selectable(), "the smaller-files row is not an item");
    }

    #[test]
    fn a_cloud_only_item_weighs_what_it_holds_in_icloud() {
        let mut parent = node("p", 0);
        parent.files = vec![
            Leaf { name: OsString::from("local"), kind: LeafKind::File, logical: 10, alloc: 10, cloud: 0 },
            Leaf { name: OsString::from("cloud"), kind: LeafKind::File, logical: 500, alloc: 0, cloud: 500 },
        ];
        let rows = node_rows(Path::new("/p"), &parent);
        assert_eq!(rows[0].name, "cloud", "an iCloud placeholder is as big as the file it stands for");
    }

    #[test]
    fn rows_stay_in_name_order_while_the_scan_runs_whatever_their_sizes() {
        use crow_fs::space::ChildProgress;
        let child = |name: &str, alloc: u64| ChildProgress {
            name: OsString::from(name),
            logical: alloc,
            alloc,
            cloud: 0,
            done: false,
        };
        let mut progress =
            Progress { children: vec![child("b", 5), child("a10", 9_000), child("a2", 1)], ..Progress::default() };
        let names = |p: &Progress| scanning_rows(Path::new("/r"), p).into_iter().map(|r| r.name).collect::<Vec<_>>();
        assert_eq!(names(&progress), ["a2", "a10", "b"]);
        progress.children[0].alloc = 1_000_000;
        assert_eq!(names(&progress), ["a2", "a10", "b"], "growing numbers do not reorder rows");
    }

    #[test]
    fn percent_text_rounds_and_marks_small_shares() {
        assert_eq!(percent_text(18, 100), "18%");
        assert_eq!(percent_text(1, 1000), "<1%");
        assert_eq!(percent_text(0, 100), "");
        assert_eq!(percent_text(5, 0), "");
    }

    #[test]
    fn a_small_share_is_spoken_as_less_than_one_percent() {
        assert_eq!(spoken_percent("18%"), "18 percent");
        assert_eq!(spoken_percent("<1%"), "less than 1 percent");
    }
}
