//! Two browsers share the window chrome. Only explicit focus changes retarget it.
use super::*;
use crate::actions::{CopyToOtherPane, FocusOtherPane, MoveToOtherPane, OpenOnRight, SwapPanes, ToggleSplit};
use crow_core::motion::{self, Effective, PaneOffset, ms};
use gpui::Pixels;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Motion {
    owner: Option<crow_core::TabId>,
    opening: Option<Instant>,
    closing: Option<Closing>,
    reset: PaneOffset,
    focus: PaneOffset,
    swap: PaneOffset,
}

struct Closing {
    started: Instant,
    pane: Entity<Pane>,
    right: bool,
    share: f32,
}

fn progress(start: Instant, mode: Effective, duration: u64) -> f32 {
    motion::navigation_progress(mode, start, crate::clock::now(), duration).unwrap_or(1.)
}

impl Motion {
    fn accent(&self, mode: Effective, right: bool) -> f32 {
        f32::from(right) + self.focus.sample(mode, crate::clock::now())
    }

    fn clear(&mut self, cx: &mut App) {
        if let Some(exit) = self.closing.take() {
            exit.pane.update(cx, |pane, cx| pane.release_listings(cx));
        }
        *self = Self::default();
    }
}

pub(super) struct Resize {
    origin: Pixels,
    left: Pixels,
    available: Pixels,
}

fn left_width(available: Pixels, requested: Pixels) -> Pixels {
    let minimum = px(130.).min(available * 0.5);
    requested.clamp(minimum, available - minimum)
}

impl CrowWindow {
    // A transition belongs to the action that started it. Never replay it on
    // returning to a tab, or leave a closed browser holding a large listing.
    pub(super) fn advance_split_motion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.split_motion.owner.is_none() {
            return;
        }
        let mode = cx.global::<Ui>().feedback.mode;
        let m = &self.split_motion;
        if m.owner != self.active_tab_id() || self.search.is_some() || mode == Effective::Off {
            self.split_motion.clear(cx);
            self.split_drag = None;
            return;
        }
        let m = &mut self.split_motion;
        m.opening = m.opening.filter(|t| progress(*t, mode, ms::PANE_SLIDE) < 1.);
        let now = crate::clock::now();
        if mode != Effective::Full {
            m.reset = PaneOffset::default();
        }
        if let Some(exit) = &m.closing
            && progress(exit.started, mode, ms::PANE_SLIDE) >= 1.
        {
            m.clear(cx);
        }
        if m.opening.is_some()
            || m.closing.is_some()
            || [m.focus, m.reset, m.swap].iter().any(|offset| offset.sample(mode, now) != 0.)
        {
            window.request_animation_frame();
        } else {
            *m = Motion::default();
        }
    }

    fn move_accent(&mut self, swapping: bool, cx: &App) {
        let mode = cx.global::<Ui>().feedback.mode;
        let right = self.tabs.active().iter().next() != Some(self.pane());
        let now = crate::clock::now();
        self.split_motion.owner = self.active_tab_id();
        let m = &mut self.split_motion;
        let from = m.accent(mode, right);
        m.focus = PaneOffset::new(now, from - f32::from(!right), if swapping { ms::REORDER } else { ms::PANE_FOCUS });
        if swapping {
            m.swap.reverse(mode, now, ms::REORDER);
        }
    }

    pub(super) fn browser_at(&self, point: gpui::Point<Pixels>, cx: &App) -> &Entity<Pane> {
        let focused = self.pane();
        if let Some(other) = self.tabs.active().other().filter(|_| self.search.is_none())
            && (other.read(cx).contains_point(point)
                // Shared chrome, including drag Back, continues the current spring chain.
                || (self.drag_pane.as_ref() == Some(other) && !focused.read(cx).contains_point(point)))
        {
            return other;
        }
        focused
    }

    fn browser_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_tip(cx);
        self.sync_tab_activity(cx);
        self.announce_active_scope(cx);
        self.focus_center(window, cx);
        cx.notify();
    }

    pub(super) fn keep_focused(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.split_drag = None;
        let right = self.tabs.active().iter().next() == Some(self.pane());
        let mode = cx.global::<Ui>().feedback.mode;
        let share = self.tabs.active().left_share() + self.split_motion.reset.sample(mode, crate::clock::now());
        let opened = if mode == Effective::Full {
            self.split_motion.opening.map_or(1., |t| progress(t, mode, ms::PANE_SLIDE))
        } else {
            1.
        };
        self.split_motion.clear(cx);
        if let Some(closed) = self.tabs.active_mut().unsplit() {
            if mode == Effective::Off {
                closed.update(cx, |pane, cx| pane.release_listings(cx));
            } else {
                closed.update(cx, |pane, cx| pane.set_tab_active(false, cx));
                self.split_motion.owner = self.active_tab_id();
                self.split_motion.closing = Some(Closing {
                    started: crate::clock::now(),
                    pane: closed,
                    right,
                    share: if right { (1. - share) * opened } else { 1. - (1. - share) * opened },
                });
            }
            self.browser_changed(window, cx);
        }
    }

    fn add_right(
        &mut self,
        dir: PathBuf,
        selection: Vec<PathBuf>,
        top_row: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.split_motion.clear(cx);
        self.split_motion.owner = self.active_tab_id();
        self.split_motion.opening = Some(crate::clock::now());
        let pane = self.make_browser(dir, window, cx);
        pane.update(cx, |pane, cx| pane.initial_selection(selection, top_row, cx));
        self.tabs.active_mut().split(pane).expect("single browser");
        self.browser_changed(window, cx);
    }

    pub(super) fn toggle_split(&mut self, _: &ToggleSplit, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() || self.search.is_some() {
            return;
        }
        if self.tabs.active().other().is_some() {
            self.keep_focused(window, cx);
        } else {
            let source = self.pane().read(cx);
            if source.location().as_folder().is_none() {
                return;
            }
            let mut paths = source.selected_paths(cx);
            // The folder selection API leaves its cursor on the last toggled path.
            if let Some(cursor) = source.selection_cursor(cx)
                && let Some(index) = paths.iter().position(|p| p == &cursor)
            {
                let last = paths.len() - 1;
                paths.swap(index, last);
            }
            self.add_right(source.current_dir(cx), paths, source.split_top_row(cx), window, cx);
        }
    }

    pub(super) fn focus_other_pane(&mut self, _: &FocusOtherPane, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() || self.search.is_some() || self.tabs.active().other().is_none() {
            return;
        }
        self.pane().update(cx, |pane, cx| pane.cancel_marquee(cx));
        self.move_accent(false, cx);
        self.tabs.active_mut().focus_other();
        self.browser_changed(window, cx);
    }

    pub(super) fn swap_panes(&mut self, _: &SwapPanes, _: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() || self.search.is_some() {
            return;
        }
        if self.tabs.active().other().is_none() {
            return;
        }
        self.move_accent(true, cx);
        self.tabs.active_mut().swap();
        cx.notify();
    }

    pub(super) fn open_on_right(&mut self, _: &OpenOnRight, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() || self.active_search(cx).is_some() {
            return;
        }
        let source = self.pane().read(cx);
        if source.in_trash() || source.text_focused(window, cx) {
            return;
        }
        let Some(entry) = source.cursor_entry(cx) else { return };
        let folder = entry.is_dir && !entry.is_package();
        let Some(right) = self.tabs.active().iter().nth(1).cloned() else {
            if folder {
                self.add_right(entry.path, vec![], None, window, cx);
            } else if let Some(parent) = entry.path.parent() {
                self.add_right(parent.to_owned(), vec![entry.path], None, window, cx);
            }
            return;
        };
        if right != *self.pane() {
            self.focus_other_pane(&FocusOtherPane, window, cx);
        } else if !folder && entry.path.parent() == Some(&source.current_dir(cx)) {
            return;
        }
        right.update(cx, |pane, cx| {
            if folder {
                pane.open_from_sidebar(entry.path, cx);
            } else {
                pane.reveal(entry.path, cx);
            }
        });
        self.focus_center(window, cx);
        cx.notify();
    }

    pub(super) fn copy_to_other_pane(&mut self, _: &CopyToOtherPane, window: &mut Window, cx: &mut Context<Self>) {
        self.transfer(false, window, cx);
    }

    pub(super) fn move_to_other_pane(&mut self, _: &MoveToOtherPane, window: &mut Window, cx: &mut Context<Self>) {
        self.transfer(true, window, cx);
    }

    fn transfer(&mut self, moving: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() || self.active_search(cx).is_some() {
            return;
        }
        let Some(other) = self.tabs.active().other() else { return };
        let source = self.pane().read(cx);
        let target = other.read(cx);
        if source.in_trash() || source.text_focused(window, cx) || target.location().as_folder().is_none() {
            return;
        }
        let into = target.current_dir(cx);
        let paths: Arc<[PathBuf]> = source.selected_paths(cx).into();
        if paths.is_empty() || paths.iter().all(|p| p.parent() == Some(&into)) {
            return;
        }
        let request = if moving { Request::Move { paths, into } } else { Request::Copy { paths, into } };
        self.run_request(request, window, cx);
    }

    pub(super) fn resize_pair(&mut self, x: Pixels, cx: &mut Context<Self>) {
        if let Some(drag) = &self.split_drag {
            let left = left_width(drag.available, drag.left + (x - drag.origin));
            self.tabs.active_mut().resize(left / drag.available);
            cx.notify();
        }
    }

    pub(super) fn render_browsers(&self, width: Pixels, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.tabs.active().other().is_none() {
            if let Some(exit) = &self.split_motion.closing {
                return self.render_closing(width, exit, cx);
            }
            self.pane().update(cx, |pane, _| pane.set_content_width(width, false));
            return div().flex_1().min_w_0().h_full().child(self.pane().clone()).into_any_element();
        }
        self.render_pair(width, cx)
    }

    fn render_closing(&self, width: Pixels, exit: &Closing, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mode = cx.global::<Ui>().feedback.mode;
        let fade = 1. - progress(exit.started, mode, ms::PANE_SLIDE);
        let old = width.max(px(1.)) * exit.share;
        let inset = if mode == Effective::Full { px(28.) * fade } else { px(0.) };
        let space = if mode == Effective::Full { old * fade } else { px(0.) };
        self.pane().update(cx, |pane, _| pane.set_content_width(width - space, false));
        let survivor = div()
            .id("remaining-pane")
            .debug_selector(|| "remaining-pane".into())
            .pt(inset)
            .flex_1()
            .min_w_0()
            .h_full()
            .child(self.pane().clone());
        let leaving = div()
            .absolute()
            .top_0()
            .bottom_0()
            .when_else(exit.right, |d| d.right_0(), |d| d.left_0())
            .w(if mode == Effective::Full { space } else { old })
            .overflow_hidden()
            .opacity(fade)
            .bg(color(cx.global::<Ui>().theme.role("bg")))
            .child(
                div()
                    .w(old)
                    .h_full()
                    .pt(if mode == Effective::Full { inset } else { px(28.) })
                    .child(exit.pane.clone()),
            )
            // A departing list no longer accepts commands or pointer input.
            .child(div().absolute().inset_0().occlude());
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .overflow_hidden()
            .when_else(exit.right, |d| d.pr(space), |d| d.pl(space))
            .child(survivor)
            .child(leaving)
            .into_any_element()
    }

    fn render_pair(&self, width: Pixels, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mode = cx.global::<Ui>().feedback.mode;
        let m = &self.split_motion;
        let pair = self.tabs.active();
        let available = (width - px(7.)).max(px(1.));
        let open = m.opening.map_or(1., |t| progress(t, mode, ms::PANE_SLIDE));
        let target = left_width(available, available * (pair.left_share() + m.reset.sample(mode, crate::clock::now())));
        let left = if mode == Effective::Full { available - (available - target) * open } else { target };
        let header_height = if mode == Effective::Full { px(28.) * open } else { px(28.) };
        let swap = m.swap.sample(mode, crate::clock::now());
        let focus_right = pair.iter().next() != Some(pair.focused());
        let focus = m.accent(mode, focus_right);
        let theme = cx.global::<Ui>().theme.clone();
        let line = crate::style::hairline(&theme);
        let accent = color(theme.role("accent"));
        let hover = color(theme.role("surface-raised"));
        let mut row = div().relative().flex().flex_1().min_w_0().h_full().overflow_hidden();
        for (index, pane) in pair.iter().enumerate() {
            let right = index == 1;
            let width = if right { available - left } else { left };
            if right {
                row = row.child(
                    div()
                        .id("pane-divider")
                        .debug_selector(|| "pane-divider".into())
                        .role(Role::Splitter)
                        .aria_label("Resize panes")
                        .w(px(7.))
                        .h_full()
                        .flex_none()
                        .flex()
                        .justify_center()
                        .cursor(CursorStyle::ResizeLeftRight)
                        .hover(move |s| s.bg(accent.opacity(0.25)))
                        .child(div().w(px(1.)).h_full().bg(line))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                                if event.click_count > 1 {
                                    this.split_drag = None;
                                    this.split_motion.owner = this.active_tab_id();
                                    this.split_motion.reset =
                                        PaneOffset::new(crate::clock::now(), left / available - 0.5, ms::PANE_SLIDE);
                                    this.tabs.active_mut().resize(0.5);
                                    cx.notify();
                                } else {
                                    // Catch a moving divider at the point where it was grabbed.
                                    if this.split_motion.opening.take().is_some()
                                        || this.split_motion.reset.sample(mode, crate::clock::now()) != 0.
                                    {
                                        this.tabs.active_mut().resize(left_width(available, left) / available);
                                        this.split_motion.reset = PaneOffset::default();
                                    }
                                    this.split_drag = Some(Resize { origin: event.position.x, left, available });
                                }
                                cx.stop_propagation();
                            }),
                        ),
                );
            }
            let content_width = if right { available - target } else { width };
            pane.update(cx, |pane, _| pane.set_content_width(content_width, true));
            let focused = pane == pair.focused();
            let title = self.location_name(pane.read(cx).location(), cx);
            let id = if right { "right-pane" } else { "left-pane" };
            let close = if right { "close-right-pane" } else { "close-left-pane" };
            let side = if right { "right" } else { "left" };
            let target = pane.clone();
            let closing = pane.clone();
            let header = div()
                .id(if right { "right-heading" } else { "left-heading" })
                .role(Role::Button)
                .aria_label(format!("Focus {side} pane, {title}"))
                .flex()
                .items_center()
                .h(header_height)
                .overflow_hidden()
                .flex_none()
                .pl(px(9.))
                .pr(px(3.))
                .border_b_2()
                .border_color(line)
                .text_size(px(12.))
                .text_color(color(theme.role(if focused { "fg" } else { "fg-muted" })))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .when(swap > 0. && mode == Effective::Full, |d| d.opacity(0.))
                        .child(title),
                )
                .child(
                    div()
                        .id(close)
                        .debug_selector(move || close.into())
                        .role(Role::Button)
                        .aria_label(format!("Close {side} pane"))
                        .flex_none()
                        .size(px(20.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .hover(move |s| s.bg(hover))
                        .child("×")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.tabs.active().other().is_some() {
                                if this.pane() == &closing {
                                    this.tabs.active_mut().focus_other();
                                }
                                this.keep_focused(window, cx);
                            }
                            cx.stop_propagation();
                        })),
                );
            row = row.child(
                div()
                    .id(id)
                    .debug_selector(move || id.into())
                    .role(Role::Group)
                    .aria_label(format!("{side} pane"))
                    .w(width)
                    .h_full()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .capture_any_mouse_down(cx.listener(move |this, _, window, cx| {
                        if this.pane() != &target {
                            this.focus_other_pane(&FocusOtherPane, window, cx);
                        }
                    }))
                    .opacity(if right { open } else { 1. })
                    .child(header)
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w(content_width)
                            .overflow_hidden()
                            .opacity(1. - 0.55 * swap)
                            .child(pane.clone()),
                    ),
            );
        }
        let offset = left + px(7.);
        if swap > 0. && mode == Effective::Full {
            // Keep the close controls in place. Dim the labels where their paths cross.
            for (i, pane) in pair.iter().enumerate() {
                let at = if i == 0 { swap } else { 1. - swap };
                let title = self.location_name(pane.read(cx).location(), cx);
                row = row.child(
                    div()
                        .absolute()
                        .top_0()
                        .left(offset * at)
                        .pl(px(9.))
                        .h(px(26.))
                        .w((left * (1. - at) + (available - left) * at - px(24.)).max(px(0.)))
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .text_color(color(theme.role(if pane == pair.focused() { "fg" } else { "fg-muted" })))
                        .opacity((2. * at - 1.).abs())
                        .child(div().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(title)),
                );
            }
        }
        let rule = |at: f32, opacity: f32| {
            div()
                .absolute()
                .top(header_height - px(2.))
                .left(offset * at)
                .w(left * (1. - at) + (available - left) * at)
                .h(px(2.))
                .bg(accent)
                .opacity(opacity)
        };
        if mode == Effective::Low {
            row = row.child(rule(0., 1. - focus)).child(rule(1., focus * open));
        } else {
            row = row.child(rule(focus, open).id("pane-accent").debug_selector(|| "pane-accent".into()));
        }
        row.into_any_element()
    }
}
