//! Native context menus (`NSMenu popUpContextMenu:withEvent:forView:`).
//!
//! The menu runs AppKit's tracking loop until the user picks an item or dismisses
//! it. That loop must not start inside a GPUI event handler (GPUI holds its `App`
//! borrow there, and its own main-queue timers would fire into it), so the menu
//! opens from a fresh main-queue turn, like Quick Look, and reports back through
//! `done`.

use std::cell::Cell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityGroupRole, NSApplication, NSBezierPath, NSColor, NSEvent, NSEventModifierFlags,
    NSMenu, NSMenuItem, NSResponder, NSView, NSWorkspace,
};
use objc2_foundation::{NSInteger, NSPoint, NSRect, NSSize, NSString};
use raw_window_handle::HasWindowHandle;

use crate::drag::ns_view;
use crate::main_thread;
use crate::quick_look::on_main_queue;

/// A key shortcut shown next to an item, in GPUI's key names (`"backspace"`, `"down"`, `"c"`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuShortcut {
    pub key: String,
    pub cmd: bool,
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuEntry {
    Item {
        title: String,
        shortcut: Option<MenuShortcut>,
        enabled: bool,
        /// Drawn with a check mark: the setting the line toggles is on.
        checked: bool,
    },
    Separator,
    /// A line that opens a submenu. Choosing one of its lines reports
    /// `SUBMENU_BASE + entry * SUBMENU_STRIDE + line`; see [`submenu_choice`].
    Submenu {
        title: String,
        lines: Vec<SubmenuLine>,
    },
    /// Finder's row of colour-tag dots. Clicking dot `n` reports
    /// [`submenu_index`]`(entry, n)`, as a submenu line would.
    ColorRow {
        dots: Vec<ColorDot>,
    },
}

/// How many of the selected items carry one colour tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DotState {
    None,
    Some,
    All,
}

/// One dot of the colour row: its colour (sRGB), the tag's name for VoiceOver,
/// and how many items carry it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColorDot {
    pub rgb: [u8; 3],
    pub name: String,
    pub state: DotState,
}

/// One line of a submenu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmenuLine {
    pub title: String,
    /// Drawn with a check mark.
    pub checked: bool,
    pub enabled: bool,
    /// Drawn with this file's Finder icon (an app's, in Open With).
    pub icon: Option<std::path::PathBuf>,
    /// A separator line, not a choice.
    pub separator: bool,
}

impl SubmenuLine {
    /// A plain line, checked or not.
    pub fn new(title: impl Into<String>, checked: bool) -> Self {
        SubmenuLine { title: title.into(), checked, enabled: true, icon: None, separator: false }
    }

    /// A separator between groups of lines.
    pub fn separator() -> Self {
        SubmenuLine { separator: true, ..SubmenuLine::new("", false) }
    }
}

/// A submenu line's choice is reported above any top-level index.
pub const SUBMENU_BASE: usize = 1_000_000;
/// Room for this many lines per submenu in the reported choice.
pub const SUBMENU_STRIDE: usize = 1_000;

/// The choice a submenu's `line` reports; the inverse of [`submenu_choice`].
pub fn submenu_index(entry: usize, line: usize) -> usize {
    SUBMENU_BASE + entry * SUBMENU_STRIDE + line
}

/// The `(entry, line)` a choice names, when it came from a submenu.
pub fn submenu_choice(chosen: usize) -> Option<(usize, usize)> {
    let offset = chosen.checked_sub(SUBMENU_BASE)?;
    Some((offset / SUBMENU_STRIDE, offset % SUBMENU_STRIDE))
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "CrowContextMenuTarget"]
    #[ivars = Cell<Option<NSInteger>>]
    struct MenuTarget;

    unsafe impl NSObjectProtocol for MenuTarget {}

    impl MenuTarget {
        #[unsafe(method(crowContextMenuChose:))]
        fn chose(&self, sender: &NSMenuItem) {
            self.ivars().set(Some(sender.tag()));
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Cell::new(None));
        // SAFETY: plain NSObject init.
        unsafe { msg_send![super(this), init] }
    }
}

/// Show `entries` as a context menu at the current mouse event in `window`.
/// `done` gets the index (into `entries`) of the chosen item, or `None` when the
/// menu was dismissed. Returns false (and never calls `done`) when there is no
/// event or view to open it from, e.g. off the main thread or in tests.
pub fn show_context_menu(
    window: &impl HasWindowHandle,
    entries: Vec<ContextMenuEntry>,
    done: impl FnOnce(Option<usize>) + 'static,
) -> bool {
    match capture_menu_anchor(window) {
        Some(anchor) => anchor.show(entries, done),
        None => false,
    }
}

/// Where a context menu opens: the window's view and the event (a right-click) that asked
/// for it, kept so the menu can open after its lines are read off the main thread.
pub struct MenuAnchor {
    view: Retained<NSView>,
    event: Retained<NSEvent>,
}

/// The anchor for a menu at the current event in `window`; `None` when there is no event or
/// view to open it from (off the main thread, in tests).
pub fn capture_menu_anchor(window: &impl HasWindowHandle) -> Option<MenuAnchor> {
    let mtm = main_thread()?;
    let view = ns_view(window)?;
    let event = NSApplication::sharedApplication(mtm).currentEvent()?;
    Some(MenuAnchor { view, event })
}

impl MenuAnchor {
    /// Show `entries` at the captured event, as [`show_context_menu`] does.
    pub fn show(self, entries: Vec<ContextMenuEntry>, done: impl FnOnce(Option<usize>) + 'static) -> bool {
        let Some(mtm) = main_thread() else { return false };
        let MenuAnchor { view, event } = self;
        show_at(mtm, view, event, entries, done);
        true
    }
}

fn show_at(
    mtm: MainThreadMarker,
    view: Retained<NSView>,
    event: Retained<NSEvent>,
    entries: Vec<ContextMenuEntry>,
    done: impl FnOnce(Option<usize>) + 'static,
) {
    let done = Cell::new(Some(done));
    on_main_queue(move || {
        let Some(done) = done.take() else { return };
        let target = MenuTarget::new(mtm);
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));
        menu.setAutoenablesItems(false);
        for (ix, entry) in entries.iter().enumerate() {
            let item = match entry {
                ContextMenuEntry::Separator => NSMenuItem::separatorItem(mtm),
                ContextMenuEntry::Submenu { title, lines } => {
                    let item = NSMenuItem::new(mtm);
                    item.setTitle(&NSString::from_str(title));
                    let sub = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
                    sub.setAutoenablesItems(false);
                    for (line, entry) in lines.iter().enumerate() {
                        if entry.separator {
                            sub.addItem(&NSMenuItem::separatorItem(mtm));
                            continue;
                        }
                        // SAFETY: the selector is implemented by MenuTarget, set as the target below.
                        let child = unsafe {
                            NSMenuItem::initWithTitle_action_keyEquivalent(
                                NSMenuItem::alloc(mtm),
                                &NSString::from_str(&entry.title),
                                Some(sel!(crowContextMenuChose:)),
                                &NSString::from_str(""),
                            )
                        };
                        // SAFETY: the target outlives the menu: both live until this block returns.
                        unsafe { child.setTarget(Some(&*target as &AnyObject)) };
                        child.setTag(submenu_index(ix, line) as NSInteger);
                        child.setState(if entry.checked { 1 } else { 0 });
                        child.setEnabled(entry.enabled);
                        if let Some(icon) = &entry.icon {
                            // An app's icon, as Finder's Open With draws it. NSWorkspace caches
                            // icons; a few apps cost ~2 ms cold, like a row's icon (#47).
                            let image = NSWorkspace::sharedWorkspace().iconForFile(&crate::ns_string(icon));
                            image.setSize(NSSize::new(16., 16.));
                            child.setImage(Some(&image));
                        }
                        sub.addItem(&child);
                    }
                    item.setSubmenu(Some(&sub));
                    item
                }
                ContextMenuEntry::ColorRow { dots } => {
                    color_row_item(mtm, dots, &target, submenu_index(ix, 0) as NSInteger)
                }
                ContextMenuEntry::Item { title, shortcut, enabled, checked } => {
                    let key = shortcut.as_ref().map_or_else(String::new, |s| key_equivalent(&s.key));
                    // SAFETY: the selector is implemented by MenuTarget, set as the target below.
                    let item = unsafe {
                        NSMenuItem::initWithTitle_action_keyEquivalent(
                            NSMenuItem::alloc(mtm),
                            &NSString::from_str(title),
                            Some(sel!(crowContextMenuChose:)),
                            &NSString::from_str(&key),
                        )
                    };
                    if let Some(shortcut) = shortcut {
                        item.setKeyEquivalentModifierMask(modifier_mask(shortcut));
                        item.setAllowsAutomaticKeyEquivalentLocalization(false);
                    }
                    // SAFETY: the target outlives the menu: both live until this block returns.
                    unsafe { item.setTarget(Some(&*target as &AnyObject)) };
                    item.setTag(ix as NSInteger);
                    item.setEnabled(*enabled);
                    item.setState(if *checked { 1 } else { 0 });
                    item
                }
            };
            menu.addItem(&item);
        }
        // Blocks in AppKit's tracking loop until the menu closes.
        NSMenu::popUpContextMenu_withEvent_forView(&menu, &event, &view);
        done(target.ivars().get().and_then(|tag| usize::try_from(tag).ok()));
    });
}

fn modifier_mask(shortcut: &MenuShortcut) -> NSEventModifierFlags {
    let mut mask = NSEventModifierFlags::empty();
    for (on, flag) in [
        (shortcut.cmd, NSEventModifierFlags::Command),
        (shortcut.ctrl, NSEventModifierFlags::Control),
        (shortcut.alt, NSEventModifierFlags::Option),
        (shortcut.shift, NSEventModifierFlags::Shift),
    ] {
        if on {
            mask |= flag;
        }
    }
    mask
}

/// AppKit's key-equivalent string for a GPUI key name (as GPUI's own menu bar does).
fn key_equivalent(key: &str) -> String {
    let code: u32 = match key {
        "space" => 0x20,
        "backspace" => 0x08,
        "enter" => 0x0d,
        "escape" => 0x1b,
        "tab" => 0x09,
        "delete" => 0x7f,
        "up" => 0xF700,
        "down" => 0xF701,
        "left" => 0xF702,
        "right" => 0xF703,
        "home" => 0xF729,
        "end" => 0xF72B,
        "pageup" => 0xF72C,
        "pagedown" => 0xF72D,
        other => return other.to_owned(),
    };
    char::from_u32(code).map(String::from).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_keys_become_appkit_equivalents() {
        assert_eq!(key_equivalent("backspace"), "\u{8}");
        assert_eq!(key_equivalent("down"), "\u{F701}");
        assert_eq!(key_equivalent("c"), "c");
        assert_eq!(key_equivalent("["), "[");
    }
}

// ---- Finder's colour row: a custom view in a menu item. ----

const DOT: f64 = 14.0;
const DOT_GAP: f64 = 8.0;
/// Where the first dot starts: the menu's text inset.
const ROW_INSET: f64 = 20.0;
const ROW_HEIGHT: f64 = 26.0;

struct ColorRowState {
    dots: Vec<ColorDot>,
    target: Retained<MenuTarget>,
    /// The choice reported for dot 0 (`submenu_index(entry, 0)`).
    base: NSInteger,
}

define_class!(
    // SAFETY: NSView's subclassing requirements are met: drawing and events only, no Drop impl.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "CrowTagColorRow"]
    #[ivars = std::cell::RefCell<Option<ColorRowState>>]
    struct ColorRowView;

    unsafe impl NSObjectProtocol for ColorRowView {}

    impl ColorRowView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let state = self.ivars().borrow();
            let Some(state) = state.as_ref() else { return };
            for (at, dot) in state.dots.iter().enumerate() {
                let rect = dot_rect(at);
                let [r, g, b] = dot.rgb.map(|c| f64::from(c) / 255.0);
                NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0).setFill();
                NSBezierPath::bezierPathWithOvalInRect(rect).fill();
                // A white mark inside, as Finder's: a check on all items, a dash on some.
                let mark = NSBezierPath::bezierPath();
                let (x, y) = (rect.origin.x, rect.origin.y);
                match dot.state {
                    DotState::All => {
                        mark.moveToPoint(NSPoint::new(x + 4.0, y + 7.5));
                        mark.lineToPoint(NSPoint::new(x + 6.3, y + 9.8));
                        mark.lineToPoint(NSPoint::new(x + 10.2, y + 4.6));
                    }
                    DotState::Some => {
                        mark.moveToPoint(NSPoint::new(x + 4.0, y + DOT / 2.0));
                        mark.lineToPoint(NSPoint::new(x + DOT - 4.0, y + DOT / 2.0));
                    }
                    DotState::None => continue,
                }
                NSColor::whiteColor().setStroke();
                mark.setLineWidth(1.8);
                mark.stroke();
            }
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            let hit = {
                let state = self.ivars().borrow();
                state.as_ref().and_then(|state| {
                    let at = dot_at(point.x, state.dots.len())?;
                    Some((state.target.clone(), state.base + at as NSInteger))
                })
            };
            let Some((target, choice)) = hit else { return };
            target.ivars().set(Some(choice));
            // SAFETY: the item belongs to the menu being tracked, which outlives this call.
            if let Some(menu) = self.enclosingMenuItem().and_then(|item| unsafe { item.menu() }) {
                menu.cancelTracking();
            }
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }
    }
);

/// Dot `at`'s rectangle in the row (flipped: y grows down).
fn dot_rect(at: usize) -> NSRect {
    let x = ROW_INSET + at as f64 * (DOT + DOT_GAP);
    NSRect::new(NSPoint::new(x, (ROW_HEIGHT - DOT) / 2.0), NSSize::new(DOT, DOT))
}

/// The dot under `x`, counting the gap around a dot as its own (an easier target).
fn dot_at(x: f64, dots: usize) -> Option<usize> {
    let from = x - ROW_INSET + DOT_GAP / 2.0;
    if from < 0.0 {
        return None;
    }
    let at = (from / (DOT + DOT_GAP)) as usize;
    (at < dots).then_some(at)
}

fn color_row_item(
    mtm: MainThreadMarker,
    dots: &[ColorDot],
    target: &Retained<MenuTarget>,
    base: NSInteger,
) -> Retained<NSMenuItem> {
    let width = ROW_INSET * 2.0 + dots.len() as f64 * (DOT + DOT_GAP);
    let view = ColorRowView::alloc(mtm).set_ivars(std::cell::RefCell::new(Some(ColorRowState {
        dots: dots.to_vec(),
        target: target.clone(),
        base,
    })));
    // SAFETY: NSView's designated initializer.
    let view: Retained<ColorRowView> = unsafe {
        msg_send![super(view), initWithFrame: NSRect::new(NSPoint::new(0., 0.), NSSize::new(width, ROW_HEIGHT))]
    };
    // VoiceOver reads the row as one group naming the colours and which are set;
    // Tags… just below is the keyboard and VoiceOver route to the same change.
    let described: Vec<String> = dots
        .iter()
        .map(|dot| match dot.state {
            DotState::All => format!("{} (on)", dot.name),
            DotState::Some => format!("{} (some)", dot.name),
            DotState::None => dot.name.clone(),
        })
        .collect();
    view.setAccessibilityElement(true);
    view.setAccessibilityRole(Some(unsafe { NSAccessibilityGroupRole }));
    view.setAccessibilityLabel(Some(&NSString::from_str(&format!("Tag colours: {}", described.join(", ")))));
    let item = NSMenuItem::new(mtm);
    item.setView(Some(&view));
    item
}

#[cfg(test)]
mod color_row_tests {
    use super::*;

    #[test]
    fn a_click_lands_on_the_nearest_dot() {
        assert_eq!(dot_at(ROW_INSET + 1.0, 7), Some(0));
        assert_eq!(dot_at(ROW_INSET - 3.0, 7), Some(0), "the gap before the first dot counts");
        assert_eq!(dot_at(ROW_INSET - 6.0, 7), None);
        assert_eq!(dot_at(ROW_INSET + (DOT + DOT_GAP) * 6.0 + DOT / 2.0, 7), Some(6));
        assert_eq!(dot_at(ROW_INSET + (DOT + DOT_GAP) * 7.0, 7), None);
    }
}
