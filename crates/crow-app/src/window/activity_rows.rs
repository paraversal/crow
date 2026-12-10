//! Activity › History: a row opens in place to list its items (where each was and
//! is now, size and date, a peek) with Quick Look and Show in Folder / Trash on the
//! item's current copy, plus the keyboard cursor over rows and items.
//!
//! Memory work (the record, forwarded through later entries) happens on the main
//! thread; the identity check and the peek reads happen on a background task and
//! land in [`RowDetail`]. A row whose log, undo state or records changed since its
//! detail was computed recomputes it on the next frame it is shown.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crow_fs::ops::{ItemState, RecordItem, check_item};
use crow_fs::{ReadDecision, ReadGate, ReadHint};
use gpui::{Context, Image, ImageFormat};

use super::*;
use crate::operations::{self, Operations};

/// At most this many items are listed (and checked, and peeked) per row.
pub(super) const MAX_ITEMS: usize = 50;
/// The most History rows Activity shows.
pub(super) const MAX_ROWS: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActivityCursor {
    Row(usize),
    Item(usize, usize),
}

#[derive(Default)]
pub(super) struct ActivityRows {
    /// Log indexes of the open rows (a log index never changes meaning).
    pub open: HashSet<usize>,
    pub cursor: Option<ActivityCursor>,
    pub details: HashMap<usize, RowDetail>,
    /// The scroll view Activity sits in (the right sidebar's body).
    pub scroll: gpui::ScrollHandle,
    /// The cursor moved: scroll it into view once it is laid out.
    pub reveal_cursor: std::rc::Rc<std::cell::Cell<bool>>,
}

/// What the disk says about an item now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Now {
    Same,
    Changed,
    Gone,
    /// The check itself failed (an unreadable folder, say).
    Unknown,
}

#[derive(Clone)]
pub(super) enum Peek {
    None,
    Text(Vec<String>),
    Image(Arc<Image>),
}

pub(super) struct ItemDetail {
    pub item: RecordItem,
    /// `None` until the background check answers.
    pub now: Option<Now>,
    pub peek: Peek,
}

pub(super) struct RowDetail {
    stamp: u64,
    /// The one muted line of a facts-only row: "Undone", "Trashed by …".
    pub note: Option<String>,
    /// No disk check, no buttons: the entry was undone, or a later entry removed an item.
    pub facts_only: bool,
    pub items: Vec<ItemDetail>,
    /// Items past [`MAX_ITEMS`].
    pub more: usize,
}

impl ActivityRows {
    /// The path an action on `cursor` acts on: the item's current copy, if the disk
    /// still agrees with the record. A row's first usable item stands for the row.
    pub fn target(&self, cursor: ActivityCursor) -> Option<(PathBuf, bool)> {
        let usable = |item: &ItemDetail| {
            (item.now == Some(Now::Same)).then(|| item.item.now.clone().map(|path| (path, item.item.in_trash)))?
        };
        match cursor {
            ActivityCursor::Item(row, at) => {
                let detail = self.details.get(&row).filter(|d| !d.facts_only)?;
                usable(detail.items.get(at)?)
            }
            ActivityCursor::Row(row) => {
                let detail = self.details.get(&row).filter(|d| !d.facts_only)?;
                detail.items.iter().find_map(usable)
            }
        }
    }
}

/// One step of ↑/↓ over the flattened rows and open items. `rows` is, newest first,
/// each row's log index and how many items it shows (0 when closed). With no
/// cursor, either direction lands on the newest row.
pub(super) fn step(rows: &[(usize, usize)], cursor: Option<ActivityCursor>, down: bool) -> Option<ActivityCursor> {
    let flat: Vec<ActivityCursor> = rows
        .iter()
        .flat_map(|&(row, items)| {
            std::iter::once(ActivityCursor::Row(row)).chain((0..items).map(move |at| ActivityCursor::Item(row, at)))
        })
        .collect();
    let here = cursor.and_then(|cursor| flat.iter().position(|c| *c == cursor));
    let next = match (here, down) {
        (None, _) => 0,
        (Some(at), true) => (at + 1).min(flat.len().saturating_sub(1)),
        (Some(at), false) => at.saturating_sub(1),
    };
    flat.get(next).copied()
}

/// The lines an item shows, in order. Pure, so tests can read them.
pub(super) struct ItemLines {
    pub name: String,
    pub was: String,
    /// Where the record left it; `None` for a facts-only row.
    pub now: Option<String>,
    pub facts: Option<String>,
    /// What the disk check found when it isn't the recorded item: shown where the
    /// buttons would be.
    pub state: Option<String>,
}

impl ItemLines {
    pub fn spoken(&self) -> String {
        let parts =
            [Some(self.name.clone()), Some(self.was.clone()), self.now.clone(), self.facts.clone(), self.state.clone()];
        parts.into_iter().flatten().collect::<Vec<_>>().join(", ")
    }
}

fn file_name(path: &Path) -> String {
    let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
    crate::style::display_text(&name).into_owned()
}

pub(super) fn item_lines(detail: &ItemDetail, facts_only: bool, folder: &dyn Fn(&Path) -> String) -> ItemLines {
    let item = &detail.item;
    let parent = |path: &Path| path.parent().map_or_else(String::new, folder);
    let name = match (&item.now, &item.was) {
        (Some(now), _) if !item.in_trash => file_name(now),
        (_, Some(was)) => file_name(was),
        (Some(now), None) => file_name(now),
        (None, None) => String::new(),
    };
    let was = match (&item.was, &item.now) {
        (None, Some(now)) => format!("New in {}", parent(now)),
        (Some(_), _) if item.was_in_trash => "Was in the Trash".to_owned(),
        (Some(was), Some(now))
            if !item.in_trash && was.parent() == now.parent() && was.file_name() != now.file_name() =>
        {
            format!("Was named “{}”", file_name(was))
        }
        (Some(was), _) => format!("Was in {}", parent(was)),
        (None, None) => String::new(),
    };
    let now = match &item.now {
        None => Some("Deleted permanently".to_owned()),
        _ if facts_only => None,
        Some(now) if item.in_trash => {
            let trash = file_name(now);
            Some(if item.replaced {
                format!("Replaced, in the Trash as “{trash}”")
            } else {
                format!("In the Trash as “{trash}”")
            })
        }
        Some(now) => Some(format!("In {}", parent(now))),
    };
    let state = match detail.now {
        _ if facts_only || item.now.is_none() => None,
        Some(Now::Changed) => Some("Changed outside Crow".to_owned()),
        Some(Now::Gone) => Some("No longer there".to_owned()),
        Some(Now::Unknown) => Some("Can't check this item".to_owned()),
        Some(Now::Same) | None => None,
    };
    let facts = item.identity.as_ref().map(|identity| {
        let size = (identity.kind == crow_fs::ops::EntryKind::File).then(|| crow_fs::human_size(identity.size));
        let modified = u64::try_from(identity.mtime).ok().map(|seconds| {
            let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            format!("modified {}", crate::style::format_time_short(Some(at)))
        });
        [size, modified].into_iter().flatten().collect::<Vec<_>>().join(" · ")
    });
    ItemLines { name, was, now, facts: facts.filter(|facts| !facts.is_empty()), state }
}

/// The note under a row that can only show facts.
fn blocked_note(blocked: &operations::Blocked) -> String {
    match &blocked.by {
        Some(by) => {
            format!("{} by {by}", if blocked.deleted { "Removed" } else { "Trashed" })
        }
        None => crate::style::display_text(&blocked.error.to_string()).into_owned(),
    }
}

/// Everything the background task needs for one item.
struct Job {
    path: PathBuf,
    identity: Option<crow_fs::ops::FileIdentity>,
    in_trash: bool,
}

const IMAGE_EXTENSIONS: [&str; 10] = ["png", "jpg", "jpeg", "gif", "heic", "heif", "webp", "tif", "tiff", "bmp"];

/// The identity check and the peek for one item. Runs on a background task.
fn check_and_peek(job: &Job, gate: &dyn ReadGate) -> (Now, Peek) {
    let now = match check_item(&job.path, &job.identity, job.in_trash) {
        Ok(ItemState::Same) => Now::Same,
        Ok(ItemState::Changed) => Now::Changed,
        Ok(ItemState::Gone) => Now::Gone,
        Err(_) => Now::Unknown,
    };
    let regular = job.identity.as_ref().is_some_and(|identity| identity.kind == crow_fs::ops::EntryKind::File);
    // A cloud placeholder gets its icon only: reading it would start a download.
    if now != Now::Same || !regular || gate.check(&job.path, ReadHint::for_path(&job.path)) != ReadDecision::Readable {
        return (now, Peek::None);
    }
    let is_image = job
        .path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| IMAGE_EXTENSIONS.iter().any(|known| known.eq_ignore_ascii_case(e)));
    let peek = if is_image {
        // io-ok: background task.
        crow_macos::thumbnail_png(&job.path, 64.0)
            .map_or(Peek::None, |png| Peek::Image(Arc::new(Image::from_bytes(ImageFormat::Png, png))))
    } else {
        text_peek(&job.path).map_or(Peek::None, Peek::Text)
    };
    (now, peek)
}

/// The first lines of a text file, from at most 2 KB. Binary content gives none.
fn text_peek(path: &Path) -> Option<Vec<String>> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    // io-ok: background task.
    std::fs::File::open(path).ok()?.take(2048).read_to_end(&mut buf).ok()?;
    if buf.is_empty() || buf.contains(&0) {
        return None;
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<String> = text.lines().take(6).map(|line| line.chars().take(40).collect()).collect();
    (!lines.is_empty()).then_some(lines)
}

/// The items of a closed row that could still be acted on, in order (at most
/// [`MAX_ITEMS`]); `None` when the row can only show facts. Memory only.
fn closed_row_jobs(row: usize, ops: &Operations) -> Option<Vec<Job>> {
    ops.log.get(row).filter(|entry| !entry.undone)?;
    let record = operations::current_record(row, ops).ok()?;
    let jobs: Vec<Job> = record
        .items()
        .into_iter()
        .take(MAX_ITEMS)
        .filter_map(|item| Some(Job { path: item.now?, identity: item.identity, in_trash: item.in_trash }))
        .collect();
    (!jobs.is_empty()).then_some(jobs)
}

/// What the cached detail was computed from. A job finishing, an undo or a redo
/// changes the log's length, an undone flag or a record.
fn stamp(index: usize, ops: &Operations) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ops.log.len().hash(&mut hasher);
    for entry in &ops.log[index.min(ops.log.len())..] {
        entry.undone.hash(&mut hasher);
        (Arc::as_ptr(&entry.record) as usize).hash(&mut hasher);
    }
    hasher.finish()
}

impl CrowWindow {
    /// The log indexes of the History rows Activity shows, newest first.
    pub(super) fn shown_history(cx: &App) -> Vec<usize> {
        let len = cx.global::<Operations>().log.len();
        (0..len).rev().take(MAX_ROWS).collect()
    }

    /// Each shown row with the number of items it shows (0 when closed).
    fn cursor_layout(&self, cx: &App) -> Vec<(usize, usize)> {
        Self::shown_history(cx)
            .into_iter()
            .map(|row| {
                let items = if self.activity_rows.open.contains(&row) {
                    self.activity_rows.details.get(&row).map_or(0, |detail| detail.items.len())
                } else {
                    0
                };
                (row, items)
            })
            .collect()
    }

    /// Recompute the detail of every open, shown row whose inputs changed, and start
    /// the background check for it.
    pub(super) fn sync_activity_rows(&mut self, shown: &[usize], cx: &mut Context<Self>) {
        let open: Vec<usize> = shown.iter().copied().filter(|row| self.activity_rows.open.contains(row)).collect();
        for row in open {
            let (stamped, detail, jobs) = {
                let ops = cx.global::<Operations>();
                if row >= ops.log.len() {
                    continue;
                }
                let stamped = stamp(row, ops);
                if self.activity_rows.details.get(&row).is_some_and(|detail| detail.stamp == stamped) {
                    continue;
                }
                let entry = &ops.log[row];
                let (record, note, facts_only) = if entry.undone {
                    (entry.record.clone(), Some("Undone".to_owned()), true)
                } else {
                    match operations::current_record(row, ops) {
                        Ok(record) => (record, None, false),
                        Err(blocked) => (entry.record.clone(), Some(blocked_note(&blocked)), true),
                    }
                };
                let all = record.items();
                let more = all.len().saturating_sub(MAX_ITEMS);
                let items: Vec<ItemDetail> = all
                    .into_iter()
                    .take(MAX_ITEMS)
                    .map(|item| ItemDetail { item, now: None, peek: Peek::None })
                    .collect();
                let jobs: Vec<Option<Job>> = items
                    .iter()
                    .map(|detail| {
                        let path = detail.item.now.clone()?;
                        (!facts_only).then(|| Job {
                            path,
                            identity: detail.item.identity.clone(),
                            in_trash: detail.item.in_trash,
                        })
                    })
                    .collect();
                (stamped, RowDetail { stamp: stamped, note, facts_only, items, more }, jobs)
            };
            let run = jobs.iter().any(Option::is_some);
            if let Some(ActivityCursor::Item(current, at)) = self.activity_rows.cursor
                && current == row
            {
                let previous = self.activity_rows.details.get(&row).and_then(|old| old.items.get(at));
                let next = previous.and_then(|old| detail.items.iter().position(|item| item.item == old.item));
                self.activity_rows.cursor =
                    Some(next.map_or(ActivityCursor::Row(row), |at| ActivityCursor::Item(row, at)));
            }
            self.activity_rows.details.insert(row, detail);
            if !run {
                continue;
            }
            let gate = crate::thumbnails::readable_gate(cx);
            cx.spawn(async move |this, cx| {
                let results = cx
                    .background_spawn(async move {
                        jobs.iter()
                            .map(|job| job.as_ref().map(|job| check_and_peek(job, gate.as_ref())))
                            .collect::<Vec<_>>()
                    })
                    .await;
                this.update(cx, |this, cx| {
                    if let Some(detail) = this.activity_rows.details.get_mut(&row)
                        && detail.stamp == stamped
                    {
                        for (item, result) in detail.items.iter_mut().zip(results) {
                            if let Some((now, peek)) = result {
                                item.now = Some(now);
                                item.peek = peek;
                            }
                        }
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
        // A closed row drops its detail, so reopening checks the disk again.
        self.activity_rows.details.retain(|row, _| self.activity_rows.open.contains(row));
    }

    pub(super) fn activity_set_open(&mut self, row: usize, open: bool, cx: &mut Context<Self>) {
        if open {
            self.activity_rows.open.insert(row);
        } else {
            self.activity_rows.open.remove(&row);
            self.activity_rows.details.remove(&row);
            if matches!(self.activity_rows.cursor, Some(ActivityCursor::Item(r, _)) if r == row) {
                self.activity_rows.cursor = Some(ActivityCursor::Row(row));
            }
        }
        cx.notify();
    }

    /// ↑ or ↓ over rows and open items.
    pub(super) fn activity_move(&mut self, down: bool, cx: &mut Context<Self>) {
        let layout = self.cursor_layout(cx);
        self.activity_rows.cursor = step(&layout, self.activity_rows.cursor, down).or(self.activity_rows.cursor);
        self.activity_rows.reveal_cursor.set(true);
        // An open Quick Look panel follows the cursor, as it does in a folder.
        if let Some((path, _)) = self.activity_rows.cursor.and_then(|cursor| self.activity_rows.target(cursor)) {
            crate::effects::effects(cx).update_quick_look(&path);
        }
        cx.notify();
    }

    /// → (or Show Activity Items): open the row under the cursor. With no cursor it
    /// starts at the newest row.
    pub(super) fn activity_open_row(&mut self, cx: &mut Context<Self>) {
        let cursor = self.activity_rows.cursor.or_else(|| {
            let first = step(&self.cursor_layout(cx), None, true);
            self.activity_rows.cursor = first;
            first
        });
        if let Some(ActivityCursor::Row(row)) = cursor {
            self.activity_set_open(row, true, cx);
        }
    }

    /// Show Activity Items from the menu or palette: with Activity closed, open it on
    /// the newest row, opened.
    pub(super) fn show_activity_items(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.activity_open(cx) {
            if self.sheet.is_some() {
                return;
            }
            self.toggle_activity(window, cx);
            self.activity_rows.cursor = None;
        }
        self.activity_open_row(cx);
    }

    /// ← (or Hide Activity Items): close the open row, or go from an item back to its row.
    pub(super) fn activity_close_row(&mut self, cx: &mut Context<Self>) {
        match self.activity_rows.cursor {
            Some(ActivityCursor::Item(row, _)) => {
                self.activity_rows.cursor = Some(ActivityCursor::Row(row));
                cx.notify();
            }
            Some(ActivityCursor::Row(row)) => self.activity_set_open(row, false, cx),
            None => {}
        }
    }

    /// Space: Quick Look on the item's current copy.
    pub(super) fn activity_quick_look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activity_act(false, window, cx);
    }

    /// Space or ⌘R on the cursor.
    fn activity_act(&mut self, reveal: bool, window: &mut Window, cx: &mut Context<Self>) {
        match self.activity_rows.cursor {
            Some(cursor) => self.activity_act_on(cursor, reveal, window, cx),
            None => crate::effects::effects(cx).beep(),
        }
    }

    /// A click on a row's line or an item: the cursor goes there, and Activity takes
    /// the keys unless one of its controls already has them.
    pub(super) fn activity_click(&mut self, cursor: ActivityCursor, window: &mut Window, cx: &mut Context<Self>) {
        self.activity_rows.cursor = Some(cursor);
        if !self.activity_owns_focus(window, cx) {
            window.focus(&self.activity_focus, cx);
        }
        cx.notify();
    }

    /// Quick Look (or Reveal, ⌘R) on `cursor`: a row stands for its first usable item.
    /// The disk is checked again off the main thread first, and only an item that is
    /// still the recorded one is acted on. On an open row, an item that changed since
    /// its check shows what the new check found in its button slot. A closed row has
    /// no checked items: its items are checked, and the first match is acted on while
    /// the cursor is still on that row; the row stays closed.
    pub(super) fn activity_act_on(
        &mut self,
        cursor: ActivityCursor,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let act = move |this: &mut Self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>| {
            if reveal { this.reveal_path(path, window, cx) } else { this.quick_look_path(&path, window, cx) }
        };
        let row = match cursor {
            ActivityCursor::Row(row) | ActivityCursor::Item(row, _) => row,
        };
        if let Some(detail) = self.activity_rows.details.get(&row) {
            let candidates: Vec<(usize, Job)> = detail
                .items
                .iter()
                .enumerate()
                .filter(|(at, _)| !matches!(cursor, ActivityCursor::Item(_, only) if only != *at))
                .filter(|(_, item)| !detail.facts_only && item.now == Some(Now::Same))
                .filter_map(|(at, item)| {
                    let path = item.item.now.clone()?;
                    Some((at, Job { path, identity: item.item.identity.clone(), in_trash: item.item.in_trash }))
                })
                .collect();
            if candidates.is_empty() {
                crate::effects::effects(cx).beep();
                return;
            }
            let stamped = detail.stamp;
            cx.spawn_in(window, async move |this, cx| {
                let (checked, found) = cx
                    .background_spawn(async move {
                        let mut checked = Vec::new();
                        for (at, job) in candidates {
                            let now = match check_item(&job.path, &job.identity, job.in_trash) {
                                Ok(ItemState::Same) => return (checked, Some(job.path)),
                                Ok(ItemState::Changed) => Now::Changed,
                                Ok(ItemState::Gone) => Now::Gone,
                                Err(_) => Now::Unknown,
                            };
                            checked.push((at, now));
                        }
                        (checked, None)
                    })
                    .await;
                this.update_in(cx, |this, window, cx| {
                    let Some(detail) = this.activity_rows.details.get_mut(&row).filter(|d| d.stamp == stamped) else {
                        return;
                    };
                    for (at, now) in checked {
                        if let Some(item) = detail.items.get_mut(at) {
                            item.now = Some(now);
                            item.peek = Peek::None;
                        }
                    }
                    cx.notify();
                    match found {
                        Some(path) => act(this, path, window, cx),
                        None => crate::effects::effects(cx).beep(),
                    }
                })
                .ok();
            })
            .detach();
            return;
        }
        let jobs = match cursor {
            ActivityCursor::Row(row) => closed_row_jobs(row, cx.global::<Operations>()),
            ActivityCursor::Item(..) => None,
        };
        let Some(jobs) = jobs else {
            crate::effects::effects(cx).beep();
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let found = cx
                .background_spawn(async move {
                    jobs.into_iter()
                        .find(|job| check_item(&job.path, &job.identity, job.in_trash).ok() == Some(ItemState::Same))
                        .map(|job| job.path)
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.activity_rows.cursor != Some(ActivityCursor::Row(row)) {
                    return;
                }
                match found {
                    Some(path) => act(this, path, window, cx),
                    None => crate::effects::effects(cx).beep(),
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn quick_look_path(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        crate::pane::install_quick_look_keys(window, cx);
        crate::effects::effects(cx).toggle_quick_look(path);
    }

    /// ⌘R: show the item's current copy in Crow (its folder, or the Trash), selected.
    pub(super) fn activity_reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activity_act(true, window, cx);
    }

    pub(super) fn reveal_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.is_some() {
            self.close_search(window, cx);
        }
        self.pane().update(cx, |pane, cx| pane.reveal_search_result(path, cx));
        self.focus_center(window, cx);
        cx.notify();
    }
}

/// Drawn inside the element under the Activity cursor: after a move, scroll the
/// sidebar the least that shows the whole element (it lands on the next frame).
pub(super) fn keep_in_view(rows: &ActivityRows, cx: &Context<CrowWindow>) -> impl IntoElement {
    let scroll = rows.scroll.clone();
    let pending = rows.reveal_cursor.clone();
    let this = cx.entity().downgrade();
    gpui::canvas(
        move |bounds, _, cx| {
            if !pending.replace(false) {
                return;
            }
            let view = scroll.bounds();
            let mut offset = scroll.offset();
            if bounds.top() < view.top() {
                offset.y += view.top() - bounds.top();
            } else if bounds.bottom() > view.bottom() {
                offset.y -= (bounds.bottom() - view.bottom()).min(bounds.top() - view.top());
            } else {
                return;
            }
            offset.y = offset.y.clamp(-scroll.max_offset().y, px(0.));
            scroll.set_offset(offset);
            // This frame is laid out already; draw the next one at the new offset.
            cx.defer(move |cx| this.update(cx, |_, cx| cx.notify()).unwrap_or_default());
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

/// The height of an item's button row (a pill's), held while its check runs.
const BUTTON_ROW: gpui::Pixels = px(22.);

/// How an Activity control is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PillLook {
    Plain,
    Primary,
    /// A row's chevron, pointing down when the row is open.
    Disclosure {
        open: bool,
    },
}

/// Activity's button builder: id, label, look, context.
pub(super) type Pill<'a> =
    dyn FnMut((&'static str, u64), &str, PillLook, &Context<CrowWindow>) -> gpui::Stateful<gpui::Div> + 'a;

/// The open body of a History row: one muted note for a facts-only row, each item
/// with its peek, lines and buttons, and "and N more".
#[allow(clippy::too_many_arguments)]
pub(super) fn render_row_body(
    row: usize,
    label: &str,
    detail: &RowDetail,
    rows: &ActivityRows,
    ring: bool,
    resolver: &crate::icon_packs::Resolver,
    theme: &crow_theme::Theme,
    pill: &mut Pill,
    cx: &Context<CrowWindow>,
) -> gpui::AnyElement {
    let muted = color(theme.role("fg-muted"));
    let folders = detail.items.iter().flat_map(|detail| {
        let item = &detail.item;
        [item.was.as_deref(), item.now.as_deref()].into_iter().flatten().filter_map(Path::parent)
    });
    let names = crow_core::activity::folder_names(folders);
    let folder = |path: &Path| {
        let name = names.get(path).cloned().unwrap_or_else(|| file_name(path));
        crate::style::display_text(&name).into_owned()
    };
    let items = detail.items.iter().enumerate().map(|(at, item)| {
        let lines = item_lines(item, detail.facts_only, &folder);
        let spoken = lines.spoken();
        let key = ((row as u64) << 16) | at as u64;
        let current = item.item.now.clone();
        let is_dir = item.item.identity.as_ref().is_some_and(|identity| identity.kind == crow_fs::ops::EntryKind::Dir);
        let peek = match &item.peek {
            Peek::Image(image) => gpui::img(image.clone()).size(px(32.)).rounded_sm().into_any_element(),
            Peek::Text(text) => div()
                .size(px(32.))
                .rounded_sm()
                .overflow_hidden()
                .bg(color(theme.role("bg")))
                .border_1()
                .border_color(crate::style::hairline(theme))
                .p(px(2.))
                .font_family("Menlo")
                .text_size(px(4.))
                .text_color(muted)
                .whitespace_nowrap()
                .children(text.iter().map(|line| div().child(crate::style::display_text(line).into_owned())))
                .into_any_element(),
            Peek::None => match item.item.now.as_deref().or(item.item.was.as_deref()) {
                Some(path) => {
                    crate::preview::path_icon(resolver, path, is_dir, crow_fs::is_package_path(path), None, theme, 32.)
                }
                None => div().into_any_element(),
            },
        };
        let usable = !detail.facts_only && current.is_some();
        let actions = (usable && item.now == Some(Now::Same)).then(|| {
            let (show, place) =
                if item.item.in_trash { ("Show in Trash", "Trash") } else { ("Show in Folder", "Folder") };
            // Up to 50 items share these labels in one row: the spoken ones name the item.
            let quick = pill(("activity-ql", key), "Quick Look", PillLook::Plain, cx)
                .aria_label(format!("Quick Look “{}”", lines.name))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.activity_act_on(ActivityCursor::Item(row, at), false, window, cx);
                }));
            let reveal = pill(("activity-show", key), show, PillLook::Plain, cx)
                .aria_label(format!("Show “{}” in {place}", lines.name))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.activity_act_on(ActivityCursor::Item(row, at), true, window, cx);
                }));
            div().flex().gap_2().child(quick).child(reveal).into_any_element()
        });
        let line = |text: String| {
            div().overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(11.)).text_color(muted).child(text)
        };
        // One slot of the buttons' height: empty while the check runs, then the buttons or
        // what the check found, so nothing below moves when the answer lands.
        let slot = usable.then(|| {
            let content = actions.or_else(|| {
                lines.state.clone().map(|state| {
                    line(state).debug_selector(move || format!("activity-state-{row}-{at}")).into_any_element()
                })
            });
            div().h(BUTTON_ROW).flex().items_center().children(content)
        });
        div()
            .id(("activity-item", key))
            .debug_selector(move || format!("activity-item-{row}-{at}"))
            .role(Role::ListItem)
            .aria_label(spoken)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.activity_click(ActivityCursor::Item(row, at), window, cx);
            }))
            .flex()
            .gap_2()
            .rounded_sm()
            .relative()
            .when(ring && rows.cursor == Some(ActivityCursor::Item(row, at)), |item| item.shadow(cursor_ring(theme)))
            .when(rows.cursor == Some(ActivityCursor::Item(row, at)), |item| item.child(keep_in_view(rows, cx)))
            .child(div().flex_none().size(px(32.)).child(peek))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.))
                            .text_color(color(theme.role("fg")))
                            .child(lines.name),
                    )
                    .child(line(lines.was))
                    .children(lines.now.map(&line))
                    .children(lines.facts.map(&line))
                    .children(slot),
            )
    });
    div()
        .id(("activity-body", row))
        .debug_selector(move || format!("activity-body-{row}"))
        .role(Role::Group)
        .aria_label(format!("Items in {label}"))
        // Under the label, past the chevron.
        .pl(px(24.))
        .pt_1()
        .pb_1()
        .flex()
        .flex_col()
        .gap_2()
        .children(detail.note.clone().map(|note| {
            div()
                .debug_selector(move || format!("activity-note-{row}"))
                .text_size(px(11.))
                .text_color(muted)
                .child(note)
        }))
        .children(items)
        .children(
            (detail.more > 0)
                .then(|| div().text_size(px(11.)).text_color(muted).child(format!("and {} more", detail.more))),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_walk_rows_and_open_items_like_an_outline() {
        // Newest first: row 5 is open with two items, row 4 and 3 are closed.
        let rows = [(5, 2), (4, 0), (3, 0)];
        let down = |c| step(&rows, c, true);
        let up = |c| step(&rows, c, false);
        use ActivityCursor::*;
        assert_eq!(down(None), Some(Row(5)), "the first ↓ lands on the newest row");
        assert_eq!(up(None), Some(Row(5)), "so does the first ↑");
        assert_eq!(down(Some(Row(5))), Some(Item(5, 0)));
        assert_eq!(down(Some(Item(5, 0))), Some(Item(5, 1)));
        assert_eq!(down(Some(Item(5, 1))), Some(Row(4)));
        assert_eq!(up(Some(Row(4))), Some(Item(5, 1)));
        assert_eq!(up(Some(Item(5, 0))), Some(Row(5)));
        assert_eq!(up(Some(Row(5))), Some(Row(5)), "the top stays");
        assert_eq!(down(Some(Row(3))), Some(Row(3)), "the bottom stays");
        assert_eq!(down(Some(Row(99))), Some(Row(5)), "a vanished row starts over");
    }
}
