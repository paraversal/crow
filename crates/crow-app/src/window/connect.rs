//! Go ▸ Connect to Server…: a sheet with an address field over the favorite and
//! recent servers, and the mount it starts. The system signs in (its own window);
//! Crow only names the server and, once mounted, shows the folder, unless the user
//! has gone on to something else: then the status line says it connected.
//!
//! Keys: in the field, Return connects and Down moves into the list; in the list,
//! Up/Down (j/k with the Vim layer) move and put that server in the field, Return
//! connects, Delete removes a favorite, Up from the first line goes back to the
//! field. Tab cycles field, +, −, list, Cancel, Connect. Esc closes.

use std::path::PathBuf;

use crow_core::ServerAddress;
use crow_macos::MountError;
use gpui::{
    Context, Entity, FocusHandle, FontWeight, IntoElement, Role, ScrollHandle, SharedString, Subscription, Task,
    Window, div, px,
};

use super::*;
use crate::actions::{SheetCancel, SheetConfirm};
use crate::chrome::{self, SheetWidth};
use crate::effects::MountCancel;
use crate::style::{active_selection, color};
use crate::text_input::{TextInput, TextInputEvent};

/// The longest server name the bottom bar shows.
const BAR_NAME: usize = 40;

/// The mount this window is waiting for. Dropping it stops waiting.
pub(super) struct Connecting {
    address: ServerAddress,
    from: View,
    cancel: Option<MountCancel>,
    _task: Task<()>,
}

/// What the window showed when Connect was pressed.
#[derive(PartialEq)]
struct View {
    pane: gpui::EntityId,
    location: crow_core::Location,
    /// The focused folder: column view moves it without changing the location.
    folder: PathBuf,
    /// The search over the pane, and what it was asked.
    search: Option<(gpui::EntityId, String)>,
}

impl Drop for Connecting {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

pub(super) struct ConnectSheet {
    pub(super) input: Entity<TextInput>,
    add: FocusHandle,
    remove: FocusHandle,
    list: FocusHandle,
    /// Cancel and Connect.
    buttons: [FocusHandle; 2],
    /// Keeps the highlighted server in view as the keys move to it.
    scroll: ScrollHandle,
    _subscription: Subscription,
}

impl ConnectSheet {
    pub(super) fn focus_surfaces(&self, cx: &App) -> Vec<FocusHandle> {
        let mut out = vec![self.input.read(cx).focus_handle(cx), self.add.clone(), self.remove.clone()];
        out.push(self.list.clone());
        out.extend(self.buttons.iter().cloned());
        out
    }

    fn typed(&self, cx: &App) -> Option<ServerAddress> {
        ServerAddress::parse(self.input.read(cx).text()).ok()
    }
}

/// The listed servers: favorites, then the recent ones that aren't favorites. The
/// flag says which.
fn servers(cx: &App) -> Vec<(bool, ServerAddress)> {
    let ui = cx.global::<Ui>();
    let favorites = ui.servers.favorites.iter().map(|address| (true, address.clone()));
    let recent = ui.recent_servers.addresses().into_iter().filter(|address| !ui.servers.is_favorite(address));
    favorites.chain(recent.map(|address| (false, address))).collect()
}

/// What the + and − buttons can do with the typed address. A broken
/// `servers.toml` is left alone.
fn favorite_edits(typed: Option<&ServerAddress>, cx: &App) -> (bool, bool) {
    let ui = cx.global::<Ui>();
    match typed {
        Some(address) if ui.file_error("servers.toml").is_none() => {
            let listed = ui.servers.is_favorite(address);
            (!listed, listed)
        }
        _ => (false, false),
    }
}

impl CrowWindow {
    pub(super) fn open_connect_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        let input = cx
            .new(|cx| TextInput::new(String::new(), "smb://server/share", cx).bare().with_aria_label("Server address"));
        let subscription = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            TextInputEvent::Confirmed => this.confirm_connect(window, cx),
            TextInputEvent::Cancelled => this.close_connect_sheet(window, cx),
            // The highlight and the + and − buttons follow the text.
            TextInputEvent::Changed => cx.notify(),
            // The field takes Tab itself; there is nothing to complete here.
            TextInputEvent::CompletionRequested => this.cycle_connect_focus(true, window, cx),
            TextInputEvent::BackspaceAtStart => {}
        });
        window.focus(&input.read(cx).focus_handle(cx), cx);
        self.connect_sheet = Some(ConnectSheet {
            input,
            add: cx.focus_handle(),
            remove: cx.focus_handle(),
            list: cx.focus_handle(),
            buttons: [cx.focus_handle(), cx.focus_handle()],
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        });
        cx.notify();
    }

    fn close_connect_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !retire!(self, cx, connect_sheet) {
            return;
        }
        self.focus_center(window, cx);
        cx.notify();
    }

    /// Connect to what the field says; an address that doesn't read stays to be fixed.
    fn confirm_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = &self.connect_sheet else { return };
        let input = sheet.input.clone();
        match ServerAddress::parse(input.read(cx).text()) {
            Ok(address) => {
                self.close_connect_sheet(window, cx);
                self.connect(address, window, cx);
            }
            Err(why) => {
                crate::operations::message(why, true, cx);
                crate::feedback::refuse(crate::feedback::RefuseTarget::Field(&input), window, cx);
            }
        }
    }

    /// Mount `address`, giving up on any mount this window was still waiting for.
    fn connect(&mut self, address: ServerAddress, window: &mut Window, cx: &mut Context<Self>) {
        self.connecting = None;
        crate::operations::clear_message(cx);
        let from = self.view_now(cx);
        let (report, result) = futures::channel::oneshot::channel();
        let started = crate::effects::effects(cx).mount_server(
            &address.url(),
            Box::new(move |mounted| {
                let _ = report.send(mounted);
            }),
        );
        match started {
            Ok(cancel) => {
                let task = cx.spawn_in(window, async move |this, cx| {
                    let Ok(mounted) = result.await else { return };
                    this.update_in(cx, |this, window, cx| this.mount_finished(mounted, window, cx)).ok();
                });
                self.connecting = Some(Connecting { address, from, cancel: Some(cancel), _task: task });
            }
            Err(error) => connect_failed(&address, error, cx),
        }
        cx.notify();
    }

    fn view_now(&self, cx: &App) -> View {
        let pane = self.pane();
        View {
            pane: pane.entity_id(),
            location: pane.read(cx).location().clone(),
            folder: pane.read(cx).current_dir(cx),
            search: self.search.as_ref().map(|search| (search.entity_id(), search.read(cx).query_text(cx))),
        }
    }

    /// Whether showing another folder now would move the user from where they
    /// were, or take the keys from something they opened or are typing in.
    fn may_show(&self, from: &View, window: &Window, cx: &App) -> bool {
        *from == self.view_now(cx)
            && !self.overlay_open()
            && self.path_edit.is_none()
            && (self.search.is_some() || !self.pane().read(cx).text_focused(window, cx))
    }

    fn mount_finished(&mut self, mounted: Result<PathBuf, MountError>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut connecting) = self.connecting.take() else { return };
        // It reported: there is nothing left to cancel.
        connecting.cancel = None;
        let address = connecting.address.clone();
        match mounted {
            Ok(folder) => {
                ui::record_server(&address, cx);
                ui::refresh_volumes(cx);
                if self.may_show(&connecting.from, window, cx) {
                    if self.search.is_some() {
                        self.close_search(window, cx);
                    }
                    self.focus_center(window, cx);
                    self.pane().update(cx, |pane, cx| pane.navigate(folder, cx));
                } else {
                    let name = crate::style::display_text(&address.short()).into_owned();
                    crate::operations::message(format!("Connected to “{name}”"), false, cx);
                }
            }
            Err(error) => connect_failed(&address, error, cx),
        }
        cx.notify();
    }

    /// Stop waiting for the server; false when nothing was.
    pub(super) fn cancel_connect(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = self.connecting.take().is_some();
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    /// The bottom bar's line while a server is being mounted.
    pub(super) fn connecting_label(&self) -> Option<SharedString> {
        let name = crate::style::display_text(&self.connecting.as_ref()?.address.short()).into_owned();
        let shown: String = name.chars().take(BAR_NAME).collect();
        Some(format!("Connecting to {shown}…").into())
    }

    /// + or −: list the typed address as a favorite, or take it off.
    fn set_typed_favorite(&mut self, favorite: bool, cx: &mut Context<Self>) {
        let Some(address) = self.connect_sheet.as_ref().and_then(|sheet| sheet.typed(cx)) else { return };
        let (can_add, can_remove) = favorite_edits(Some(&address), cx);
        if if favorite { can_add } else { can_remove } {
            ui::set_favorite_server(address, favorite, cx);
        }
    }

    /// Highlight row `index` of the list: its server goes into the field.
    fn choose_server(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let rows = servers(cx);
        let (Some(sheet), Some((favorite, address))) = (&self.connect_sheet, rows.get(index)) else { return };
        // The list's children include the section titles above the row.
        let titles = 1 + usize::from(!favorite && rows.first().is_some_and(|(first, _)| *first));
        sheet.scroll.scroll_to_item(if index == 0 { 0 } else { index + titles });
        let (input, text) = (sheet.input.clone(), address.to_string());
        input.update(cx, |input, cx| input.set_text(text, window, cx));
        cx.notify();
    }

    fn server_list_key(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let vim = cx.global::<Ui>().settings.keymap == crow_core::KeymapLayer::Vim;
        let Some(sheet) = &self.connect_sheet else { return false };
        let modifiers = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
        if modifiers.control || modifiers.alt || (modifiers.platform && key != "backspace") {
            return false;
        }
        let rows = servers(cx);
        let typed = sheet.typed(cx);
        let at = typed.and_then(|typed| rows.iter().position(|(_, address)| address.same(&typed)));
        match key {
            "down" | "j" if key == "down" || vim => {
                let next = at.map_or(0, |at| (at + 1).min(rows.len().saturating_sub(1)));
                self.choose_server(next, window, cx);
            }
            "up" | "k" if key == "up" || vim => match at {
                Some(at) if at > 0 => self.choose_server(at - 1, window, cx),
                _ => {
                    let field = sheet.input.read(cx).focus_handle(cx);
                    window.focus(&field, cx);
                }
            },
            "backspace" | "delete" => {
                if let Some(at) = at
                    && rows[at].0
                {
                    self.set_typed_favorite(false, cx);
                }
            }
            _ => return false,
        }
        true
    }

    /// Tab: the next control that does something now.
    fn cycle_connect_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = &self.connect_sheet else { return };
        let (can_add, can_remove) = favorite_edits(sheet.typed(cx).as_ref(), cx);
        let listed = !servers(cx).is_empty();
        let all = sheet.focus_surfaces(cx);
        let usable = [true, can_add, can_remove, listed, true, true];
        // From a control that has just turned off, go on from where it sits.
        let current = all.iter().position(|control| control.is_focused(window)).unwrap_or(0);
        let step = if forward { 1 } else { all.len() - 1 };
        let mut next = (current + step) % all.len();
        while !usable[next] {
            next = (next + step) % all.len();
        }
        window.focus(&all[next], cx);
    }

    /// Return anywhere outside the field: the focused button, else Connect.
    fn connect_sheet_return(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sheet) = &self.connect_sheet else { return };
        if sheet.buttons[0].is_focused(window) {
            self.close_connect_sheet(window, cx);
        } else if sheet.add.is_focused(window) {
            self.set_typed_favorite(true, cx);
        } else if sheet.remove.is_focused(window) {
            self.set_typed_favorite(false, cx);
        } else {
            self.confirm_connect(window, cx);
        }
    }

    pub(super) fn render_connect_sheet(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let sheet = self.connect_sheet.as_ref()?;
        let theme = cx.global::<Ui>().theme.clone();
        let mode = cx.global::<Ui>().feedback.mode;
        let muted = color(theme.role("fg-muted"));
        let list_focused = sheet.list.is_focused(window);
        let typed = sheet.typed(cx);
        let (can_add, can_remove) = favorite_edits(typed.as_ref(), cx);
        let rows = servers(cx);
        let count = rows.len();
        let mut lines: Vec<gpui::AnyElement> = Vec::new();
        let mut section = None;
        for (index, (favorite, address)) in rows.into_iter().enumerate() {
            let title = if favorite { "Favorite Servers" } else { "Recent Servers" };
            if section != Some(favorite) {
                section = Some(favorite);
                lines.push(
                    div()
                        .h(px(24.))
                        .px_2()
                        .flex()
                        .items_end()
                        .pb(px(4.))
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(muted)
                        .child(title)
                        .into_any_element(),
                );
            }
            let chosen = typed.as_ref().is_some_and(|typed| typed.same(&address));
            let shown = crate::style::display_text(&address.to_string()).into_owned();
            let kind = if favorite { "favorite server" } else { "recent server" };
            let hover = color(theme.role("surface-raised"));
            lines.push(
                div()
                    .id(("server-row", index))
                    .debug_selector(move || format!("server-row-{index}"))
                    .role(Role::ListBoxOption)
                    .aria_label(format!("{shown}, {kind}"))
                    .aria_selected(chosen)
                    .aria_position_in_set(index + 1)
                    .aria_size_of_set(count)
                    .when(chosen && list_focused, |line| line.aria_active_descendant())
                    .h(px(26.))
                    .flex_none()
                    .px_2()
                    .rounded_sm()
                    .flex()
                    .items_center()
                    .when(chosen && list_focused, |line| line.bg(active_selection(&theme)))
                    .when(chosen && !list_focused, |line| line.bg(hover))
                    .when(!chosen, |line| line.hover(move |style| style.bg(hover)))
                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis().child(shown))
                    .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        if let Some(sheet) = &this.connect_sheet {
                            let list = sheet.list.clone();
                            window.focus(&list, cx);
                        }
                        this.choose_server(index, window, cx);
                        if event.click_count() == 2 {
                            this.confirm_connect(window, cx);
                        }
                    }))
                    .into_any_element(),
            );
        }
        let button = |id: &'static str, label: &'static str, primary: bool, focus: &FocusHandle| {
            chrome::sheet_button(id, label, primary, &theme)
                .px_2()
                .track_focus(focus)
                .tab_stop(true)
                .focus_visible(|style| style.shadow(crate::style::cursor_ring(&theme)))
        };
        // + and − keep their place when they can't be used, and dim (Principle 3).
        let favorite_button = |id, sign: &'static str, label: &'static str, focus: &FocusHandle, enabled: bool| {
            button(id, sign, false, focus)
                .aria_label(label)
                .aria_disabled(!enabled)
                .w(px(28.))
                .h(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .when(!enabled, |button| button.opacity(0.5))
        };
        let width = (f32::from(window.viewport_size().width) - 32.).min(520.);
        Some(chrome::sheet(
            chrome::sheet_panel("connect-sheet", SheetWidth::Narrow, &theme)
                .w(px(width))
                .aria_label("Connect to Server")
                .key_context("Sheet")
                .on_action(cx.listener(|this, _: &SheetCancel, window, cx| this.close_connect_sheet(window, cx)))
                .on_action(cx.listener(|this, _: &SheetConfirm, window, cx| this.connect_sheet_return(window, cx)))
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    let Some(sheet) = &this.connect_sheet else { return };
                    let in_field = sheet.input.read(cx).focus_handle(cx).is_focused(window);
                    let in_list = sheet.list.is_focused(window);
                    let key = event.keystroke.key.as_str();
                    let handled = if key == "tab" {
                        this.cycle_connect_focus(!event.keystroke.modifiers.shift, window, cx);
                        true
                    } else if in_field && key == "down" && !servers(cx).is_empty() {
                        let list = sheet.list.clone();
                        window.focus(&list, cx);
                        // Onto the server already typed, else the first.
                        let typed = this.connect_sheet.as_ref().and_then(|sheet| sheet.typed(cx));
                        let at = typed.and_then(|typed| servers(cx).iter().position(|(_, a)| a.same(&typed)));
                        this.choose_server(at.unwrap_or(0), window, cx);
                        true
                    } else if in_list {
                        this.server_list_key(event, window, cx)
                    } else {
                        false
                    };
                    if handled {
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .p_4()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Connect to Server"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .h(px(28.))
                                .px_2()
                                .rounded_md()
                                .border_1()
                                .border_color(color(theme.role("border")))
                                .flex()
                                .items_center()
                                .child(div().flex_1().min_w_0().child(sheet.input.clone())),
                        )
                        .child(
                            favorite_button("server-add", "+", "Add to favorite servers", &sheet.add, can_add)
                                .on_click(cx.listener(|this, _, _, cx| this.set_typed_favorite(true, cx))),
                        )
                        .child(
                            favorite_button(
                                "server-remove",
                                "−",
                                "Remove from favorite servers",
                                &sheet.remove,
                                can_remove,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.set_typed_favorite(false, cx))),
                        ),
                )
                .child(
                    div()
                        .id("server-list")
                        .role(Role::ListBox)
                        .aria_label("Servers")
                        .track_focus(&sheet.list)
                        .tab_stop(true)
                        .flex()
                        .flex_col()
                        .max_h(px(260.))
                        .overflow_y_scroll()
                        .track_scroll(&sheet.scroll)
                        .children(lines),
                )
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(div().flex_1())
                        .child(
                            button("connect-cancel", "Cancel", false, &sheet.buttons[0])
                                .on_click(cx.listener(|this, _, window, cx| this.close_connect_sheet(window, cx))),
                        )
                        .child(
                            button("connect-submit", "Connect", true, &sheet.buttons[1])
                                .on_click(cx.listener(|this, _, window, cx| this.confirm_connect(window, cx))),
                        ),
                ),
            &theme,
            mode,
            self.exit_fade.get(),
            cx.listener(|this, _, window, cx| this.close_connect_sheet(window, cx)),
        ))
    }

    /// The sheet as text for tests: the field, then the rows ("> " on the highlighted
    /// one, "*" on favorites).
    #[cfg(test)]
    pub(super) fn connect_sheet_lines(&self, cx: &App) -> Option<Vec<String>> {
        let sheet = self.connect_sheet.as_ref()?;
        let typed = sheet.typed(cx);
        let mut out = vec![sheet.input.read(cx).text().to_owned()];
        out.extend(servers(cx).into_iter().map(|(favorite, address)| {
            let cursor = if typed.as_ref().is_some_and(|typed| typed.same(&address)) { "> " } else { "" };
            format!("{cursor}{}{address}", if favorite { "*" } else { "" })
        }));
        Some(out)
    }
}

/// The status line's words for a mount that gave nothing. Closing the system's own
/// window is the user's doing: nothing to say.
fn connect_failed(address: &ServerAddress, error: MountError, cx: &mut App) {
    if let MountError::Failed(why) = error {
        crate::operations::message(format!("Can't connect to “{}”: {why}", address.short()), true, cx);
    }
}
