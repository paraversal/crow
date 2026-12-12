//! The Info tab's controls, as Finder's Get Info has them: a permission popup for
//! the owner, the group and everyone, Apply to Enclosed Items, Locked, Hide
//! extension, and Open with + Change All….
//!
//! The pane only reports what was chosen; the window turns it into a
//! `crow_fs::ops` request (or, for Change All, asks first). Nothing is drawn as
//! changed until the items are read again.
//!
//! Keys, with a control focused: Tab and ⇧Tab move between them; Space or Return
//! presses one or opens a popup; in an open popup ↑ ↓ (j k with the Vim layer)
//! move, Space or Return keep and Esc closes; Esc elsewhere goes back to the list.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

use crow_fs::attributes::{Access, Change, Who};
use crow_macos::OpenWithApps;
use crow_theme::Theme;
use gpui::{
    AnyElement, Context, Div, FocusHandle, IntoElement, Role, ScrollHandle, Toggled, Window, canvas, div, prelude::*,
    px,
};

use super::{InfoPane, InfoPaneEvent, InfoTarget, LoadedInfo, TAG_SCAN_CAP};
use crate::actions::{InfoFocusNext, InfoFocusPrevious, MoveDown, MoveUp, SheetCancel, SheetConfirm};
use crate::controls::{self, ControlMeta, ControlStyle};
use crate::effects::Effects;
use crate::style::{color, cursor_ring, display_text};
use crate::ui::Ui;

/// Room for the longest choice, "Write only (Drop Box)".
const POPUP_WIDTH: f32 = 170.0;

/// A value across the selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shared<T> {
    #[default]
    Mixed,
    All(T),
}

impl<T: Copy + PartialEq> Shared<T> {
    fn of(values: impl IntoIterator<Item = T>) -> Self {
        let mut values = values.into_iter();
        match values.next() {
            Some(first) if values.all(|value| value == first) => Shared::All(first),
            _ => Shared::Mixed,
        }
    }
}

/// What the controls show, read off the main thread. Links are left out: what the
/// Info tab shows for one is its target's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Editable {
    /// The items permissions and Locked apply to.
    paths: Vec<PathBuf>,
    /// Those whose extension can be hidden: they have one and are not apps, whose
    /// extension the system always hides.
    hideable: Vec<PathBuf>,
    /// Owner, group, everyone; `All(None)` is a combination Finder calls Custom.
    access: [Shared<Option<Access>>; 3],
    locked: Shared<bool>,
    hidden: Shared<bool>,
    apps_only: bool,
    /// Every item is a folder that is not a package.
    folders: bool,
    /// Every item is a folder or package: "Write only" is Finder's Drop Box.
    directories: bool,
    /// The user owns every item. Only an item's owner may change its permissions
    /// or its lock (chmod(2), chflags(2)); Finder asks an administrator instead,
    /// Crow doesn't, so those controls are off. Hide extension and Open with are
    /// attribute writes, which need write access rather than ownership.
    owned: bool,
    /// Every item is a document: a file, or a package other than an app.
    documents: bool,
    /// The documents' common extension, lowercased: what Change All is about.
    extension: Option<String>,
    open_with: Option<OpenWithApps>,
    /// Too many items to read: everything shows as mixed and a change takes the
    /// whole selection.
    truncated: bool,
}

/// Read what the controls show for `paths`, of a selection of `count`. Blocks on
/// the disk: the Info tab's background loader.
pub(super) fn read(paths: &[PathBuf], count: usize) -> Option<Editable> {
    if count > TAG_SCAN_CAP {
        // Not read, so not known to be someone else's: a refusal names the item.
        return Some(Editable { truncated: true, owned: true, ..Editable::default() });
    }
    let mut items = Vec::new();
    for path in paths {
        let Ok(attributes) = crow_fs::attributes::attributes(path) else { continue };
        if attributes.symlink {
            continue;
        }
        let extension = path.extension().map(|ext| ext.to_string_lossy().to_lowercase());
        let package = attributes.folder && crow_fs::stat_entry(path).ok().flatten().is_some_and(|e| e.is_package());
        let app = attributes.folder && extension.as_deref() == Some("app");
        items.push((path, attributes, extension, package, app));
    }
    if items.is_empty() {
        return None;
    }
    let access =
        Who::ALL.map(|who| Shared::of(items.iter().map(|i| crow_fs::attributes::access(i.1.mode, who, i.1.folder))));
    let hideable: Vec<_> = items.iter().filter(|i| i.2.is_some() && !i.4).collect();
    let apps_only = items.iter().all(|i| i.4);
    let documents = items.iter().all(|i| !i.1.folder || (i.3 && !i.4));
    let extension = match Shared::of(items.iter().map(|i| i.2.as_deref())) {
        Shared::All(Some(extension)) if documents => Some(extension.to_owned()),
        _ => None,
    };
    Some(Editable {
        paths: items.iter().map(|i| i.0.clone()).collect(),
        hidden: if apps_only {
            Shared::All(true)
        } else if hideable.is_empty() {
            Shared::All(false)
        } else {
            Shared::of(hideable.iter().map(|i| i.1.hidden_extension))
        },
        hideable: hideable.into_iter().map(|i| i.0.clone()).collect(),
        access,
        locked: Shared::of(items.iter().map(|i| i.1.locked)),
        apps_only,
        folders: items.iter().all(|i| i.1.folder && !i.3),
        directories: items.iter().all(|i| i.1.folder),
        owned: items.iter().all(|i| i.1.owned),
        documents,
        extension,
        open_with: None,
        truncated: false,
    })
}

/// The apps for the documents shown. Blocks on Launch Services.
pub(super) fn add_open_with(loaded: &mut LoadedInfo, effects: &dyn Effects) {
    if let Some(editable) = &mut loaded.editable
        && editable.documents
    {
        editable.open_with = Some(effects.apps_to_open(&editable.paths));
    }
}

/// The controls, in Tab order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Control {
    Owner,
    Group,
    Everyone,
    Enclosed,
    Locked,
    HideExtension,
    OpenWith,
    ChangeAll,
}

impl Control {
    const ALL: [Control; 8] = [
        Control::Owner,
        Control::Group,
        Control::Everyone,
        Control::Enclosed,
        Control::Locked,
        Control::HideExtension,
        Control::OpenWith,
        Control::ChangeAll,
    ];

    fn who(self) -> Option<Who> {
        match self {
            Control::Owner => Some(Who::Owner),
            Control::Group => Some(Who::Group),
            Control::Everyone => Some(Who::Everyone),
            _ => None,
        }
    }

    fn popup(self) -> bool {
        self.who().is_some() || self == Control::OpenWith
    }
}

pub(super) struct Controls {
    focus: [FocusHandle; Control::ALL.len()],
    /// The open popup and its cursor line.
    open: Option<(Control, usize)>,
    scroll: ScrollHandle,
    /// The popup a mouse-down outside just closed, so the click that lands on its
    /// own button doesn't open it again. Cleared on every mouse-down here.
    dismissed: Option<Control>,
    /// The Info tab's scroll position, and the control Tab just went to, which
    /// scrolls into view when it is next laid out.
    body: ScrollHandle,
    reveal: Rc<Cell<Option<Control>>>,
}

impl Controls {
    pub(super) fn new(cx: &mut Context<InfoPane>) -> Self {
        Self {
            focus: std::array::from_fn(|_| cx.focus_handle()),
            open: None,
            scroll: ScrollHandle::new(),
            dismissed: None,
            body: ScrollHandle::new(),
            reveal: Rc::default(),
        }
    }

    /// Another item: nothing open carries over.
    pub(super) fn forget(&mut self) {
        self.open = None;
    }

    fn handle(&self, control: Control) -> &FocusHandle {
        &self.focus[control as usize]
    }
}

/// Finder's names for the four choices; on a folder, Write only is a Drop Box.
fn access_name(access: Access, directories: bool) -> &'static str {
    match access {
        Access::ReadWrite => "Read & Write",
        Access::ReadOnly => "Read only",
        Access::WriteOnly if directories => "Write only (Drop Box)",
        Access::WriteOnly => "Write only",
        Access::NoAccess => "No Access",
    }
}

/// Why the owner-only controls are off, for VoiceOver (nothing is drawn for it).
fn not_owned_reason(count: usize) -> &'static str {
    if count == 1 { "You don't own this item" } else { "You don't own all of these items" }
}

impl InfoPane {
    pub(super) fn body_scroll(&self) -> ScrollHandle {
        self.controls.body.clone()
    }

    /// `element`, scrolled into view if the keys just went to it.
    fn revealing(&self, control: Control, element: impl IntoElement) -> Div {
        let wrap = div().relative().child(element);
        if self.controls.reveal.get() != Some(control) {
            return wrap;
        }
        let (scroll, reveal) = (self.controls.body.clone(), self.controls.reveal.clone());
        wrap.child(
            canvas(
                move |bounds, window, _| {
                    reveal.set(None);
                    let view = scroll.bounds();
                    let mut offset = scroll.offset();
                    if bounds.bottom() > view.bottom() {
                        offset.y -= bounds.bottom() - view.bottom();
                    } else if bounds.top() < view.top() {
                        offset.y += view.top() - bounds.top();
                    } else {
                        return;
                    }
                    scroll.set_offset(offset);
                    window.request_animation_frame();
                },
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
    }

    /// The focus handles of the controls.
    pub fn control_focus_handles(&self) -> &[FocusHandle] {
        &self.controls.focus
    }

    /// Whether a control holds the keys.
    pub fn controls_focused(&self, window: &Window) -> bool {
        self.controls.focus.iter().any(|focus| focus.is_focused(window))
    }

    #[cfg(test)]
    pub(crate) fn control_handle(&self, name: &str) -> FocusHandle {
        let control = Control::ALL.into_iter().find(|c| format!("{c:?}") == name).expect("a control's name");
        self.controls.handle(control).clone()
    }

    #[cfg(test)]
    pub(crate) fn focused_control(&self, window: &Window) -> Option<String> {
        Control::ALL.into_iter().find(|c| self.controls.handle(*c).is_focused(window)).map(|c| format!("{c:?}"))
    }

    /// What a control reads, "-" for one that can't be used.
    #[cfg(test)]
    pub(crate) fn control_state(&self, name: &str) -> String {
        let control = Control::ALL.into_iter().find(|c| format!("{c:?}") == name).expect("a control's name");
        if !self.usable().contains(&control) {
            return "-".to_owned();
        }
        let shared = |value| match value {
            Shared::All(true) => "on",
            Shared::All(false) => "off",
            Shared::Mixed => "mixed",
        };
        match (control, self.editable()) {
            (Control::Locked, Some(e)) => shared(e.locked).to_owned(),
            (Control::HideExtension, Some(e)) => shared(e.hidden).to_owned(),
            (Control::Enclosed | Control::ChangeAll, _) => "ready".to_owned(),
            _ => self.value(control),
        }
    }

    /// The VoiceOver description of a control, if it has one.
    #[cfg(test)]
    pub(crate) fn control_reason(&self, name: &str) -> Option<&'static str> {
        let control = Control::ALL.into_iter().find(|c| format!("{c:?}") == name).expect("a control's name");
        self.off_reason(control)
    }

    /// The items shown read as someone else's, as a file owned by root does: the
    /// tests can't make one.
    #[cfg(test)]
    pub(crate) fn pretend_not_owned(&mut self, cx: &mut Context<Self>) {
        if let Some(editable) = self.loaded.as_mut().and_then(|loaded| loaded.editable.as_mut()) {
            editable.owned = false;
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn popup_cursor(&self) -> Option<usize> {
        self.controls.open.map(|(_, cursor)| cursor)
    }

    fn editable(&self) -> Option<&Editable> {
        self.loaded.as_ref().and_then(|loaded| loaded.editable.as_ref())
    }

    /// ⌘I again: the keys go to the first control, if there is one yet.
    pub fn focus_first_control(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(first) = self.usable().first().copied() else { return };
        self.close_popup(cx);
        window.focus(self.controls.handle(first), cx);
        self.controls.reveal.set(Some(first));
        cx.notify();
    }

    /// The controls that can be used now, in Tab order.
    fn usable(&self) -> Vec<Control> {
        let Some(editable) = self.editable() else { return Vec::new() };
        Control::ALL
            .into_iter()
            .filter(|control| match control {
                Control::Owner | Control::Group | Control::Everyone | Control::Locked => editable.owned,
                Control::Enclosed => editable.folders && editable.owned,
                Control::HideExtension => editable.truncated || !editable.hideable.is_empty(),
                Control::OpenWith => editable.open_with.as_ref().is_some_and(|apps| !apps.apps.is_empty()),
                Control::ChangeAll => editable.extension.is_some() && self.current_app().is_some(),
            })
            .collect()
    }

    /// Why `control` is off, when it is off because the items aren't the user's.
    fn off_reason(&self, control: Control) -> Option<&'static str> {
        let editable = self.editable().filter(|editable| !editable.owned)?;
        matches!(control, Control::Owner | Control::Group | Control::Everyone | Control::Enclosed | Control::Locked)
            .then(|| not_owned_reason(editable.paths.len()))
    }

    /// The app Open with shows: the one these files open in, when they agree.
    fn current_app(&self) -> Option<&crow_macos::OpenWithApp> {
        let apps = self.editable()?.open_with.as_ref()?;
        apps.apps.first().filter(|_| apps.has_default)
    }

    /// A popup's lines and the line that holds now.
    fn options(&self, control: Control) -> (Vec<String>, Option<usize>) {
        let editable = self.editable();
        match control.who() {
            Some(who) => {
                let current = editable.and_then(|e| match e.access[who as usize] {
                    Shared::All(Some(access)) => Access::ALL.iter().position(|a| *a == access),
                    _ => None,
                });
                let directories = editable.is_some_and(|e| e.directories);
                (Access::ALL.map(|access| access_name(access, directories).to_owned()).to_vec(), current)
            }
            None => {
                let apps = editable.and_then(|e| e.open_with.as_ref()).map_or(&[][..], |apps| &apps.apps);
                let current = self.current_app().and_then(|picked| apps.iter().position(|app| app.path == picked.path));
                (apps.iter().map(|app| display_text(&app.name).into_owned()).collect(), current)
            }
        }
    }

    /// What a closed popup reads.
    fn value(&self, control: Control) -> String {
        let Some(editable) = self.editable() else {
            return if self.loaded.is_none() { "…" } else { "—" }.to_owned();
        };
        match control.who() {
            Some(who) => match editable.access[who as usize] {
                Shared::All(Some(access)) => access_name(access, editable.directories).to_owned(),
                Shared::All(None) => "Custom".to_owned(),
                Shared::Mixed => "—".to_owned(),
            },
            None => self.current_app().map_or_else(|| "—".to_owned(), |app| display_text(&app.name).into_owned()),
        }
    }

    fn open_popup(&mut self, control: Control, cx: &mut Context<Self>) {
        let cursor = self.options(control).1.unwrap_or(0);
        self.controls.open = Some((control, cursor));
        self.controls.scroll.scroll_to_item(cursor);
        cx.notify();
    }

    fn close_popup(&mut self, cx: &mut Context<Self>) {
        if self.controls.open.take().is_some() {
            cx.notify();
        }
    }

    /// Line `index` of `control`'s popup was chosen.
    fn pick(&mut self, control: Control, index: usize, cx: &mut Context<Self>) {
        self.close_popup(cx);
        match control.who() {
            Some(who) => {
                let Some(access) = Access::ALL.get(index).copied() else { return };
                self.emit_change(Change::Mode { who, access }, cx);
            }
            None => {
                let Some(editable) = self.editable() else { return };
                if let Some(app) = editable.open_with.as_ref().and_then(|apps| apps.apps.get(index)) {
                    let (paths, app) = (editable.paths.clone(), app.path.clone());
                    cx.emit(InfoPaneEvent::OpenWith { paths, app });
                }
            }
        }
    }

    fn emit_change(&mut self, change: Change, cx: &mut Context<Self>) {
        let Some(editable) = self.editable() else { return };
        let paths = (!editable.truncated).then(|| match change {
            Change::HideExtension(_) => editable.hideable.clone(),
            _ => editable.paths.clone(),
        });
        cx.emit(InfoPaneEvent::Change { paths, change });
    }

    /// Press a control: a click, Space or Return.
    fn activate(&mut self, control: Control, cx: &mut Context<Self>) {
        if !self.usable().contains(&control) {
            return;
        }
        match control {
            _ if control.popup() => match self.controls.open {
                Some((open, cursor)) if open == control => self.pick(control, cursor, cx),
                _ => self.open_popup(control, cx),
            },
            Control::Enclosed => self.emit_change(Change::Enclosed, cx),
            Control::Locked => {
                let on = self.editable().is_some_and(|e| e.locked == Shared::All(true));
                self.emit_change(Change::Locked(!on), cx);
            }
            Control::HideExtension => {
                let on = self.editable().is_some_and(|e| e.hidden == Shared::All(true));
                self.emit_change(Change::HideExtension(!on), cx);
            }
            Control::ChangeAll => {
                let Some(editable) = self.editable() else { return };
                let (Some(app), Some(extension), Some(like)) =
                    (self.current_app(), editable.extension.clone(), editable.paths.first().cloned())
                else {
                    return;
                };
                cx.emit(InfoPaneEvent::ChangeAll { app: app.clone(), extension, like });
            }
            _ => {}
        }
    }

    /// The mouse: a popup's button opens or closes it, without keeping the cursor line.
    fn click(&mut self, control: Control, cx: &mut Context<Self>) {
        if self.controls.dismissed.take() == Some(control) {
            return;
        }
        match self.controls.open {
            Some((open, _)) if open == control => self.close_popup(cx),
            _ if control.popup() => self.open_popup(control, cx),
            _ => self.activate(control, cx),
        }
    }

    fn focused(&self, window: &Window) -> Option<Control> {
        Control::ALL.into_iter().find(|control| self.controls.handle(*control).is_focused(window))
    }

    fn step_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.close_popup(cx);
        let handles: Vec<FocusHandle> = self.usable().into_iter().map(|c| self.controls.handle(c).clone()).collect();
        crate::chrome::cycle_focus(&handles, forward, window, cx);
        self.controls.reveal.set(self.focused(window));
        cx.notify();
    }

    fn move_cursor(&mut self, delta: isize, window: &Window, cx: &mut Context<Self>) {
        let Some(focused) = self.focused(window) else { return };
        match self.controls.open {
            Some((open, cursor)) if open == focused => {
                let last = self.options(open).0.len().saturating_sub(1);
                let cursor = cursor.saturating_add_signed(delta).min(last);
                self.controls.open = Some((open, cursor));
                self.controls.scroll.scroll_to_item(cursor);
                cx.notify();
            }
            _ if focused.popup() && self.usable().contains(&focused) => self.open_popup(focused, cx),
            _ => {}
        }
    }

    /// `body` with the controls' keys: every control sits inside it.
    pub(super) fn with_control_keys(&self, body: Div, cx: &mut Context<Self>) -> Div {
        let vim = cx.global::<Ui>().settings.keymap == crow_core::KeymapLayer::Vim;
        body.key_context(if vim { "InfoControls vim" } else { "InfoControls" })
            .capture_any_mouse_down(cx.listener(|this, _, _, _| this.controls.dismissed = None))
            .on_action(cx.listener(|this, _: &InfoFocusNext, window, cx| this.step_focus(true, window, cx)))
            .on_action(cx.listener(|this, _: &InfoFocusPrevious, window, cx| this.step_focus(false, window, cx)))
            .on_action(cx.listener(|this, _: &MoveUp, window, cx| this.move_cursor(-1, window, cx)))
            .on_action(cx.listener(|this, _: &MoveDown, window, cx| this.move_cursor(1, window, cx)))
            .on_action(cx.listener(|this, _: &SheetConfirm, window, cx| {
                if let Some(control) = this.focused(window) {
                    this.activate(control, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SheetCancel, _, cx| {
                if this.controls.open.is_some() {
                    this.close_popup(cx);
                } else {
                    cx.emit(InfoPaneEvent::LeaveControls);
                }
            }))
    }

    /// The control rows. `names` are a single item's owner and group.
    pub(super) fn control_rows(
        &self,
        names: Option<(String, String)>,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let single = match &self.target {
            Some(InfoTarget::Single { entry, .. }) => Some(entry),
            _ => None,
        };
        // Before the read lands, a single item's listing already says which rows
        // it will have, so they don't arrive one by one.
        let editable = self.editable();
        let (folders, documents) = match (editable, single) {
            (Some(e), _) => (e.folders, e.documents),
            (None, Some(entry)) => {
                let app = entry.name.to_lowercase().ends_with(".app");
                (entry.is_dir && !entry.is_package(), !entry.is_dir || (entry.is_package() && !app))
            }
            (None, None) => (false, false),
        };
        if editable.is_none() && self.loaded.is_some() && single.is_none() {
            return Vec::new();
        }
        let usable = self.usable();
        let (owner, group) = names.map_or((None, None), |(owner, group)| (Some(owner), Some(group)));
        let mut rows = Vec::new();
        for (label, control, name) in
            [("Owner", Control::Owner, owner), ("Group", Control::Group, group), ("Everyone", Control::Everyone, None)]
        {
            let value = div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(name.map(|name| div().child(name)))
                .child(self.revealing(control, self.popup(control, usable.contains(&control), theme, window, cx)));
            rows.push(control_field(label, value, theme).into_any_element());
        }
        if folders {
            let button = self.button(
                Control::Enclosed,
                "info-enclosed",
                "Apply to Enclosed Items",
                usable.contains(&Control::Enclosed),
                theme,
                window,
                cx,
            );
            // In the value column, under the popups it applies, like the checkboxes.
            rows.push(control_field("", self.revealing(Control::Enclosed, button), theme).into_any_element());
        }
        let locked = editable.map_or(Shared::All(false), |e| e.locked);
        let locked = self.checkbox(Control::Locked, "info-locked", "Locked", locked, &usable, theme, window, cx);
        rows.push(control_field("", self.revealing(Control::Locked, locked), theme).into_any_element());
        let hidden = editable.map_or(Shared::All(false), |e| e.hidden);
        let hidden = self.checkbox(
            Control::HideExtension,
            "info-hide-extension",
            "Hide extension",
            hidden,
            &usable,
            theme,
            window,
            cx,
        );
        rows.push(control_field("", self.revealing(Control::HideExtension, hidden), theme).into_any_element());
        if documents {
            let change_all = self.button(
                Control::ChangeAll,
                "info-change-all",
                "Change All…",
                usable.contains(&Control::ChangeAll),
                theme,
                window,
                cx,
            );
            let value = div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(4.))
                .child(self.revealing(
                    Control::OpenWith,
                    self.popup(Control::OpenWith, usable.contains(&Control::OpenWith), theme, window, cx),
                ))
                .child(self.revealing(Control::ChangeAll, change_all));
            rows.push(control_field("Open with", value, theme).into_any_element());
        }
        rows
    }

    fn style<'a>(
        &'a self,
        control: Control,
        theme: &'a Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> ControlStyle<'a> {
        let focus = self.controls.handle(control);
        ControlStyle { focus, focused: focus.is_focused(window), theme, mode: cx.global::<Ui>().feedback.mode }
    }

    fn popup(&self, control: Control, enabled: bool, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> Div {
        let (id, label) = match control {
            Control::Owner => ("info-owner", "Owner access"),
            Control::Group => ("info-group", "Group access"),
            Control::Everyone => ("info-everyone", "Everyone access"),
            _ => ("info-open-with", "Open with"),
        };
        let pane = cx.entity();
        let menu = match self.controls.open {
            Some((open, cursor)) if open == control => {
                let pane = pane.clone();
                Some(controls::Menu {
                    cursor,
                    scroll: &self.controls.scroll,
                    dismiss: Rc::new(move |_, cx| {
                        pane.update(cx, |this, cx| {
                            this.close_popup(cx);
                            this.controls.dismissed = Some(control);
                        });
                    }),
                })
            }
            _ => None,
        };
        let toggle = {
            let pane = pane.clone();
            Rc::new(move |_: &mut Window, cx: &mut gpui::App| pane.update(cx, |this, cx| this.click(control, cx)))
        };
        let select = Rc::new(move |index, _: &mut Window, cx: &mut gpui::App| {
            pane.update(cx, |this, cx| this.pick(control, index, cx));
        });
        controls::dropdown_control(
            &ControlMeta { id, label, description: self.off_reason(control).map(Into::into), enabled },
            &self.options(control).0,
            self.value(control),
            POPUP_WIDTH,
            menu,
            self.style(control, theme, window, cx),
            toggle,
            select,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn button(
        &self,
        control: Control,
        id: &'static str,
        label: &'static str,
        enabled: bool,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let pane = cx.entity();
        controls::button(
            id,
            label,
            false,
            enabled,
            self.style(control, theme, window, cx),
            Rc::new(move |_, cx| pane.update(cx, |this, cx| this.click(control, cx))),
        )
        .when_some(self.off_reason(control), |button, reason| button.aria_description(reason))
    }

    #[allow(clippy::too_many_arguments)]
    fn checkbox(
        &self,
        control: Control,
        id: &'static str,
        label: &'static str,
        value: Shared<bool>,
        usable: &[Control],
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let enabled = usable.contains(&control);
        // An app's extension is hidden whatever Crow does: shown, not editable.
        let forced = control == Control::HideExtension && self.editable().is_some_and(|e| e.apps_only);
        let (toggled, mark) = match value {
            Shared::All(true) => (Toggled::True, "✓"),
            Shared::All(false) => (Toggled::False, ""),
            Shared::Mixed => (Toggled::Mixed, "–"),
        };
        let focus = self.controls.handle(control);
        div()
            .id(id)
            .debug_selector(move || id.into())
            .role(Role::CheckBox)
            .aria_label(label)
            .aria_toggled(toggled)
            .aria_disabled(!enabled)
            .when_some(self.off_reason(control), |row, reason| row.aria_description(reason))
            .track_focus(focus)
            .flex()
            .items_center()
            .gap_2()
            .rounded(px(4.))
            .when(focus.is_focused(window), |row| row.shadow(cursor_ring(theme)))
            .when(!enabled && (forced || self.loaded.is_some()), |row| row.opacity(0.45))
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
            .child(label)
            .when(enabled, |row| {
                row.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.click(control, cx)))
            })
            .into_any_element()
    }
}

/// The pane's label and value row, except that the control drops under its label
/// where the column is too narrow to hold both.
fn control_field(label: &'static str, value: impl IntoElement, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_start()
        .gap_x_3()
        .gap_y_1()
        .py_1()
        .border_b_1()
        .border_color(crate::style::hairline(theme))
        .child(div().w(px(84.)).flex_none().text_color(color(theme.role("fg-muted"))).child(label))
        .child(div().flex_1().min_w(px(POPUP_WIDTH)).child(value))
}

/// The question Change All asks, with the app's name as it is shown.
pub(crate) fn change_all_question(app: &str, extension: &str) -> String {
    format!("Use “{}” for all .{} documents?", display_text(app), display_text(extension))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_selection_reads_as_shared_or_mixed_and_leaves_links_out() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, app, link) =
            (dir.path().join("a.TXT"), dir.path().join("b.txt"), dir.path().join("Tool.app"), dir.path().join("link"));
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        std::fs::create_dir(&app).unwrap();
        std::os::unix::fs::symlink(&a, &link).unwrap();
        chmod(&a, 0o644);
        chmod(&b, 0o664);

        let files = read(&[a.clone(), b.clone(), link.clone()], 3).unwrap();
        assert_eq!(files.paths, [a.clone(), b.clone()], "the link is not changed");
        assert_eq!(files.access[0], Shared::All(Some(Access::ReadWrite)));
        assert_eq!(files.access[1], Shared::Mixed);
        assert_eq!(files.extension.as_deref(), Some("txt"));
        assert!(files.documents && !files.folders);

        let mixed = read(&[a.clone(), app.clone()], 2).unwrap();
        assert!(!mixed.documents && mixed.extension.is_none());
        assert_eq!(mixed.hideable, std::slice::from_ref(&a), "an app's extension is the system's to hide");

        assert!(files.owned && !files.directories);
        // Root's file: the owner-only controls go off for the whole selection.
        let theirs = read(&[a.clone(), PathBuf::from("/private/etc/hosts")], 2).unwrap();
        assert!(!theirs.owned);
        assert!(read(&[dir.path().to_path_buf(), app.clone()], 2).unwrap().directories);

        assert_eq!(read(&[link], 1), None, "a link alone has nothing to edit");
        let many = read(&[a], TAG_SCAN_CAP + 1).unwrap();
        assert!(many.truncated && many.paths.is_empty() && many.access == [Shared::Mixed; 3]);
    }
}
