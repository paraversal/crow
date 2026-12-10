//! Finder's colour-tag dots for the rows on screen.
//!
//! A row's tags live in an extended attribute the bulk listing can't return, so
//! the rows a pane shows are read here in small batches off the main thread, as
//! the iCloud status is. Rendering reads the cache and never touches the disk.
//! A folder reload or a watcher batch reads that folder's rows again; a finished
//! tag change reads the items it touched again, so their dots follow at once. A
//! row keeps its dots until the new read is in, so nothing blinks or reflows.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crow_theme::Theme;
use gpui::{App, AppContext as _, Context, Div, Entity, Global, Pixels, div, prelude::*, px};

use crate::cloud_status::CloudSource;
use crate::style::color;

/// Enough for several visible lists; scrolled-away rows past this are dropped.
const MAX_ENTRIES: usize = 4096;
const BATCH_SIZE: usize = 128;
/// A pane that stops reporting (a closed window) stops keeping its rows alive.
const SOURCE_TTL: Duration = Duration::from_secs(5);
/// Finder draws at most three dots, the latest tags in front.
const MAX_DOTS: usize = 3;
const DOT: f32 = 8.;
/// How far each dot slides under the one before it.
const DOT_OVERLAP: f32 = 3.;
const BADGE_GAP: f32 = 4.;

pub struct RowTags {
    /// Each read row's colours, in tag order, without repeats or uncoloured tags.
    cache: HashMap<PathBuf, Arc<[u8]>>,
    sources: HashMap<CloudSource, (Vec<PathBuf>, Instant)>,
    visible: Vec<PathBuf>,
    in_flight: Vec<PathBuf>,
    /// Rows to read again, still drawn with their cached colours until then.
    dirty: HashSet<PathBuf>,
    /// Rows marked dirty while their read was in flight: that reply is stale.
    stale: HashSet<PathBuf>,
}

#[derive(Clone)]
pub struct RowTagService(pub Entity<RowTags>);

impl Global for RowTagService {}

pub fn init(cx: &mut App) {
    let entity = cx.new(|_| RowTags {
        cache: HashMap::new(),
        sources: HashMap::new(),
        visible: Vec::new(),
        in_flight: Vec::new(),
        dirty: HashSet::new(),
        stale: HashSet::new(),
    });
    cx.set_global(RowTagService(entity));
}

/// The service, when the app set one up.
pub fn service(cx: &App) -> Option<Entity<RowTags>> {
    cx.try_global::<RowTagService>().map(|service| service.0.clone())
}

/// The colours to draw for `path`; empty until read, or when it has none.
pub fn colors<'a>(path: &Path, cx: &'a App) -> &'a [u8] {
    cx.try_global::<RowTagService>().and_then(|service| service.0.read(cx).cache.get(path)).map_or(&[], |c| c)
}

/// Report the rows `source` shows. Called from row renderers: it only enqueues.
pub fn observe<T>(source: CloudSource, paths: &[PathBuf], cx: &mut Context<T>) {
    if let Some(service) = service(cx) {
        service.update(cx, |this, cx| this.observe(source, paths, cx));
    }
}

/// `dir` was reloaded or changed on disk: read its rows again.
pub fn invalidate_under<T>(dir: &Path, cx: &mut Context<T>) {
    if let Some(service) = service(cx) {
        service.update(cx, |this, cx| this.forget(|path| path.starts_with(dir), cx));
    }
}

/// The watcher reported changes to `paths`: read those rows again.
pub fn invalidate_paths<T>(paths: &[PathBuf], cx: &mut Context<T>) {
    if let Some(service) = service(cx) {
        let paths: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
        service.update(cx, |this, cx| this.forget(|path| paths.contains(path), cx));
    }
}

/// A finished, undone or redone operation: rows it tagged show their new dots.
pub fn forget_tagged(record: &crow_fs::ops::Record, cx: &mut App) {
    let tagged: HashSet<&Path> = record
        .steps
        .iter()
        .filter_map(|step| match step {
            crow_fs::ops::Step::Tagged { path, .. } => Some(path.as_path()),
            _ => None,
        })
        .collect();
    if tagged.is_empty() {
        return;
    }
    if let Some(service) = service(cx) {
        service.update(cx, |this, cx| this.forget(|path| tagged.contains(path), cx));
    }
}

impl RowTags {
    fn observe(&mut self, source: CloudSource, paths: &[PathBuf], cx: &mut Context<Self>) {
        if paths.is_empty() {
            self.sources.remove(&source);
        } else {
            self.sources.insert(source, (paths.to_vec(), Instant::now()));
        }
        self.sources.retain(|_, (_, seen)| seen.elapsed() < SOURCE_TTL);
        let mut ordered: Vec<_> = self.sources.values().collect();
        ordered.sort_by_key(|(_, seen)| std::cmp::Reverse(*seen));
        let mut seen = HashSet::new();
        self.visible = ordered
            .into_iter()
            .flat_map(|(paths, _)| paths)
            .filter(|path| seen.insert((*path).clone()))
            .take(MAX_ENTRIES)
            .cloned()
            .collect();
        self.request(cx);
    }

    /// Read the matching rows again. Their cached colours stay drawn until the
    /// new read replaces them.
    fn forget(&mut self, matches: impl Fn(&Path) -> bool, cx: &mut Context<Self>) {
        self.dirty.extend(self.cache.keys().filter(|path| matches(path)).cloned());
        self.stale.extend(self.in_flight.iter().filter(|path| matches(path)).cloned());
        self.request(cx);
    }

    fn request(&mut self, cx: &mut Context<Self>) {
        if !self.in_flight.is_empty() {
            return;
        }
        let batch: Vec<PathBuf> = self
            .visible
            .iter()
            .filter(|path| !self.cache.contains_key(*path) || self.dirty.contains(*path))
            .take(BATCH_SIZE)
            .cloned()
            .collect();
        if batch.is_empty() {
            return;
        }
        self.in_flight = batch.clone();
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_spawn(async move {
                    batch
                        .into_iter()
                        .map(|path| {
                            // An unreadable item draws no dots.
                            let colors = crow_fs::tags::read(&path).map(|tags| row_colors(&tags)).unwrap_or_default();
                            (path, colors)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |this, cx| this.accept(read, cx)).ok();
        })
        .detach();
    }

    fn accept(&mut self, read: Vec<(PathBuf, Arc<[u8]>)>, cx: &mut Context<Self>) {
        self.in_flight.clear();
        let mut changed = false;
        for (path, colors) in read {
            if self.stale.remove(&path) {
                // Changed again while this read ran: read it once more.
                self.dirty.insert(path);
                continue;
            }
            self.dirty.remove(&path);
            let old = self.cache.insert(path, colors.clone());
            changed |= old.map_or(!colors.is_empty(), |old| old != colors);
        }
        self.stale.clear();
        if self.cache.len() > MAX_ENTRIES {
            let visible: HashSet<&PathBuf> = self.visible.iter().collect();
            self.cache.retain(|path, _| visible.contains(path));
        }
        self.dirty.retain(|path| self.cache.contains_key(path) || self.visible.contains(path));
        if changed {
            cx.notify();
        }
        self.request(cx);
    }
}

/// The colours Finder draws for `tags`: coloured tags only, each colour once, in
/// tag order.
pub fn row_colors(tags: &[crow_fs::tags::Tag]) -> Arc<[u8]> {
    let mut out: Vec<u8> = Vec::new();
    for tag in tags {
        if tag.color != crow_fs::tags::NO_COLOR && !out.contains(&tag.color) {
            out.push(tag.color);
        }
    }
    out.into()
}

fn shown(colors: &[u8]) -> &[u8] {
    &colors[colors.len().saturating_sub(MAX_DOTS)..]
}

fn badge_width(colors: &[u8]) -> f32 {
    match shown(colors).len() {
        0 => 0.,
        n => DOT + (n - 1) as f32 * (DOT - DOT_OVERLAP) + BADGE_GAP,
    }
}

/// The room left for the name beside a row's dots.
pub fn name_room(colors: &[u8], room: Pixels) -> Pixels {
    (room - px(badge_width(colors))).max(px(0.))
}

/// A sidebar tag's dot: Finder's size there, a little larger than a row's.
pub const SIDEBAR_DOT: f32 = 10.;

/// One tag's dot: filled with its colour, or a hollow muted ring for a tag
/// without one (Finder's sidebar).
pub fn tag_dot(rgb: Option<crow_theme::Rgb>, size: f32, theme: &Theme) -> Div {
    let dot = div().size(px(size)).flex_none().rounded_full();
    match rgb {
        Some(rgb) => dot.bg(color(rgb)),
        None => dot.border_1().border_color(color(theme.role("fg-muted"))),
    }
}

/// The row's dots, after its name; `None` when it has no coloured tag. Named
/// colours (the theme's base08… slots), the theme rule's exception.
pub fn dots(colors: &[u8], theme: &Theme) -> Option<Div> {
    let shown = shown(colors);
    if shown.is_empty() {
        return None;
    }
    let ring = color(theme.role("bg"));
    Some(
        div()
            .debug_selector(|| "row-tag-dots".to_owned())
            .flex_none()
            .flex()
            .items_center()
            .pl(px(BADGE_GAP))
            .children(shown.iter().enumerate().map(|(at, tag_color)| {
                let fill = crate::tags::tag_rgb(*tag_color, theme).map_or(ring, color);
                div()
                    .size(px(DOT))
                    .flex_none()
                    .rounded_full()
                    .bg(fill)
                    .when(at > 0, |dot| dot.ml(px(-DOT_OVERLAP)).border_1().border_color(ring))
            })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crow_fs::tags::{BLUE, GREEN, NO_COLOR, RED, Tag};

    #[test]
    fn rows_draw_each_colour_once_and_at_most_three() {
        let tags = [
            Tag::new("Red", RED),
            Tag::new("Work", NO_COLOR),
            Tag::new("Blue", BLUE),
            Tag::new("Urgent", RED),
            Tag::new("Green", GREEN),
            Tag::new("Gray", crow_fs::tags::GRAY),
        ];
        let colors = row_colors(&tags);
        assert_eq!(&*colors, [RED, BLUE, GREEN, crow_fs::tags::GRAY]);
        assert_eq!(shown(&colors), [BLUE, GREEN, crow_fs::tags::GRAY], "the latest three, as Finder draws them");
        assert_eq!(badge_width(&[]), 0.);
        assert_eq!(name_room(&[], px(100.)), px(100.), "no dots, no room taken");
        assert!(name_room(&colors, px(100.)) < px(100.));
    }
}
