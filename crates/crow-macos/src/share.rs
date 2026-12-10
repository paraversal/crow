//! Share… (`NSSharingServicePicker`): AirDrop, Mail, Messages and the other services the
//! system offers for the selection's files.
//!
//! The popover points at the row's icon and opens to its left, as Finder's does. Given a
//! whole row's width and a bottom edge, macOS 27 ignores the rectangle and attaches the
//! popover to the top center of the window, as it does for `standardShareMenuItem` (spike D0).

use std::cell::RefCell;
use std::path::PathBuf;

use objc2::rc::Retained;
use objc2::{AllocAnyThread, msg_send};
use objc2_app_kit::{NSSharingServicePicker, NSView};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSRectEdge, NSSize, NSURL};
use raw_window_handle::HasWindowHandle;

use crate::drag::ns_view;
use crate::main_thread;

/// A rectangle in the window's content, in GPUI's coordinates: points, origin at the top left.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShareAnchor {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

thread_local! {
    /// The picker on screen. AppKit does not promise to keep it alive while its popover shows.
    static PICKER: RefCell<Option<Retained<NSSharingServicePicker>>> = const { RefCell::new(None) };
}

/// Show the share picker for `paths`, its popover pointing at `anchor`. False when it
/// can't open (nothing to share, off the main thread, no window).
pub fn show_share_picker(window: &impl HasWindowHandle, paths: Vec<PathBuf>, anchor: ShareAnchor) -> bool {
    if paths.is_empty() {
        return false;
    }
    if main_thread().is_none() {
        return false;
    }
    let Some(view) = ns_view(window) else { return false };
    // Shown at once: unlike a context menu, the popover runs no tracking loop of its own.
    let picker = picker_for(&paths);
    let (rect, edge) = view_rect(&view, anchor);
    picker.showRelativeToRect_ofView_preferredEdge(rect, &view, edge);
    PICKER.with(|slot| *slot.borrow_mut() = Some(picker));
    true
}

fn picker_for(paths: &[PathBuf]) -> Retained<NSSharingServicePicker> {
    let urls: Vec<Retained<NSURL>> = paths.iter().map(|path| crate::ns_url(path)).collect();
    let items = NSArray::from_retained_slice(&urls);
    // SAFETY: NSURL conforms to NSPasteboardWriting, which initWithItems: asks of each item;
    // the array is only read through its NSObject interface.
    unsafe {
        let items: &NSArray = &*(Retained::as_ptr(&items).cast::<NSArray>());
        NSSharingServicePicker::initWithItems(NSSharingServicePicker::alloc(), items)
    }
}

/// `anchor` in the view's own coordinates, and the edge the popover opens from.
fn view_rect(view: &NSView, anchor: ShareAnchor) -> (NSRect, NSRectEdge) {
    // SAFETY: a plain getter on a live view.
    let flipped: bool = unsafe { msg_send![view, isFlipped] };
    let height = view.bounds().size.height;
    flip_anchor(anchor, flipped, height)
}

/// GPUI measures from the top; an unflipped AppKit view from the bottom. The popover opens
/// to the anchor's left, as Finder's does beside the row's icon.
fn flip_anchor(anchor: ShareAnchor, flipped: bool, view_height: f64) -> (NSRect, NSRectEdge) {
    let (x, y, w, h) =
        (f64::from(anchor.x), f64::from(anchor.y), f64::from(anchor.width.max(1.)), f64::from(anchor.height.max(1.)));
    if flipped {
        (NSRect::new(NSPoint::new(x, y), NSSize::new(w, h)), NSRectEdge::MinX)
    } else {
        (NSRect::new(NSPoint::new(x, view_height - y - h), NSSize::new(w, h)), NSRectEdge::MinX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unflipped_view_measures_the_anchor_from_the_bottom() {
        let anchor = ShareAnchor { x: 10., y: 100., width: 200., height: 24. };
        let (rect, edge) = flip_anchor(anchor, false, 600.);
        assert_eq!((rect.origin.x, rect.origin.y, rect.size.width, rect.size.height), (10., 476., 200., 24.));
        assert_eq!(edge, NSRectEdge::MinX);
        let (rect, edge) = flip_anchor(anchor, true, 600.);
        assert_eq!(rect.origin.y, 100.);
        assert_eq!(edge, NSRectEdge::MinX);
    }
}
