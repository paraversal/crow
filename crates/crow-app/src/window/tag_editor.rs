//! Tags…: the selection's Finder tags with a tri-state checkbox each (on every
//! item, on some, on none), and a field to type a new one. Done applies every
//! change as one `SetTags` request, so one Undo reverses it.
//!
//! Keys: in the field, Return adds the typed tag (or applies when the field is
//! empty) and Down moves into the list; in the list, Up/Down (j/k with the Vim
//! layer) move, Space toggles, Return applies, Up from the first line goes back
//! to the field. Tab cycles field, list, Cancel, Done. Esc cancels.

use std::path::PathBuf;
use std::sync::Arc;

use crow_core::tag_edit::{TagEdit, TagState};
use crow_fs::ops::Request;
use gpui::{
    Context, Entity, FocusHandle, FontWeight, IntoElement, Role, ScrollHandle, Subscription, Toggled, Window, div, px,
};

use super::*;
use crate::actions::{SheetCancel, SheetConfirm};
use crate::chrome::{self, SheetWidth};
use crate::style::{active_selection, color};
use crate::text_input::{TextInput, TextInputEvent};

pub(super) struct TagEditor {
    pub(super) input: Entity<TextInput>,
    pub(super) list: FocusHandle,
    /// Cancel and Done, in Tab order after the field and the list.
    pub(super) buttons: [FocusHandle; 2],
    paths: Vec<PathBuf>,
    /// `None` while the items' tags are read.
    edit: Option<TagEdit>,
    /// Items whose tags couldn't be read (counted as having none).
    unreadable: usize,
    cursor: usize,
    /// Keeps the cursor's line in view as the keys move it.
    scroll: ScrollHandle,
    _subscription: Subscription,
}

impl TagEditor {
    pub(super) fn focus_surfaces(&self, cx: &App) -> Vec<FocusHandle> {
        let mut out = vec![self.input.read(cx).focus_handle(cx), self.list.clone()];
        out.extend(self.buttons.iter().cloned());
        out
    }
}

impl CrowWindow {
    /// Open Tags… for `paths`; their tags are read off the main thread.
    pub(super) fn open_tag_editor(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() || paths.is_empty() {
            return;
        }
        let input = cx.new(|cx| TextInput::new(String::new(), "Add a tag", cx).bare().with_aria_label("New tag"));
        let subscription = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            TextInputEvent::Confirmed => this.tag_editor_return(window, cx),
            TextInputEvent::Cancelled => this.close_tag_editor(window, cx),
            TextInputEvent::Changed | TextInputEvent::BackspaceAtStart | TextInputEvent::CompletionRequested => {}
        });
        window.focus(&input.read(cx).focus_handle(cx), cx);
        self.tag_editor = Some(TagEditor {
            input,
            list: cx.focus_handle(),
            buttons: [cx.focus_handle(), cx.focus_handle()],
            paths: paths.clone(),
            edit: None,
            unreadable: 0,
            cursor: 0,
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        });
        let known = crate::tags::known_tags(&cx.global::<Ui>().tags);
        let read = cx.background_spawn(async move {
            let mut unreadable = 0;
            let items: Vec<Vec<crow_fs::tags::Tag>> = paths
                .iter()
                .map(|path| {
                    crow_fs::tags::read(path).unwrap_or_else(|_| {
                        unreadable += 1;
                        Vec::new()
                    })
                })
                .collect();
            (TagEdit::new(&items, &known), unreadable)
        });
        cx.spawn(async move |this, cx| {
            let (edit, unreadable) = read.await;
            this.update(cx, |this, cx| {
                if let Some(editor) = &mut this.tag_editor {
                    editor.edit = Some(edit);
                    editor.unreadable = unreadable;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn close_tag_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !retire!(self, cx, tag_editor) {
            return;
        }
        self.focus_center(window, cx);
        cx.notify();
    }

    /// Return in the field: add the typed tag, or apply when the field is empty.
    fn tag_editor_return(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.tag_editor else { return };
        let text = editor.input.read(cx).text().trim().to_owned();
        if text.is_empty() {
            self.apply_tag_editor(window, cx);
            return;
        }
        let input = editor.input.clone();
        if let Err(why) = crow_core::validate_tag(&text) {
            crate::operations::message(format!("That tag can't be used: {why}"), true, cx);
            crate::feedback::refuse(crate::feedback::RefuseTarget::Field(&input), window, cx);
            return;
        }
        let Some(edit) = &mut editor.edit else { return };
        if let Some(line) = edit.add_typed(&text, crow_fs::tags::color_for(&text)) {
            editor.cursor = line;
            editor.scroll.scroll_to_item(line);
        }
        input.update(cx, |input, cx| input.set_text("", window, cx));
        cx.notify();
    }

    /// Done: one `SetTags` with every change; nothing changed just closes.
    fn apply_tag_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.tag_editor else { return };
        let Some(edit) = &editor.edit else { return };
        let (add, remove) = edit.changes();
        let paths = editor.paths.clone();
        self.close_tag_editor(window, cx);
        if add.is_empty() && remove.is_empty() {
            return;
        }
        crate::tags::note_added(&add, cx);
        self.run_request(
            Request::SetTags { paths: Arc::from(paths), add: Arc::from(add), remove: Arc::from(remove) },
            window,
            cx,
        );
    }

    fn toggle_tag_line(&mut self, line: usize, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.tag_editor else { return };
        if let Some(edit) = &mut editor.edit {
            editor.cursor = line.min(edit.rows.len().saturating_sub(1));
            edit.toggle(line);
        }
        cx.notify();
    }

    fn tag_list_key(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let vim = cx.global::<Ui>().settings.keymap == crow_core::KeymapLayer::Vim;
        let Some(editor) = &mut self.tag_editor else { return false };
        let lines = editor.edit.as_ref().map_or(0, |edit| edit.rows.len());
        let modifiers = event.keystroke.modifiers;
        if modifiers.platform || modifiers.control || modifiers.alt {
            return false;
        }
        match event.keystroke.key.as_str() {
            "up" | "k" if event.keystroke.key == "up" || vim => {
                if editor.cursor == 0 {
                    let input = editor.input.read(cx).focus_handle(cx);
                    window.focus(&input, cx);
                } else {
                    editor.cursor -= 1;
                }
            }
            "down" | "j" if event.keystroke.key == "down" || vim => {
                editor.cursor = (editor.cursor + 1).min(lines.saturating_sub(1));
            }
            "space" => {
                let line = editor.cursor;
                self.toggle_tag_line(line, cx);
            }
            _ => return false,
        }
        if let Some(editor) = &self.tag_editor {
            editor.scroll.scroll_to_item(editor.cursor);
        }
        cx.notify();
        true
    }

    pub(super) fn render_tag_editor(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let editor = self.tag_editor.as_ref()?;
        let ui = cx.global::<Ui>();
        let theme = ui.theme.clone();
        let mode = ui.feedback.mode;
        let muted = color(theme.role("fg-muted"));
        let list_focused = editor.list.is_focused(window);
        let what = match editor.paths.as_slice() {
            [one] => format!("Tags of “{}”", crate::style::display_name(one)),
            many => format!("Tags of {} items", many.len()),
        };
        let lines: Vec<gpui::AnyElement> = match &editor.edit {
            None => vec![div().p_2().text_size(px(12.)).text_color(muted).child("Reading tags…").into_any_element()],
            Some(edit) => {
                let count = edit.rows.len();
                edit.rows
                    .iter()
                    .enumerate()
                    .map(|(index, row)| {
                        let at_cursor = index == editor.cursor;
                        let (toggled, mark) = match row.now {
                            TagState::All => (Toggled::True, "✓"),
                            TagState::Some => (Toggled::Mixed, "–"),
                            TagState::None => (Toggled::False, ""),
                        };
                        let dot = crate::tags::tag_rgb(row.tag.color, &theme);
                        div()
                            .id(("tag-line", index))
                            .debug_selector(move || format!("tag-line-{index}"))
                            .role(Role::CheckBox)
                            .aria_label(row.tag.name.clone())
                            .aria_toggled(toggled)
                            .aria_position_in_set(index + 1)
                            .aria_size_of_set(count)
                            .when(at_cursor && list_focused, |line| line.aria_active_descendant())
                            .h(px(26.))
                            .px_2()
                            .rounded_sm()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(at_cursor && list_focused, |line| line.bg(active_selection(&theme)))
                            .child(
                                div()
                                    .size(px(14.))
                                    .flex_none()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(color(theme.role("border")))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(11.))
                                    .text_color(color(theme.role("accent")))
                                    .child(mark),
                            )
                            .child(
                                div()
                                    .size(px(10.))
                                    .flex_none()
                                    .rounded_full()
                                    .when_some(dot, |d, rgb| d.bg(color(rgb)))
                                    .when(dot.is_none(), |d| d.border_1().border_color(muted)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(crate::style::display_text(&row.tag.name).into_owned()),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(editor) = &this.tag_editor {
                                    let list = editor.list.clone();
                                    window.focus(&list, cx);
                                }
                                this.toggle_tag_line(index, cx);
                            }))
                            .into_any_element()
                    })
                    .collect()
            }
        };
        let unreadable = (editor.unreadable > 0).then(|| {
            div().text_size(px(12.)).text_color(muted).child(match editor.unreadable {
                1 => "The tags of 1 item couldn't be read.".to_owned(),
                n => format!("The tags of {n} items couldn't be read."),
            })
        });
        let button = |id: &'static str, label: &'static str, primary: bool, focus: &FocusHandle| {
            chrome::sheet_button(id, label, primary, &theme)
                .px_2()
                .track_focus(focus)
                .tab_stop(true)
                .focus_visible(|style| style.shadow(crate::style::cursor_ring(&theme)))
        };
        let surfaces = editor.focus_surfaces(cx);
        Some(chrome::sheet(
            chrome::sheet_panel("tag-editor", SheetWidth::Compact, &theme)
                .aria_label("Tags")
                .key_context("Sheet")
                .on_action(cx.listener(|this, _: &SheetCancel, window, cx| this.close_tag_editor(window, cx)))
                .on_action(cx.listener(|this, _: &SheetConfirm, window, cx| {
                    let cancel = this.tag_editor.as_ref().is_some_and(|editor| editor.buttons[0].is_focused(window));
                    if cancel { this.close_tag_editor(window, cx) } else { this.apply_tag_editor(window, cx) }
                }))
                .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    let Some(editor) = &this.tag_editor else { return };
                    let in_field = editor.input.read(cx).focus_handle(cx).is_focused(window);
                    let in_list = editor.list.is_focused(window);
                    let key = event.keystroke.key.as_str();
                    let handled = if key == "tab" {
                        chrome::cycle_focus(&surfaces, !event.keystroke.modifiers.shift, window, cx);
                        true
                    } else if in_field && key == "down" {
                        let list = editor.list.clone();
                        window.focus(&list, cx);
                        true
                    } else if in_list {
                        this.tag_list_key(event, window, cx)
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
                .child(div().font_weight(FontWeight::SEMIBOLD).child(what))
                .child(
                    div()
                        .h(px(28.))
                        .px_2()
                        .rounded_md()
                        .border_1()
                        .border_color(color(theme.role("border")))
                        .flex()
                        .items_center()
                        .child(div().flex_1().min_w_0().child(editor.input.clone())),
                )
                .child(
                    div()
                        .id("tag-lines")
                        .role(Role::Group)
                        .aria_label("Finder tags")
                        .track_focus(&editor.list)
                        .tab_stop(true)
                        .max_h(px(260.))
                        .overflow_y_scroll()
                        .track_scroll(&editor.scroll)
                        .children(lines),
                )
                .children(unreadable)
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(div().flex_1())
                        .child(
                            button("tag-editor-cancel", "Cancel", false, &editor.buttons[0])
                                .on_click(cx.listener(|this, _, window, cx| this.close_tag_editor(window, cx))),
                        )
                        .child(
                            button("tag-editor-done", "Done", true, &editor.buttons[1])
                                .on_click(cx.listener(|this, _, window, cx| this.apply_tag_editor(window, cx))),
                        ),
                ),
            &theme,
            mode,
            self.exit_fade.get(),
            cx.listener(|this, _, window, cx| this.close_tag_editor(window, cx)),
        ))
    }

    /// The items the open Tags… sheet edits.
    #[cfg(test)]
    pub(super) fn tag_editor_paths(&self) -> Option<Vec<PathBuf>> {
        self.tag_editor.as_ref().map(|editor| editor.paths.clone())
    }

    /// The lines as text for tests: "> " at the cursor, then the state mark.
    #[cfg(test)]
    pub(super) fn tag_editor_lines(&self) -> Option<Vec<String>> {
        let editor = self.tag_editor.as_ref()?;
        let edit = editor.edit.as_ref()?;
        Some(
            edit.rows
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    let cursor = if i == editor.cursor { "> " } else { "" };
                    let mark = match row.now {
                        TagState::All => "[x]",
                        TagState::Some => "[-]",
                        TagState::None => "[ ]",
                    };
                    format!("{cursor}{mark} {}", row.tag.name)
                })
                .collect(),
        )
    }
}
