//! Two browsers share the window chrome. Only explicit focus changes retarget it.
use super::*;
use crate::actions::{CopyToOtherPane, FocusOtherPane, MoveToOtherPane, OpenOnRight, SwapPanes, ToggleSplit};
use gpui::Pixels;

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
    pub(super) fn browser_at(&self, point: gpui::Point<Pixels>, cx: &App) -> &Entity<Pane> {
        self.tabs
            .active()
            .other()
            .filter(|other| self.search.is_none() && other.read(cx).contains_point(point))
            .unwrap_or_else(|| self.pane())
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
        if let Some(closed) = self.tabs.active_mut().unsplit() {
            closed.update(cx, |pane, cx| pane.release_listings(cx));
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
        self.tabs.active_mut().focus_other();
        self.browser_changed(window, cx);
    }

    pub(super) fn swap_panes(&mut self, _: &SwapPanes, _: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() || self.search.is_some() {
            return;
        }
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
        let pair = self.tabs.active();
        if pair.other().is_none() {
            self.pane().update(cx, |pane, _| pane.set_content_width(width, false));
            return div().flex_1().min_w_0().h_full().child(self.pane().clone()).into_any_element();
        }
        let available = (width - px(7.)).max(px(1.));
        let left = left_width(available, available * pair.left_share());
        let theme = cx.global::<Ui>().theme.clone();
        let line = crate::style::hairline(&theme);
        let accent = color(theme.role("accent"));
        let hover = color(theme.role("surface-raised"));
        let mut row = div().flex().flex_1().min_w_0().h_full().overflow_hidden();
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
                                    this.tabs.active_mut().resize(0.5);
                                    cx.notify();
                                } else {
                                    this.split_drag = Some(Resize { origin: event.position.x, left, available });
                                }
                                cx.stop_propagation();
                            }),
                        ),
                );
            }
            pane.update(cx, |pane, _| pane.set_content_width(width, true));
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
                .h(px(28.))
                .flex_none()
                .pl(px(9.))
                .pr(px(3.))
                .border_b_2()
                .border_color(if focused { accent } else { line })
                .text_size(px(12.))
                .text_color(color(theme.role(if focused { "fg" } else { "fg-muted" })))
                .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(title))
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
                    .child(header)
                    .child(div().flex_1().min_h_0().w_full().overflow_hidden().child(pane.clone())),
            );
        }
        row.into_any_element()
    }
}
