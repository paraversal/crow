//! The preview's text: a file's lines with their highlighting, and the box that scrolls
//! them. Only the lines on screen are built. By default the text shrinks to fit the
//! box and what is still too long wraps; `preview_fit_text = false` keeps the full size
//! and scrolls sideways instead.

use std::cell::Cell;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use crow_theme::Theme;
use gpui::{
    DispatchPhase, Div, HighlightStyle, Hsla, ListAlignment, ListHorizontalSizingBehavior, ListOffset, ListState,
    Pixels, Role, ScrollEvent, ScrollStrategy, SharedString, Stateful, StyledText, UniformListScrollHandle, Window,
    canvas, container_query, div, list, prelude::*, px, uniform_list,
};

use crate::style::{color, color_alpha};
use crate::syntax::{Highlighter, Kind, Language};
use crate::ui::Ui;

const FONT: &str = "Menlo";
/// The text size when nothing has to shrink, and the smallest it shrinks to.
const FULL_SIZE: f32 = 11.;
const SMALLEST_SIZE: f32 = 8.;
/// Lines past this are left out, with a note.
const MAX_LINES: usize = 50_000;
/// A longer line is cut: wrapped in a narrow pane it would already fill many screens.
const MAX_LINE_CHARS: usize = 5_000;
/// A line wider than this has no say in the text size. It wraps at any size, so one line of
/// minified JSON or a long paragraph would only make every other line small for nothing.
const MAX_FIT_COLUMNS: usize = 200;
const TAB: usize = 4;
/// How long loading waits for colours before it shows the text. The rest arrive later.
pub const FIRST_COLORS: Duration = Duration::from_millis(60);
/// Rows measured past the box, so a page of scrolling lands on measured rows.
const OVERDRAW: f32 = 1_000.;
const PADDING: f32 = 8.;
const GUTTER_GAP: f32 = 4.;

type Spans = Vec<(Range<usize>, Kind)>;

/// The lines of one preview. Built off the main thread; the colours fill in from the top.
pub struct Code {
    lines: Vec<SharedString>,
    /// The file's number for the first line.
    first_line: u64,
    /// The index of a search hit's line.
    hit: Option<usize>,
    /// Why the end of the file is missing.
    note: Option<SharedString>,
    /// The columns the text size is fitted to; 0 when every line is past `MAX_FIT_COLUMNS`.
    fit_columns: usize,
    /// The index of the widest line, for the sideways scroll's extent.
    widest: usize,
    spans: RwLock<Vec<Spans>>,
}

/// The highlighting still to do for a `Code`.
pub struct Pending {
    code: Arc<Code>,
    text: Arc<str>,
    offset: usize,
    highlighter: Highlighter,
}

impl Code {
    /// A file's text. `cut` says the file goes on after `text`.
    pub fn file(path: &Path, text: Arc<str>, cut: bool) -> (Arc<Self>, Option<Pending>) {
        Self::build(Some(path), text, 1, None, cut)
    }

    /// The lines around a search hit.
    pub fn excerpt(path: &Path, excerpt: &crow_core::Excerpt) -> (Arc<Self>, Option<Pending>) {
        Self::build(Some(path), excerpt.text.as_str().into(), excerpt.first_line, Some(excerpt.hit), false)
    }

    /// Text with no language, as a plugin gives it.
    pub fn plain(text: &str) -> Arc<Self> {
        Self::build(None, text.into(), 1, None, false).0
    }

    fn build(
        path: Option<&Path>,
        text: Arc<str>,
        first_line: u64,
        hit: Option<u64>,
        cut: bool,
    ) -> (Arc<Self>, Option<Pending>) {
        let mut lines = Vec::new();
        let (mut fit_columns, mut widest, mut widest_columns) = (0, 0, 0);
        let mut more = cut;
        for line in text.lines() {
            if lines.len() == MAX_LINES {
                more = true;
                break;
            }
            let shown = shown_part(line);
            let mut display = expand_tabs(shown).0;
            if shown.len() < line.len() {
                display.push('…');
            }
            let columns = columns(&display);
            if columns <= MAX_FIT_COLUMNS {
                fit_columns = fit_columns.max(columns);
            }
            if columns > widest_columns {
                (widest, widest_columns) = (lines.len(), columns);
            }
            lines.push(SharedString::from(display));
        }
        let note = more.then(|| format!("Showing the first {} lines", lines.len()).into());
        let code = Arc::new(Self {
            hit: hit.map(|hit| hit.saturating_sub(first_line) as usize).filter(|hit| *hit < lines.len()),
            lines,
            first_line,
            note,
            fit_columns,
            widest,
            spans: RwLock::default(),
        });
        let language = path.and_then(|path| Language::detect(path, text.lines().next().unwrap_or_default()));
        let pending = language.map(|language| Pending {
            code: code.clone(),
            text,
            offset: 0,
            highlighter: Highlighter::new(language),
        });
        (code, pending)
    }

    fn rows(&self) -> usize {
        self.lines.len() + usize::from(self.note.is_some())
    }

    /// Digits in the last line's number.
    fn digits(&self) -> usize {
        (self.first_line + self.lines.len() as u64).saturating_sub(1).max(1).ilog10() as usize + 1
    }

    fn spans(&self, line: usize) -> Spans {
        self.spans.read().unwrap_or_else(PoisonError::into_inner).get(line).cloned().unwrap_or_default()
    }
}

impl Pending {
    /// Highlight the next lines until the text ends (true), `budget` is used up or `stop` says so.
    pub fn run(&mut self, budget: Option<Duration>, stop: impl Fn() -> bool) -> bool {
        let started = Instant::now();
        let mut done = self.code.spans.read().unwrap_or_else(PoisonError::into_inner).len();
        while done < self.code.lines.len() {
            if stop() || budget.is_some_and(|budget| started.elapsed() >= budget) {
                return false;
            }
            let rest = &self.text[self.offset..];
            let whole = rest.split_inclusive('\n').next().unwrap_or_default();
            let line = whole.lines().next().unwrap_or_default();
            let shown = shown_part(line);
            let mut spans =
                if shown.len() < line.len() { self.highlighter.cut_line(shown) } else { self.highlighter.line(line) };
            let tabs = expand_tabs(shown).1;
            if !tabs.is_empty() {
                let moved = |at: usize| {
                    at + tabs.iter().take_while(|(tab, _)| *tab < at).map(|(_, extra)| extra).sum::<usize>()
                };
                for (range, _) in &mut spans {
                    *range = moved(range.start)..moved(range.end);
                }
            }
            self.code.spans.write().unwrap_or_else(PoisonError::into_inner).push(spans);
            self.offset += whole.len();
            done += 1;
        }
        true
    }

    /// Highlight the rest, for as long as a preview still holds the text. Returns whether it got to the end.
    pub fn finish(mut self) -> bool {
        let code = Arc::downgrade(&self.code);
        // One of them is this task's own.
        self.run(None, || code.strong_count() == 1)
    }
}

fn shown_part(line: &str) -> &str {
    // Bytes are at least as many as characters, so most lines skip the count.
    if line.len() <= MAX_LINE_CHARS {
        return line;
    }
    line.char_indices().nth(MAX_LINE_CHARS).map_or(line, |(end, _)| &line[..end])
}

/// `line` with its tabs as spaces up to the next tab stop, and each tab's offset in `line`
/// with the bytes it gained.
fn expand_tabs(line: &str) -> (String, Vec<(usize, usize)>) {
    if !line.contains('\t') {
        return (line.to_owned(), Vec::new());
    }
    let (mut out, mut tabs, mut column) = (String::with_capacity(line.len() + 16), Vec::new(), 0);
    for (at, c) in line.char_indices() {
        if c == '\t' {
            let width = TAB - column % TAB;
            out.extend(std::iter::repeat_n(' ', width));
            tabs.push((at, width - 1));
            column += width;
        } else {
            out.push(c);
            column += char_columns(c);
        }
    }
    (out, tabs)
}

fn columns(line: &str) -> usize {
    if line.is_ascii() { line.len() } else { line.chars().map(char_columns).sum() }
}

/// Roughly: East Asian text and emoji take two columns. A wrong guess only wraps a line.
fn char_columns(c: char) -> usize {
    match c as u32 {
        0x1100..=0x115f | 0x2e80..=0xa4cf | 0xac00..=0xd7a3 | 0xf900..=0xfaff | 0xfe30..=0xfe6f | 0xff00..=0xff60 => 2,
        0x1f300.. => 2,
        _ => 1,
    }
}

/// The size at which `columns` of text and the line numbers fit `width`, in quarter points
/// between the smallest and the full size.
fn fitted_size(width: f32, columns: usize, digits: usize, advance_per_point: f32) -> f32 {
    // One point spare, so a line that fits exactly does not wrap over a rounding error.
    let room = width - 2. * PADDING - GUTTER_GAP - 1.;
    let size = room / ((columns + digits) as f32 * advance_per_point);
    ((size * 4.).floor() / 4.).clamp(SMALLEST_SIZE, FULL_SIZE)
}

/// Where one box is scrolled to, kept apart for the wrapped and the sideways layout.
#[derive(Clone)]
struct Scroll {
    wrapped: ListState,
    unwrapped: UniformListScrollHandle,
    /// The layout drawn last, to keep the top line when the setting changes.
    fit: Rc<Cell<Option<bool>>>,
}

impl Scroll {
    fn new(code: &Code) -> Self {
        let scroll = Self {
            wrapped: ListState::new(code.rows(), ListAlignment::Top, px(OVERDRAW)),
            unwrapped: UniformListScrollHandle::new(),
            fit: Rc::default(),
        };
        if let Some(hit) = code.hit {
            // An excerpt that fits is shown whole; otherwise it opens at the hit.
            scroll.wrapped.scroll_to(ListOffset { item_ix: hit, offset_in_item: px(0.) });
            scroll.unwrapped.scroll_to_item(hit, ScrollStrategy::Center);
        }
        scroll
    }

    /// Carry the top line over when the other layout takes the box.
    fn switch_to(&self, fit: bool) {
        let Some(before) = self.fit.replace(Some(fit)).filter(|before| *before != fit) else { return };
        if before {
            self.unwrapped.scroll_to_item_strict(self.wrapped.logical_scroll_top().item_ix, ScrollStrategy::Top);
        } else {
            self.wrapped.scroll_to(ListOffset { item_ix: self.top_unwrapped(), offset_in_item: px(0.) });
        }
    }

    /// The line at the top, and how far into it the box starts.
    fn top(&self) -> ListOffset {
        if self.fit.get() == Some(false) {
            ListOffset { item_ix: self.top_unwrapped(), offset_in_item: px(0.) }
        } else {
            self.wrapped.logical_scroll_top()
        }
    }

    fn resume(&self, top: ListOffset) {
        if top.item_ix < self.wrapped.item_count() {
            self.wrapped.scroll_to(top);
            self.unwrapped.scroll_to_item_strict(top.item_ix, ScrollStrategy::Top);
        }
    }

    fn top_unwrapped(&self) -> usize {
        let state = self.unwrapped.0.borrow();
        let rows = self.wrapped.item_count();
        let Some(size) = state.last_item_size.filter(|size| rows > 0 && size.contents.height > px(0.)) else {
            return 0;
        };
        let row = size.contents.height / rows as f32;
        ((-state.base_handle.offset().y / row).max(0.) as usize).min(rows.saturating_sub(1))
    }

    /// The offset (0 at the start, growing) and its maximum, sideways and down.
    fn position(&self) -> [(Pixels, Pixels); 2] {
        if self.fit.get() == Some(false) {
            let handle = self.unwrapped.0.borrow().base_handle.clone();
            let (offset, max) = (handle.offset(), handle.max_offset());
            [(-offset.x, max.x), (-offset.y, max.y)]
        } else {
            let offset = self.wrapped.scroll_px_offset_for_scrollbar();
            [(px(0.), px(0.)), (-offset.y, self.wrapped.max_offset_for_scrollbar().y)]
        }
    }

    /// Whether a wheel turn by `delta` moves the text in the direction it mostly points.
    fn takes(&self, delta: gpui::Point<Pixels>) -> bool {
        let [x, y] = self.position();
        let (delta, (offset, max)) = if delta.x.abs() > delta.y.abs() { (delta.x, x) } else { (delta.y, y) };
        // Half a point of slack: offsets are sums of fractional row heights.
        if delta > px(0.) { offset > px(0.5) } else { delta < px(0.) && offset < max - px(0.5) }
    }

    fn page(&self, down: bool) {
        if self.fit.get() == Some(false) {
            let handle = self.unwrapped.0.borrow().base_handle.clone();
            let distance = page_length(handle.bounds().size.height);
            let mut offset = handle.offset();
            let target = if down { offset.y - distance } else { offset.y + distance };
            offset.y = target.clamp(-handle.max_offset().y.max(px(0.)), px(0.));
            handle.set_offset(offset);
        } else {
            let distance = page_length(self.wrapped.viewport_bounds().size.height);
            self.wrapped.scroll_by(if down { distance } else { -distance });
        }
    }
}

/// A page keeps about two lines of the last one, and stays on rows that are measured.
fn page_length(viewport: Pixels) -> Pixels {
    (viewport - px(32.)).clamp(px(16.), px(OVERDRAW - 100.))
}

/// Which box shows the text. Gallery's cell and the right sidebar can show the same file
/// at once, each at its own size and scrolled on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Pane,
    Gallery,
}

/// Where a text was scrolled to in each box, kept while its file is read again.
#[derive(Clone, Copy)]
pub struct Tops {
    pane: ListOffset,
    gallery: ListOffset,
}

/// A preview's text on the main thread: the lines and where each box is scrolled to.
#[derive(Clone)]
pub struct CodeView {
    code: Arc<Code>,
    pane: Scroll,
    gallery: Scroll,
}

impl CodeView {
    pub fn new(code: Arc<Code>) -> Self {
        Self { pane: Scroll::new(&code), gallery: Scroll::new(&code), code }
    }

    fn scroll(&self, place: Place) -> &Scroll {
        match place {
            Place::Pane => &self.pane,
            Place::Gallery => &self.gallery,
        }
    }

    pub fn tops(&self) -> Tops {
        Tops { pane: self.pane.top(), gallery: self.gallery.top() }
    }

    /// Go back to where an earlier read of the same file was scrolled to.
    pub fn resume(&self, tops: Tops) {
        self.pane.resume(tops.pane);
        self.gallery.resume(tops.gallery);
    }

    /// Scroll one page down or up.
    pub fn page(&self, place: Place, down: bool) {
        self.scroll(place).page(down);
    }

    /// A search hit's line number and the lines shown around it.
    #[cfg(test)]
    pub fn hit(&self) -> Option<(u64, String)> {
        let lines: Vec<&str> = self.code.lines.iter().map(|line| line.as_ref()).collect();
        self.code.hit.map(|hit| (self.code.first_line + hit as u64, lines.join("\n")))
    }

    #[cfg(test)]
    pub fn line_count(&self) -> usize {
        self.code.lines.len()
    }

    /// Whether every line has its colours.
    #[cfg(test)]
    pub fn is_colored(&self) -> bool {
        self.code.spans.read().unwrap().len() == self.code.lines.len()
    }

    /// The offset down the text, in points.
    #[cfg(test)]
    pub fn offset(&self, place: Place) -> Pixels {
        self.scroll(place).position()[1].0
    }

    /// The offset sideways, in points.
    #[cfg(test)]
    pub fn sideways(&self, place: Place) -> Pixels {
        self.scroll(place).position()[0].0
    }

    /// The bordered box with the text. `height` `None` fills the space a flex column leaves.
    pub fn render(&self, place: Place, theme: &Theme, height: Option<Pixels>) -> Stateful<Div> {
        let (code, scroll) = (self.code.clone(), self.scroll(place).clone());
        let look = Look::new(theme);
        div()
            .id("preview-code")
            .debug_selector(move || if place == Place::Gallery { "gallery-code" } else { "preview-code" }.into())
            .role(Role::Group)
            .aria_label("Text preview")
            .when_some(height, |box_, height| box_.h(height))
            .when(height.is_none(), |box_| box_.flex_1().min_h_0())
            .relative()
            .rounded_md()
            .border_1()
            .border_color(color(theme.role("border")))
            .bg(color(theme.role("bg-inset")))
            .overflow_hidden()
            .font_family(FONT)
            .child(keep_wheel(scroll.clone()))
            .child(container_query(move |size, window, cx| {
                let fit = cx.global::<Ui>().settings.preview_fit_text;
                scroll.switch_to(fit);
                rows(code, &scroll, fit, size.width, look, window)
            }))
    }
}

/// The pane around the box scrolls too, and GPUI hands a wheel turn to both. While the
/// text can move that way the turn is the text's alone; at its end the pane takes over.
fn keep_wheel(scroll: Scroll) -> impl IntoElement {
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            // Decided before the text moves, acted on after: listeners bubble from the
            // last one painted, which is the text's, to the pane's.
            let keep = Cell::new(false);
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| match phase {
                DispatchPhase::Capture => {
                    let delta = event.delta.pixel_delta(window.line_height());
                    keep.set(hitbox.should_handle_scroll(window) && scroll.takes(delta));
                }
                DispatchPhase::Bubble => {
                    if keep.take() {
                        cx.stop_propagation();
                    }
                }
            });
        },
    )
    .absolute()
    .inset_0()
}

/// The colours a row needs, read from the theme once per frame.
#[derive(Clone, Copy)]
struct Look {
    kinds: [Hsla; Kind::ALL.len()],
    number: gpui::Rgba,
    hit: gpui::Rgba,
}

impl Look {
    fn new(theme: &Theme) -> Self {
        Self {
            kinds: Kind::ALL.map(|kind| color(theme.role(kind.role())).into()),
            number: color(theme.role("fg-subtle")),
            hit: color_alpha(theme.role("accent"), 0x1a),
        }
    }
}

fn rows(code: Arc<Code>, scroll: &Scroll, fit: bool, width: Pixels, look: Look, window: &Window) -> gpui::AnyElement {
    let text_system = window.text_system();
    let font = text_system.resolve_font(&gpui::font(FONT));
    let advance = text_system.em_advance(font, px(1.)).map_or(0.602, f32::from);
    let size = if fit && code.fit_columns > 0 {
        fitted_size(width.into(), code.fit_columns, code.digits(), advance)
    } else {
        FULL_SIZE
    };
    let gutter = px((code.digits() as f32 * size * advance).ceil());
    let (count, widest) = (code.rows(), code.widest);
    // Each row sets the size: the lists lay rows out without their own text style.
    let row = move |index: usize| row(&code, index, gutter, fit, &look).text_size(px(size));
    if fit {
        list(scroll.wrapped.clone(), move |index, _, _| row(index).into_any_element())
            .size_full()
            .py(px(PADDING))
            .into_any_element()
    } else {
        uniform_list("preview-code-lines", count, move |range, _, _| range.map(&row).collect())
            .track_scroll(&scroll.unwrapped)
            .with_width_from_item(Some(widest))
            .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
            .size_full()
            .py(px(PADDING))
            .into_any_element()
    }
}

/// One numbered line, its tokens in the syntax roles. A search hit's line gets the accent
/// wash; an excerpt's numbers start where the file's line does.
fn row(code: &Code, index: usize, gutter: Pixels, wrap: bool, look: &Look) -> Div {
    let Some(line) = code.lines.get(index) else {
        return div().px(px(PADDING)).text_color(look.number).whitespace_nowrap().children(code.note.clone());
    };
    let runs = code
        .spans(index)
        .into_iter()
        .map(|(range, kind)| (range, HighlightStyle { color: Some(look.kinds[kind as usize]), ..Default::default() }));
    div()
        .debug_selector(move || format!("preview-code-line-{index}"))
        .when(wrap, |row| row.w_full())
        .when(!wrap, |row| row.min_w_full())
        .px(px(PADDING))
        .flex()
        .gap(px(GUTTER_GAP))
        .when(code.hit == Some(index), |row| row.bg(look.hit))
        .child(
            div()
                .w(gutter)
                .flex_none()
                .whitespace_nowrap()
                .text_right()
                .text_color(look.number)
                .child(format!("{}", code.first_line + index as u64)),
        )
        .child(
            div()
                .when(wrap, |text| text.flex_1().min_w_0())
                .when(!wrap, |text| text.flex_none().whitespace_nowrap())
                .child(StyledText::new(line.clone()).with_highlights(runs)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, text: &str) -> (Arc<Code>, Option<Pending>) {
        Code::file(Path::new(name), text.into(), false)
    }

    #[test]
    fn the_size_shrinks_to_the_longest_line_and_stops_at_eight() {
        assert_eq!(fitted_size(300., 20, 2, 0.6), 11., "short lines keep the full size");
        let size = fitted_size(300., 50, 2, 0.6);
        assert!((8. ..11.).contains(&size), "{size}");
        assert!(52. * 0.6 * size + 2. * PADDING + GUTTER_GAP <= 300., "the line fits at {size}");
        assert_eq!(fitted_size(300., 90, 2, 0.6), 8., "a longer one wraps at the smallest size");
    }

    #[test]
    fn one_absurd_line_does_not_shrink_the_rest() {
        let (code, _) = file("a.json", &format!("{{\n{}\n}}", "x".repeat(MAX_FIT_COLUMNS + 1)));
        assert_eq!(code.fit_columns, 1);
        assert_eq!(code.widest, 1, "the sideways scroll still reaches its end");
        assert_eq!(file("a.json", &"x".repeat(900)).0.fit_columns, 0, "nothing to fit: the full size");
    }

    #[test]
    fn a_huge_line_and_too_many_lines_are_cut() {
        let (code, pending) = file("a.json", &format!("[\"{}\"]\n{{\"a\": 1}}", "é".repeat(MAX_LINE_CHARS)));
        assert_eq!(code.lines[0].chars().count(), MAX_LINE_CHARS + 1);
        assert!(code.lines[0].ends_with('…'));
        assert!(pending.expect("JSON").finish());
        assert_eq!(code.spans(1)[0], (1..4, Kind::Key), "the line after a cut one is still highlighted right");

        let (code, _) = file("a.txt", &"\n".repeat(MAX_LINES + 5));
        assert_eq!(code.lines.len(), MAX_LINES);
        assert_eq!(code.rows(), MAX_LINES + 1, "a last row says so");
    }

    #[test]
    fn tabs_become_spaces_and_the_colors_move_with_them() {
        let (code, pending) = file("main.go", "\tx\t:= \"s\" // c");
        assert_eq!(code.lines[0], "    x   := \"s\" // c");
        assert!(pending.expect("Go").finish());
        let colored: Vec<_> = code.spans(0).into_iter().map(|(range, kind)| (&code.lines[0][range], kind)).collect();
        assert!(colored.contains(&("\"s\"", Kind::Str)), "{colored:?}");
        assert!(colored.contains(&("// c", Kind::Comment)), "{colored:?}");
    }

    #[test]
    fn highlighting_stops_and_goes_on_where_it_stopped() {
        let (code, pending) = file("lib.rs", "/* a\nb\nc */\nfn f() {}\r\nlet x = 1;");
        let mut pending = pending.expect("Rust");
        assert!(!pending.run(None, || true));
        let calls = Cell::new(0);
        assert!(!pending.run(None, || calls.replace(calls.get() + 1) == 2));
        assert_eq!(code.spans.read().unwrap().len(), 2);
        assert!(pending.run(None, || false));
        assert_eq!(code.spans(2), [(0..4, Kind::Comment)]);
        assert_eq!(code.spans(3)[0], (0..2, Kind::Keyword));
        assert_eq!(code.spans(4).len(), 2, "a CRLF line above shifts nothing");

        let (code, pending) = file("lib.rs", "fn f() {}");
        drop(code);
        assert!(!pending.expect("Rust").finish(), "no preview shows the text any more");
    }

    #[test]
    fn an_excerpt_keeps_the_files_numbers() {
        let excerpt = crow_core::Excerpt { first_line: 98, text: "a\nb\nc".into(), hit: 99 };
        let (code, _) = Code::excerpt(Path::new("a.txt"), &excerpt);
        assert_eq!((code.first_line, code.hit, code.digits()), (98, Some(1), 3));
    }
}
