//! The file list's right-click menus, built from `palette::COMMANDS` so their titles,
//! actions and shortcuts are the menu bar's and the palette's. `crow_macos` shows
//! them as native menus; the chosen command runs as its action on the list.

use crow_macos::{ContextMenuEntry, MenuShortcut, SubmenuLine};
use gpui::{App, KeyBinding};

use crate::keys::{self, KeyScope};
use crate::palette::{COMMANDS, Command, CommandId};
use crate::ui::Ui;

/// What was right-clicked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKind {
    /// A row, or the selection it belongs to.
    Items,
    /// Empty space: the folder shown.
    Folder,
    /// A row in the Trash: Finder's Trash menu, Put Back first.
    TrashItems,
    /// Empty space in the Trash.
    TrashFolder,
}

/// One line of a menu: a command, or a separator (`None`).
pub type Slot = Option<CommandId>;

const ITEMS: &[Slot] = &[
    Some(CommandId::Open),
    Some(CommandId::OpenWith),
    Some(CommandId::ShowPackageContents),
    Some(CommandId::QuickLook),
    Some(CommandId::ShowInfo),
    None,
    Some(CommandId::Rename),
    Some(CommandId::Duplicate),
    Some(CommandId::Compress),
    Some(CommandId::MakeAlias),
    Some(CommandId::MakeSymlink),
    Some(CommandId::ShowOriginal),
    Some(CommandId::Copy),
    Some(CommandId::Cut),
    Some(CommandId::Paste),
    None,
    Some(CommandId::CopyPath),
    Some(CommandId::Share),
    Some(CommandId::ShowInFinder),
    Some(CommandId::OpenTerminal),
    Some(CommandId::ShowSpaceUsed),
    None,
    Some(CommandId::DownloadNow),
    Some(CommandId::RemoveDownload),
    Some(CommandId::KeepDownloaded),
    None,
    // New items always land in the shown folder, as Finder's New Folder does,
    // even when the row under the pointer is a folder (F7.2).
    Some(CommandId::NewFolder),
    Some(CommandId::NewFile),
    None,
    Some(CommandId::AddToSidebar),
    None,
    Some(CommandId::MoveToTrash),
    None,
    // Finder's place: the colour dots, then Tags…, at the end.
    Some(CommandId::TagColors),
    Some(CommandId::EditTags),
];

const FOLDER: &[Slot] = &[
    Some(CommandId::NewFolder),
    Some(CommandId::NewFile),
    None,
    Some(CommandId::Paste),
    None,
    Some(CommandId::CopyPath),
    Some(CommandId::ShowInFinder),
    Some(CommandId::OpenTerminal),
    Some(CommandId::ShowSpaceUsed),
];

const TRASH_ITEMS: &[Slot] = &[
    Some(CommandId::Open),
    Some(CommandId::QuickLook),
    Some(CommandId::ShowInfo),
    None,
    Some(CommandId::PutBack),
    None,
    Some(CommandId::Copy),
    Some(CommandId::CopyPath),
    Some(CommandId::ShowInFinder),
    None,
    Some(CommandId::DeletePermanently),
    None,
    Some(CommandId::EmptyTrash),
];

const TRASH_FOLDER: &[Slot] =
    &[Some(CommandId::EmptyTrash), None, Some(CommandId::CopyPath), Some(CommandId::ShowInFinder)];

pub fn slots(kind: MenuKind) -> &'static [Slot] {
    match kind {
        MenuKind::Items => ITEMS,
        MenuKind::Folder => FOLDER,
        MenuKind::TrashItems => TRASH_ITEMS,
        MenuKind::TrashFolder => TRASH_FOLDER,
    }
}

/// The menu's visible slots. Building the menu and dispatching a chosen index
/// both use this list.
pub fn slots_for(kind: MenuKind, groups: Groups) -> Vec<Slot> {
    let all = slots(kind);
    let is_cloud = |slot: &Slot| {
        matches!(slot, Some(CommandId::DownloadNow | CommandId::RemoveDownload | CommandId::KeepDownloaded))
    };
    let cloud = groups.cloud;
    let mut out = Vec::with_capacity(all.len());
    let mut skip_separator = false;
    for slot in all {
        if (!groups.link && *slot == Some(CommandId::ShowOriginal))
            || (!groups.has_package && *slot == Some(CommandId::ShowPackageContents))
            || (!groups.open_with && *slot == Some(CommandId::OpenWith))
        {
            // One line inside a run: no separator to drop.
        } else if !cloud && is_cloud(slot) {
            skip_separator = true;
        } else if !cloud && skip_separator && slot.is_none() {
            skip_separator = false;
        } else {
            skip_separator = false;
            out.push(*slot);
        }
    }
    out
}

/// The lines of a menu that only show when they apply, the way Finder's iCloud lines
/// only show for iCloud items: a disabled line would only be clutter there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Groups {
    /// Download Now, Remove Download, Keep Downloaded (and their separator).
    pub cloud: bool,
    /// Show Original: the item under the cursor is an alias or a symbolic link.
    pub link: bool,
    /// Show Package Contents: the item under the cursor is a package.
    pub has_package: bool,
    /// Open With ▸: every selected item is a file or a package (Finder offers no Open With
    /// on a folder).
    pub open_with: bool,
}

impl Groups {
    pub const NONE: Groups = Groups { cloud: false, link: false, has_package: false, open_with: false };
    #[cfg(test)]
    pub const ALL: Groups = Groups { cloud: true, link: true, has_package: true, open_with: true };
}

/// What decides which items can act right now.
#[derive(Clone, Copy, Debug, Default)]
pub struct MenuState {
    pub selected: usize,
    pub selected_folders: usize,
    pub can_paste: bool,
    /// The selection holds an iCloud item that Download Now applies to.
    pub can_download: bool,
    /// The selection holds an iCloud item that Remove Download applies to.
    pub can_remove_download: bool,
    /// Keep Downloaded applies to the selection.
    pub can_keep: bool,
    /// Every iCloud item selected is already kept: the line shows checked.
    pub kept: bool,
    /// The selection sits on a read-only volume: nothing new can be made beside it.
    pub read_only: bool,
    /// The item under the cursor is an alias or a symbolic link (Show Original).
    pub has_link: bool,
    pub has_package: bool,
    /// The selection can be opened in an app (Open With ▸).
    pub can_open_with: bool,
    /// In the Trash: every selected item has a known original location.
    pub can_put_back: bool,
}

impl MenuState {
    /// The selection holds an iCloud item: the iCloud group is in the menu.
    pub fn has_cloud(self) -> bool {
        self.can_keep
    }

    /// Which conditional groups the menu shows.
    pub fn groups(self) -> Groups {
        Groups {
            cloud: self.has_cloud(),
            link: self.has_link,
            has_package: self.has_package,
            open_with: self.can_open_with,
        }
    }
}

pub fn enabled(id: CommandId, state: MenuState) -> bool {
    match id {
        CommandId::Paste => state.can_paste,
        // One item edits in place; two or more open the batch sheet.
        CommandId::Rename => state.selected >= 1,
        // Only folders go in the sidebar.
        CommandId::AddToSidebar => state.selected_folders > 0,
        // One row has a folder (a file's parent); a multi-selection has no "here".
        CommandId::OpenTerminal => state.selected <= 1,
        // One folder selected, or nothing (the shown folder).
        CommandId::ShowSpaceUsed => state.selected == 0 || (state.selected == 1 && state.selected_folders == 1),
        CommandId::DownloadNow => state.can_download,
        CommandId::RemoveDownload => state.can_remove_download,
        CommandId::KeepDownloaded => state.can_keep,
        CommandId::Share => state.selected >= 1,
        CommandId::PutBack => state.can_put_back,
        CommandId::Compress | CommandId::MakeAlias | CommandId::MakeSymlink => state.selected >= 1 && !state.read_only,
        _ => true,
    }
}

pub fn command(id: CommandId) -> &'static Command {
    COMMANDS.iter().find(|command| command.id == id).expect("every menu command is registered")
}

/// The title the menu bar uses, so both menus read the same.
pub fn title(command: &Command) -> &'static str {
    command.menu.map_or(command.label, |slot| slot.title)
}

/// Compress's line names what it will archive, as Finder's does: "Compress “a.png”"
/// for one item, "Compress 3 Items" for several. `names` are the selected items'.
pub fn compress_title(names: &[String]) -> String {
    match names {
        [one] => format!("Compress “{}”", crate::style::display_text(one)),
        _ => format!("Compress {} Items", names.len()),
    }
}

/// The native menu's lines for `kind`. `selection` names the selected items, for the
/// lines whose title names them (Compress).
pub fn entries(
    kind: MenuKind,
    state: MenuState,
    scope: KeyScope,
    selection: &[String],
    cx: &App,
) -> Vec<ContextMenuEntry> {
    slots_for(kind, state.groups())
        .iter()
        .map(|slot| match slot {
            None => ContextMenuEntry::Separator,
            // The pane fills in the apps once they are read off the main thread.
            Some(CommandId::OpenWith) => ContextMenuEntry::Submenu { title: "Open With".to_owned(), lines: Vec::new() },
            // The pane fills in which colours the selection carries once its tags are read.
            Some(CommandId::TagColors) => ContextMenuEntry::ColorRow { dots: color_dots(&[], cx) },
            Some(id) => {
                let command = command(*id);
                let title = match id {
                    CommandId::Compress if !selection.is_empty() => compress_title(selection),
                    _ => title(command).to_owned(),
                };
                let key_scope = if *id == CommandId::PutBack { KeyScope::Trash } else { scope };
                ContextMenuEntry::Item {
                    title,
                    shortcut: shortcut(command, key_scope, cx),
                    enabled: enabled(*id, state),
                    checked: *id == CommandId::KeepDownloaded && state.kept,
                }
            }
        })
        .collect()
}

/// The colour row's dots for items carrying `items`' tags, in Finder's order.
/// With no items every dot is plain.
pub fn color_dots(items: &[Vec<crow_fs::tags::Tag>], cx: &App) -> Vec<crow_macos::ColorDot> {
    use crow_core::tag_edit::TagState;
    let theme = &cx.global::<Ui>().theme;
    let names = crow_fs::tags::label_names();
    let states = crow_core::tag_edit::color_row_states(items);
    crow_fs::tags::COLOR_ROW
        .iter()
        .zip(states)
        .map(|(color, state)| {
            let rgb = crate::tags::tag_rgb(*color, theme).map_or(0x80_80_80, |rgb| rgb.0);
            crow_macos::ColorDot {
                rgb: [(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8],
                name: names[usize::from(*color)].clone(),
                state: match state {
                    TagState::None => crow_macos::DotState::None,
                    TagState::Some => crow_macos::DotState::Some,
                    TagState::All => crow_macos::DotState::All,
                },
            }
        })
        .collect()
}

/// Open With ▸'s lines: the apps, the shared default first and marked, then Other….
/// Line `n < apps.len()` is `apps[n]`; the last line is Other….
pub fn open_with_lines(apps: &crow_macos::OpenWithApps) -> Vec<SubmenuLine> {
    let mut lines: Vec<SubmenuLine> = apps
        .apps
        .iter()
        .enumerate()
        .map(|(at, app)| {
            let title = if at == 0 && apps.has_default { format!("{} (default)", app.name) } else { app.name.clone() };
            SubmenuLine { icon: Some(app.path.clone()), ..SubmenuLine::new(title, false) }
        })
        .collect();
    if lines.is_empty() {
        lines.push(SubmenuLine { enabled: false, ..SubmenuLine::new("No apps", false) });
    }
    lines.push(SubmenuLine::separator());
    lines.push(SubmenuLine::new("Other…", false));
    lines
}

/// What was right-clicked in the sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarMenuKind {
    Favorite,
    /// A built-in place favorite (`Recents`): no folder path, so no Copy Path or Show in Finder.
    Place,
    /// The Trash place favorite: adds Empty Trash….
    TrashPlace,
    Recent,
    /// The iCloud Drive row.
    ICloud,
    Volume,
    Plugin,
    SavedQuery,
    /// A repository row in the Projects section.
    Project,
}

/// A menu line with its own title when the row needs other words than the menu
/// bar's. `None` is a separator.
pub type TitledSlot = Option<(CommandId, Option<&'static str>)>;

const SIDEBAR_FAVORITE: &[TitledSlot] = &[
    Some((CommandId::Open, None)),
    Some((CommandId::NewTab, Some("Open in New Tab"))),
    None,
    Some((CommandId::CopyPath, None)),
    Some((CommandId::ShowInFinder, None)),
    None,
    Some((CommandId::MoveFavoriteUp, Some("Move Up"))),
    Some((CommandId::MoveFavoriteDown, Some("Move Down"))),
    None,
    Some((CommandId::RemoveFromSidebar, None)),
];

const SIDEBAR_PLACE: &[TitledSlot] = &[
    Some((CommandId::Open, None)),
    Some((CommandId::NewTab, Some("Open in New Tab"))),
    None,
    Some((CommandId::MoveFavoriteUp, Some("Move Up"))),
    Some((CommandId::MoveFavoriteDown, Some("Move Down"))),
    None,
    Some((CommandId::RemoveFromSidebar, None)),
];

const SIDEBAR_TRASH_PLACE: &[TitledSlot] = &[
    Some((CommandId::Open, None)),
    Some((CommandId::NewTab, Some("Open in New Tab"))),
    None,
    Some((CommandId::EmptyTrash, None)),
    None,
    Some((CommandId::MoveFavoriteUp, Some("Move Up"))),
    Some((CommandId::MoveFavoriteDown, Some("Move Down"))),
    None,
    Some((CommandId::RemoveFromSidebar, None)),
];

const SIDEBAR_RECENT: &[TitledSlot] = &[
    Some((CommandId::Open, None)),
    Some((CommandId::NewTab, Some("Open in New Tab"))),
    None,
    Some((CommandId::CopyPath, None)),
    Some((CommandId::ShowInFinder, None)),
    None,
    Some((CommandId::AddToSidebar, None)),
    Some((CommandId::RemoveFromSidebar, Some("Remove from Recent"))),
];

const SIDEBAR_ICLOUD: &[TitledSlot] = &[
    Some((CommandId::Open, None)),
    Some((CommandId::NewTab, Some("Open in New Tab"))),
    None,
    Some((CommandId::CopyPath, None)),
    Some((CommandId::ShowInFinder, None)),
    None,
    Some((CommandId::AddToSidebar, None)),
];

const SIDEBAR_VOLUME: &[TitledSlot] = &[
    Some((CommandId::Open, None)),
    Some((CommandId::NewTab, Some("Open in New Tab"))),
    None,
    Some((CommandId::CopyPath, None)),
    Some((CommandId::ShowInFinder, None)),
    Some((CommandId::ShowSpaceUsed, None)),
    None,
    Some((CommandId::Eject, None)),
];

const SIDEBAR_PLUGIN: &[TitledSlot] =
    &[Some((CommandId::Open, None)), Some((CommandId::NewTab, Some("Open in New Tab")))];

const SIDEBAR_SAVED_QUERY: &[TitledSlot] = &[
    Some((CommandId::Open, None)),
    Some((CommandId::NewTab, Some("Open in New Tab"))),
    None,
    Some((CommandId::EditSavedSearch, Some("Edit Saved Search…"))),
    Some((CommandId::RemoveSavedSearch, Some("Remove Saved Search"))),
];

const SIDEBAR_PROJECT: &[TitledSlot] = &[
    Some((CommandId::Open, None)),
    Some((CommandId::NewTab, Some("Open in New Tab"))),
    None,
    Some((CommandId::RefreshProjects, None)),
    Some((CommandId::RemoveProjectRoot, Some("Clear Projects Root"))),
];

pub fn sidebar_slots(kind: SidebarMenuKind) -> &'static [TitledSlot] {
    match kind {
        SidebarMenuKind::Favorite => SIDEBAR_FAVORITE,
        SidebarMenuKind::Place => SIDEBAR_PLACE,
        SidebarMenuKind::TrashPlace => SIDEBAR_TRASH_PLACE,
        SidebarMenuKind::Recent => SIDEBAR_RECENT,
        SidebarMenuKind::ICloud => SIDEBAR_ICLOUD,
        SidebarMenuKind::Volume => SIDEBAR_VOLUME,
        SidebarMenuKind::Plugin => SIDEBAR_PLUGIN,
        SidebarMenuKind::SavedQuery => SIDEBAR_SAVED_QUERY,
        SidebarMenuKind::Project => SIDEBAR_PROJECT,
    }
}

/// What decides which sidebar lines can act.
#[derive(Clone, Copy, Debug, Default)]
pub struct SidebarMenuState {
    pub can_move_up: bool,
    pub can_move_down: bool,
    pub ejectable: bool,
    /// The row sits under a configured Projects root that can be removed.
    pub removable_root: bool,
    /// The Trash is positively known to be empty.
    pub trash_empty: bool,
}

pub fn sidebar_enabled(id: CommandId, state: SidebarMenuState) -> bool {
    match id {
        CommandId::MoveFavoriteUp => state.can_move_up,
        CommandId::MoveFavoriteDown => state.can_move_down,
        CommandId::Eject => state.ejectable,
        CommandId::RemoveProjectRoot => state.removable_root,
        CommandId::EmptyTrash => !state.trash_empty,
        _ => true,
    }
}

/// The native menu's lines for a sidebar row. Only keys that act on the sidebar's
/// cursor row show: ⌘T or ⇧⌘C there would act on the list, not on this row.
pub fn sidebar_entries(kind: SidebarMenuKind, state: SidebarMenuState, cx: &App) -> Vec<ContextMenuEntry> {
    sidebar_slots(kind)
        .iter()
        .map(|slot| match slot {
            None => ContextMenuEntry::Separator,
            Some((id, own_title)) => {
                let command = command(*id);
                let row_key = *id == CommandId::Open || command.scope == KeyScope::Sidebar;
                ContextMenuEntry::Item {
                    title: own_title.unwrap_or_else(|| title(command)).to_owned(),
                    shortcut: row_key.then(|| shortcut(command, KeyScope::Sidebar, cx)).flatten(),
                    enabled: sidebar_enabled(*id, state),
                    checked: false,
                }
            }
        })
        .collect()
}

/// A folder-menu command the toolbar can pin.
#[derive(Clone, Copy, Debug)]
pub struct Pin {
    /// The id in `settings.toml`'s `toolbar_pins` (one of `crow_core::toolbar::PINNABLE`).
    pub id: &'static str,
    pub command: CommandId,
    /// The button's selector, for tests and the fuzzer.
    pub selector: &'static str,
    pub glyph: crate::icons::Glyph,
}

/// The pinnable commands in menu order.
pub fn pinnable() -> Vec<Pin> {
    use crate::icons::Glyph;
    let glyph = |id: &str| match id {
        "new-folder" => (Glyph::NewFolder, "toolbar-pin-new-folder"),
        "new-file" => (Glyph::NewFile, "toolbar-pin-new-file"),
        "paste" => (Glyph::Paste, "toolbar-pin-paste"),
        "copy-path" => (Glyph::CopyPath, "toolbar-pin-copy-path"),
        "show-in-finder" => (Glyph::Reveal, "toolbar-pin-show-in-finder"),
        "open-terminal" => (Glyph::Terminal, "toolbar-pin-open-terminal"),
        "share" => (Glyph::Share, "toolbar-pin-share"),
        other => unreachable!("{other} is not a pinnable id"),
    };
    crow_core::toolbar::PINNABLE
        .iter()
        .map(|id| {
            let command =
                COMMANDS.iter().find(|command| command.id.key() == *id).expect("every pinnable id is a command");
            let (glyph, selector) = glyph(id);
            Pin { id, command: command.id, selector, glyph }
        })
        .collect()
}

/// The toolbar folder menu: the folder's menu (`Folder`) and a Pin to Toolbar submenu with a
/// check beside what is pinned. Submenu line `n` is `pinnable()[n]`.
pub fn toolbar_entries(state: MenuState, pins: &[String], cx: &App) -> Vec<ContextMenuEntry> {
    let mut entries = entries(MenuKind::Folder, state, KeyScope::List, &[], cx);
    entries.push(ContextMenuEntry::Separator);
    entries.push(ContextMenuEntry::Submenu {
        title: "Pin to Toolbar".to_owned(),
        lines: pinnable()
            .into_iter()
            .map(|pin| SubmenuLine::new(title(command(pin.command)), crow_core::toolbar::is_pinned(pins, pin.id)))
            .collect(),
    });
    entries
}

/// A path-bar segment's menu: the folder it names, which is the shown one for
/// the last segment, so only that one offers New Folder, New File and Paste.
const PATH_FOLDER: &[TitledSlot] = &[
    Some((CommandId::Open, None)),
    Some((CommandId::NewTab, Some("Open in New Tab"))),
    None,
    Some((CommandId::CopyPath, None)),
    Some((CommandId::ShowInFinder, None)),
    Some((CommandId::OpenTerminal, None)),
    Some((CommandId::ShowSpaceUsed, None)),
    None,
    Some((CommandId::AddToSidebar, None)),
];

const PATH_SHOWN_FOLDER: &[TitledSlot] = &[
    Some((CommandId::Open, None)),
    Some((CommandId::NewTab, Some("Open in New Tab"))),
    None,
    Some((CommandId::NewFolder, None)),
    Some((CommandId::NewFile, None)),
    Some((CommandId::Paste, None)),
    None,
    Some((CommandId::CopyPath, None)),
    Some((CommandId::ShowInFinder, None)),
    Some((CommandId::OpenTerminal, None)),
    Some((CommandId::ShowSpaceUsed, None)),
    None,
    Some((CommandId::AddToSidebar, None)),
];

const PATH_FILE: &[TitledSlot] =
    &[Some((CommandId::Open, None)), None, Some((CommandId::CopyPath, None)), Some((CommandId::ShowInFinder, None))];

/// The lines for a path segment: a file, a folder, or the folder shown.
pub fn path_slots(is_dir: bool, shown: bool) -> &'static [TitledSlot] {
    match (is_dir, shown) {
        (false, _) => PATH_FILE,
        (true, false) => PATH_FOLDER,
        (true, true) => PATH_SHOWN_FOLDER,
    }
}

/// The native menu's lines for a path segment. Only the shown folder's lines carry
/// keys, since the keys act on the list; Open is dimmed there, as the click does nothing.
pub fn path_entries(slots: &[TitledSlot], shown: bool, can_paste: bool, cx: &App) -> Vec<ContextMenuEntry> {
    slots
        .iter()
        .map(|slot| match slot {
            None => ContextMenuEntry::Separator,
            Some((id, own_title)) => {
                let command = command(*id);
                let list_key = matches!(id, CommandId::NewFolder | CommandId::NewFile | CommandId::Paste);
                ContextMenuEntry::Item {
                    title: own_title.unwrap_or_else(|| title(command)).to_owned(),
                    shortcut: (shown && list_key).then(|| shortcut(command, KeyScope::List, cx)).flatten(),
                    enabled: match id {
                        CommandId::Open => !shown,
                        CommandId::Paste => can_paste,
                        _ => true,
                    },
                    checked: false,
                }
            }
        })
        .collect()
}

/// Search results: the row's own menu. Reveal is the search panel's ⌘R, which
/// closes search and shows the result in its folder.
const SEARCH: &[TitledSlot] = &[
    Some((CommandId::Open, None)),
    Some((CommandId::ShowPackageContents, None)),
    Some((CommandId::SearchReveal, Some("Reveal in Folder"))),
    Some((CommandId::QuickLook, None)),
    Some((CommandId::ShowInfo, None)),
    None,
    Some((CommandId::Copy, None)),
    Some((CommandId::Cut, None)),
    Some((CommandId::CopyPath, None)),
    Some((CommandId::Share, None)),
    Some((CommandId::EditTags, None)),
    None,
    Some((CommandId::MoveToTrash, None)),
];

pub fn search_slots(has_package: bool) -> impl Iterator<Item = TitledSlot> {
    SEARCH.iter().copied().filter(move |slot| has_package || *slot != Some((CommandId::ShowPackageContents, None)))
}

/// The native menu's lines for a search result.
pub fn search_entries(has_package: bool, cx: &App) -> Vec<ContextMenuEntry> {
    search_slots(has_package)
        .map(|slot| match slot {
            None => ContextMenuEntry::Separator,
            Some((id, own_title)) => {
                let command = command(id);
                ContextMenuEntry::Item {
                    title: own_title.unwrap_or_else(|| title(command)).to_owned(),
                    shortcut: shortcut(command, KeyScope::SearchResults, cx),
                    enabled: true,
                    checked: false,
                }
            }
        })
        .collect()
}

/// The shortcut a native menu can show: the winning single-keystroke binding in
/// `scope`. Vim chords like `y y` can't be shown, so ⌘C stays visible with the Vim layer on.
fn shortcut(command: &Command, scope: KeyScope, cx: &App) -> Option<MenuShortcut> {
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let stack = keys::context_stack(scope, cx.global::<Ui>().settings.keymap);
    let binding: Option<KeyBinding> = keymap
        .bindings_for_action(command.action)
        .rev()
        .filter(|binding| binding.keystrokes().len() == 1)
        .find(|binding| {
            let (resolved, _) = keymap.bindings_for_input(binding.keystrokes(), &stack);
            resolved.first().is_some_and(|found| found.action().partial_eq(command.action))
        })
        .cloned();
    let keystroke = binding?.keystrokes().first()?.clone();
    let modifiers = keystroke.modifiers();
    Some(MenuShortcut {
        key: keystroke.key().to_owned(),
        cmd: modifiers.platform,
        shift: modifiers.shift,
        alt: modifiers.alt,
        ctrl: modifiers.control,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_slot_is_a_registered_command_without_doubled_separators() {
        for kind in [MenuKind::Items, MenuKind::Folder, MenuKind::TrashItems, MenuKind::TrashFolder] {
            let slots = slots(kind);
            assert!(slots.first().is_some_and(Option::is_some) && slots.last().is_some_and(Option::is_some));
            assert!(!slots.windows(2).any(|pair| pair[0].is_none() && pair[1].is_none()));
            // The colour row is a view, not a command; Tags… beside it is its menu-bar twin.
            for id in slots.iter().flatten().filter(|id| **id != CommandId::TagColors) {
                assert!(command(*id).menu.is_some(), "{id:?} is in the menu bar too");
            }
        }
    }

    #[test]
    fn the_icloud_group_is_left_out_without_an_icloud_item_and_indexes_follow() {
        let cloud = [CommandId::DownloadNow, CommandId::RemoveDownload, CommandId::KeepDownloaded];
        let with = slots_for(MenuKind::Items, Groups::ALL);
        let without = slots_for(MenuKind::Items, Groups { cloud: false, ..Groups::ALL });
        assert_eq!(with, slots(MenuKind::Items), "an iCloud selection gets every line");
        assert!(cloud.iter().all(|id| with.contains(&Some(*id))));
        assert!(cloud.iter().all(|id| !without.contains(&Some(*id))));
        assert_eq!(without.len(), with.len() - 4, "three lines and one separator");
        assert!(!without.windows(2).any(|pair| pair[0].is_none() && pair[1].is_none()), "no doubled separator");
        // The lines after the group move up; the same index still names the same command.
        let position = |slots: &[Slot], id| slots.iter().position(|slot| *slot == Some(id));
        assert_eq!(
            position(&with, CommandId::NewFolder).unwrap() - 4,
            position(&without, CommandId::NewFolder).unwrap()
        );
        assert_eq!(
            position(&with, CommandId::MoveToTrash).unwrap() - 4,
            position(&without, CommandId::MoveToTrash).unwrap()
        );
        assert_eq!(slots_for(MenuKind::Folder, Groups::NONE), slots(MenuKind::Folder));
    }

    #[test]
    fn show_original_is_only_in_the_menu_for_a_link() {
        let with = slots_for(MenuKind::Items, Groups { link: true, ..Groups::NONE });
        let without = slots_for(MenuKind::Items, Groups::NONE);
        let at = with.iter().position(|slot| *slot == Some(CommandId::ShowOriginal)).expect("for a link");
        assert_eq!(with[at - 1], Some(CommandId::MakeSymlink), "after Make Symbolic Link, as in Finder");
        assert!(!without.contains(&Some(CommandId::ShowOriginal)));
        assert_eq!(without.len(), with.len() - 1);
    }

    #[test]
    fn sidebar_menus_are_registered_commands_without_doubled_separators() {
        for kind in [
            SidebarMenuKind::Favorite,
            SidebarMenuKind::Place,
            SidebarMenuKind::TrashPlace,
            SidebarMenuKind::Recent,
            SidebarMenuKind::ICloud,
            SidebarMenuKind::Volume,
            SidebarMenuKind::Plugin,
            SidebarMenuKind::SavedQuery,
            SidebarMenuKind::Project,
        ] {
            let slots = sidebar_slots(kind);
            assert!(slots.first().is_some_and(Option::is_some) && slots.last().is_some_and(Option::is_some));
            assert!(!slots.windows(2).any(|pair| pair[0].is_none() && pair[1].is_none()));
            for (id, _) in slots.iter().flatten() {
                command(*id);
            }
        }
        let first = SidebarMenuState { can_move_up: false, can_move_down: true, ..SidebarMenuState::default() };
        assert!(!sidebar_enabled(CommandId::MoveFavoriteUp, first));
        assert!(sidebar_enabled(CommandId::MoveFavoriteDown, first));
        assert!(!sidebar_enabled(CommandId::Eject, first), "an internal disk can't be ejected");
    }

    #[test]
    fn items_that_cannot_act_are_disabled() {
        let one_file = MenuState { selected: 1, selected_folders: 0, can_paste: false, ..MenuState::default() };
        assert!(!enabled(CommandId::Paste, one_file));
        assert!(!enabled(CommandId::AddToSidebar, one_file));
        assert!(enabled(CommandId::Rename, one_file));
        let two = MenuState { selected: 2, selected_folders: 1, can_paste: true, ..MenuState::default() };
        assert!(enabled(CommandId::Paste, two));
        assert!(enabled(CommandId::AddToSidebar, two));
        assert!(enabled(CommandId::Rename, two), "two or more open batch rename");
    }
}
