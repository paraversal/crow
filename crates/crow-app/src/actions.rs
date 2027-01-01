//! Actions and the Finder keymap. Key contexts nest as
//! `Crow > {Sidebar, FileList [ColumnView]}`: the same key can mean different things in each.
//! The Vim layer's bindings also need `vim` in the context, which views add only
//! when `keymap = "vim"`, so switching layers needs no rebinding.

use gpui::{KeyBinding, NoAction, actions};

/// One registered plugin command. The payload is the exact extension and
/// generation the menu row was built for; a stale row is inert.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginCommand {
    pub extension: crow_core::ExtensionId,
    pub generation: u64,
}

impl gpui::Action for PluginCommand {
    fn boxed_clone(&self) -> Box<dyn gpui::Action> {
        Box::new(self.clone())
    }

    fn partial_eq(&self, action: &dyn gpui::Action) -> bool {
        action.as_any().downcast_ref::<Self>().is_some_and(|other| other == self)
    }

    fn name(&self) -> &'static str {
        "PluginCommand"
    }

    fn name_for_type() -> &'static str
    where
        Self: Sized,
    {
        "PluginCommand"
    }

    fn build(_: serde_json::Value) -> gpui::Result<Box<dyn gpui::Action>> {
        Err(anyhow::anyhow!("plugin commands are not key-bindable"))
    }

    fn is_available(&self, window: &gpui::Window, cx: &gpui::App) -> bool {
        crate::plugins::command_available(self, window, cx)
    }
}

/// Internal result of a plugin command activation, dispatched to the window
/// that captured it. The handler revalidates the capture.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginCommandResult {
    pub window: gpui::WindowId,
    pub extension: crow_core::ExtensionId,
    pub effect: crate::plugins::PluginEffect,
    pub capture: crate::plugins::CommandCapture,
}

impl gpui::Action for PluginCommandResult {
    fn boxed_clone(&self) -> Box<dyn gpui::Action> {
        Box::new(self.clone())
    }

    fn partial_eq(&self, action: &dyn gpui::Action) -> bool {
        action.as_any().downcast_ref::<Self>().is_some_and(|other| other == self)
    }

    fn name(&self) -> &'static str {
        "PluginCommandResult"
    }

    fn name_for_type() -> &'static str
    where
        Self: Sized,
    {
        "PluginCommandResult"
    }

    fn build(_: serde_json::Value) -> gpui::Result<Box<dyn gpui::Action>> {
        Err(anyhow::anyhow!("plugin command results are internal"))
    }
}

actions!(
    crow,
    [
        // File list and sidebar (meaning depends on context)
        MoveUp,
        MoveDown,
        MoveToFirst,
        MoveToLast,
        ExtendUp,
        ExtendDown,
        /// ⇧⌥↑: extend the selection from the cursor through the first row.
        ExtendToFirst,
        /// ⇧⌥↓: extend the selection from the cursor through the last row.
        ExtendToLast,
        SelectAll,
        OpenSelection,
        /// Return in the list: Rename or Open, read from `settings.enter`.
        EnterRow,
        Rename,
        QuickLook,
        // File operations
        NewFolder,
        NewFile,
        Duplicate,
        /// A ZIP archive of the selection beside it, like Finder's Compress.
        Compress,
        /// An alias file beside each selected item, like Finder's Make Alias.
        MakeAlias,
        /// A symbolic link beside each selected item, holding its absolute path.
        MakeSymlink,
        /// The Tags… sheet: add and remove Finder tags on the selection.
        EditTags,
        InfoFocusNext,
        InfoFocusPrevious,
        /// ⌘R on an alias or symbolic link: its original, selected in its folder.
        ShowOriginal,
        ShowPackageContents,
        MoveToTrash,
        DeletePermanently,
        /// ⌘⇧⌫: ask, then permanently empty every Trash folder.
        EmptyTrash,
        /// In the Trash: move the selection back to where it came from (⌘⌫ there).
        PutBack,
        /// Go ▸ Trash: show every volume's Trash as one folder.
        GoToTrash,
        /// Go ▸ Recents (⇧⌘F): the documents you opened, newest first.
        GoToRecents,
        /// Go ▸ Connect to Server…: mount an SMB, AFP, NFS or WebDAV share.
        ConnectToServer,
        /// The bottom bar's Cancel beside "Connecting to …".
        StopConnecting,
        CopyFiles,
        CutFiles,
        PasteFiles,
        PasteMoveFiles,
        CopyPath,
        /// Open With…: choose an app for the selected files.
        OpenWith,
        /// Share… the selection: AirDrop, Mail, Messages and the system's other services.
        Share,
        ShowInFinder,
        /// iCloud: ask the system to fetch the selected items (folders: every file below).
        DownloadNow,
        /// iCloud: keep the selected items downloaded (a toggle: it turns the mark off when every item has it).
        KeepDownloaded,
        /// iCloud: drop the local copy of the selected items; they stay in iCloud.
        RemoveDownload,
        /// Open the selected row's folder (or the shown folder) in the terminal.
        OpenTerminal,
        Undo,
        Redo,
        CancelOperation,
        ToggleActivity,
        /// Activity: open the History row under the cursor to list its items.
        ShowActivityItems,
        /// Activity: close the open row (from an item, go back to its row).
        HideActivityItems,
        /// Activity: show the item's current copy in Crow (its folder, or the Trash).
        RevealActivityItem,
        /// The toolbar's folder menu: the folder's whole context menu, and its toolbar pins.
        ShowFolderMenu,
        // Sheets (conflicts, confirmations)
        SheetConfirm,
        SheetCancel,
        // Sidebar
        AddToSidebar,
        AddToShelf,
        MoveShelfHere,
        CopyShelfHere,
        ClearShelf,
        RemoveFromSidebar,
        MoveFavoriteUp,
        MoveFavoriteDown,
        PreviousGroup,
        NextGroup,
        CollapseSection,
        Eject,
        // View settings and themes
        UseViewAsDefaults,
        ResetFolderView,
        ShowThemePicker,
        ApplyThemeEverywhere,
        // Vim layer
        BeginMark,
        BeginJump,
        // Column view
        MoveLeft,
        MoveRight,
        // Navigation within a tab
        OpenParent,
        GoBack,
        GoForward,
        GoToFolder,
        /// ⌘L or a double-click on empty path space: edit the path in the bottom bar.
        EditPath,
        /// Explorer's Go chevron: confirm the path field, exactly as Return does.
        PathEditGo,
        /// The path bar's hover state, so the pill can fade.
        PathHover,
        PathUnhover,
        ViewAsIcons,
        ViewAsList,
        ViewAsColumns,
        ViewAsGallery,
        ViewAsSpace,
        ShowSpaceUsed,
        StopScan,
        IconSizeCompact,
        IconSizeStandard,
        IconSizeLarge,
        IconCaptionOff,
        IconCaptionLines,
        // List filter
        StartFilter,
        ChooseTags,
        ClearFilter,
        /// ↓ in the filter field: focus the matches, leaving the field.
        FilterFocusResults,
        /// ↑ on the first filtered row: back to the filter field.
        FilterFocusField,
        // Command palette
        ShowCommandPalette,
        PaletteOpenInTab,
        // Search
        ShowSearch,
        SearchEverything,
        /// ⇧⌘H in search: search the whole home folder.
        SearchHome,
        CycleMatch,
        CloseSearch,
        SearchReveal,
        /// ↓ in the search field: focus the results without the Tab cycle's sidebar fallback.
        SearchFocusResults,
        /// ↑ on the first result: back to the search field.
        SearchFocusField,
        /// File ▸ Save Search…: write the open search (or the active saved one)
        /// as a saved query.
        SaveSearch,
        /// The sidebar's saved-query row: edit its record.
        EditSavedSearch,
        /// The sidebar's saved-query row: remove its record.
        RemoveSavedSearch,
        // Window
        ToggleSplit,
        FocusOtherPane,
        SwapPanes,
        OpenOnRight,
        CopyToOtherPane,
        MoveToOtherPane,
        NewTab,
        CloseTab,
        ReopenClosedTab,
        NextTab,
        PreviousTab,
        NewWindow,
        SwitchFocus,
        ToggleHiddenFiles,
        TogglePreview,
        /// View ▸ Fit Preview Text to Width: shrink and wrap long lines, or scroll sideways.
        ToggleFitPreviewText,
        /// Scroll the text preview by a page.
        ScrollPreviewDown,
        ScrollPreviewUp,
        /// View ▸ Play/Pause Preview: the previewed audio file.
        PlayPausePreview,
        /// Move ten seconds through the previewed audio file.
        SkipPreviewForward,
        SkipPreviewBack,
        /// View ▸ Hide/Show Left Sidebar (⌃⌘S): collapse the left column to give the folder the width.
        ToggleSidebar,
        /// ⌘I: open the right sidebar on its Info tab (and leave it there when Info already shows).
        ShowInfo,
        /// ⌥⌘P: open the right sidebar, or move to its next tab (Preview, Info, Git Diff) when open.
        CycleRightSidebar,
        /// View ▸ Calculate Folder Sizes: measure the current folder's folders once.
        CalculateFolderSizes,
        ReviewGitChanges,
        /// File ▸ Set Folder as Projects Root.
        AddProjectRoot,
        RemoveProjectRoot,
        RefreshProjects,
        ShowGitDiff,
        ChooseListColumns,
        Minimize,
        Zoom,
        KeyboardShortcuts,
        Acknowledgements,
        Quit,
        // App menu
        About,
        OpenSettings,
        EditSettings,
        HideApp,
        HideOthers,
        ShowAll,
    ]
);

/// List bindings, except while the filter field has focus: the field is inside the
/// list, so a plain character (`/`, letters, Space) must reach the text input.
const LIST: &str = "FileList && !Filter";
const LIST_FILTERED: &str = "FileList && Filtered && !Filter";
const COLUMNS: &str = "ColumnView && !Filter";
const LIST_NOT_COLUMNS: &str = "FileList && !ColumnView && !Filter";

pub fn finder_keymap() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("up", MoveUp, Some(LIST)),
        KeyBinding::new("down", MoveDown, Some(LIST)),
        KeyBinding::new("alt-up", MoveToFirst, Some(LIST)),
        KeyBinding::new("alt-down", MoveToLast, Some(LIST)),
        KeyBinding::new("home", MoveToFirst, Some("FileList && !Filter && !TextInput")),
        KeyBinding::new("end", MoveToLast, Some("FileList && !Filter && !TextInput")),
        KeyBinding::new("shift-up", ExtendUp, Some(LIST)),
        KeyBinding::new("shift-down", ExtendDown, Some(LIST)),
        KeyBinding::new("alt-shift-up", ExtendToFirst, Some(LIST)),
        KeyBinding::new("alt-shift-down", ExtendToLast, Some(LIST)),
        KeyBinding::new("cmd-a", SelectAll, Some(LIST)),
        KeyBinding::new("/", StartFilter, Some(LIST)),
        KeyBinding::new("escape", ClearFilter, Some(LIST_FILTERED)),
        // ↓ in the field enters the matches; ↑ on the first row comes back. The
        // field's ↑ is unbound, so it never moves the selection behind the caret.
        KeyBinding::new("down", FilterFocusResults, Some("Filter")),
        KeyBinding::new("up", FilterFocusField, Some(LIST_FILTERED)),
        // Finder's File > Open is ⌘O, while its list views open with ⌘↓. GPUI's
        // native menu takes the first binding (⌘O) and the hints take the last
        // (⌘↓), so both surfaces match Finder; keep cmd-o first.
        KeyBinding::new("cmd-o", OpenSelection, Some(LIST)),
        KeyBinding::new("cmd-down", OpenSelection, Some(LIST)),
        KeyBinding::new("enter", EnterRow, Some(LIST)),
        // F2 renames whatever `enter` does (Finder has no F2; the user asked for it).
        KeyBinding::new("f2", Rename, Some(LIST)),
        KeyBinding::new("space", QuickLook, Some(LIST)),
        KeyBinding::new("cmd-shift-n", NewFolder, Some(LIST)),
        KeyBinding::new("cmd-alt-n", NewFile, Some(LIST)),
        KeyBinding::new("cmd-d", Duplicate, Some(LIST)),
        KeyBinding::new("ctrl-cmd-a", MakeAlias, Some(LIST)),
        KeyBinding::new("cmd-r", ShowOriginal, Some(LIST)),
        KeyBinding::new("cmd-backspace", MoveToTrash, Some(LIST)),
        KeyBinding::new("cmd-alt-backspace", DeletePermanently, Some(LIST)),
        KeyBinding::new("cmd-shift-backspace", EmptyTrash, Some("Crow")),
        // Finder's key in the Trash: ⌘⌫ puts the selection back (after Move to Trash, so it wins there).
        KeyBinding::new("cmd-backspace", PutBack, Some("FileList && Trash && !Filter")),
        KeyBinding::new("cmd-c", CopyFiles, Some(LIST)),
        KeyBinding::new("cmd-x", CutFiles, Some(LIST)),
        KeyBinding::new("cmd-v", PasteFiles, Some(LIST)),
        KeyBinding::new("cmd-alt-v", PasteMoveFiles, Some(LIST)),
        KeyBinding::new("cmd-alt-c", CopyPath, Some(LIST)),
        KeyBinding::new("cmd-z", Undo, Some("Crow")),
        KeyBinding::new("cmd-shift-z", Redo, Some("Crow")),
        KeyBinding::new("escape", CancelOperation, Some("Crow")),
        KeyBinding::new("cmd-alt-l", ToggleActivity, Some("Crow")),
        // Activity rows: ↑/↓ walk rows and the items of open ones like a Finder outline.
        KeyBinding::new("up", MoveUp, Some("Activity")),
        KeyBinding::new("down", MoveDown, Some("Activity")),
        KeyBinding::new("right", ShowActivityItems, Some("Activity")),
        KeyBinding::new("left", HideActivityItems, Some("Activity")),
        KeyBinding::new("space", QuickLook, Some("Activity")),
        KeyBinding::new("cmd-r", RevealActivityItem, Some("Activity")),
        KeyBinding::new("ctrl-cmd-m", ShowFolderMenu, Some("Crow")),
        KeyBinding::new("enter", SheetConfirm, Some("Sheet")),
        KeyBinding::new("escape", SheetCancel, Some("Sheet")),
        // A sheet owns focus; arrows and Tab must not move it behind the scrim.
        // The theme picker's own up/down bindings come later and out-rank these.
        KeyBinding::new("tab", NoAction {}, Some("Sheet")),
        KeyBinding::new("shift-tab", NoAction {}, Some("Sheet")),
        KeyBinding::new("up", NoAction {}, Some("Sheet")),
        KeyBinding::new("down", NoAction {}, Some("Sheet")),
        KeyBinding::new("left", NoAction {}, Some("Sheet")),
        KeyBinding::new("right", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-shift-backspace", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-e", NoAction {}, Some("Sheet")),
        KeyBinding::new("ctrl-cmd-s", NoAction {}, Some("Sheet")),
        KeyBinding::new("left", MoveLeft, Some(COLUMNS)),
        KeyBinding::new("right", MoveRight, Some(COLUMNS)),
        KeyBinding::new("left", MoveLeft, Some(LIST_NOT_COLUMNS)),
        KeyBinding::new("right", MoveRight, Some(LIST_NOT_COLUMNS)),
        KeyBinding::new("cmd-1", ViewAsIcons, Some("Crow")),
        KeyBinding::new("cmd-2", ViewAsList, Some("Crow")),
        KeyBinding::new("cmd-3", ViewAsColumns, Some("Crow")),
        KeyBinding::new("cmd-4", ViewAsGallery, Some("Crow")),
        KeyBinding::new("cmd-5", ViewAsSpace, Some("Crow")),
        KeyBinding::new("up", MoveUp, Some("Sidebar")),
        KeyBinding::new("down", MoveDown, Some("Sidebar")),
        KeyBinding::new("enter", OpenSelection, Some("Sidebar")),
        KeyBinding::new("cmd-down", OpenSelection, Some("Sidebar")),
        KeyBinding::new("left", CollapseSection, Some("Sidebar")),
        // Last, so the sidebar's "to list" hint shows → (the last binding wins).
        KeyBinding::new("right", OpenSelection, Some("Sidebar")),
        KeyBinding::new("cmd-up", OpenParent, Some("Crow")),
        KeyBinding::new("cmd-[", GoBack, Some("Crow")),
        KeyBinding::new("cmd-]", GoForward, Some("Crow")),
        KeyBinding::new("cmd-shift-g", GoToFolder, Some("Crow")),
        KeyBinding::new("cmd-shift-f", GoToRecents, Some("Crow")),
        KeyBinding::new("cmd-l", EditPath, Some("Crow")),
        KeyBinding::new("cmd-\\", ToggleSplit, Some("Crow")),
        KeyBinding::new("alt-enter", FocusOtherPane, Some("Crow")),
        KeyBinding::new("cmd-shift-\\", SwapPanes, Some("Crow")),
        KeyBinding::new("shift-enter", OpenOnRight, Some(LIST)),
        KeyBinding::new("cmd-shift-c", CopyToOtherPane, Some(LIST)),
        KeyBinding::new("cmd-shift-m", MoveToOtherPane, Some(LIST)),
        KeyBinding::new("cmd-t", NewTab, Some("Crow")),
        KeyBinding::new("cmd-w", CloseTab, Some("Crow")),
        KeyBinding::new("cmd-shift-t", ReopenClosedTab, Some("Crow")),
        KeyBinding::new("cmd-shift-]", NextTab, Some("Crow")),
        KeyBinding::new("cmd-shift-[", PreviousTab, Some("Crow")),
        KeyBinding::new("ctrl-tab", NextTab, Some("Crow")),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, Some("Crow")),
        KeyBinding::new("cmd-n", NewWindow, None),
        KeyBinding::new("cmd-m", Minimize, Some("Crow")),
        KeyBinding::new("cmd-h", HideApp, None),
        KeyBinding::new("cmd-alt-h", HideOthers, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("tab", SwitchFocus, Some("Crow")),
        KeyBinding::new("cmd-shift-.", ToggleHiddenFiles, Some("Crow")),
        // The Info tab's controls: deeper than the list and the window, so these
        // win over Switch Focus, Quick Look, Rename and the arrows.
        KeyBinding::new("tab", InfoFocusNext, Some("InfoControls")),
        KeyBinding::new("shift-tab", InfoFocusPrevious, Some("InfoControls")),
        KeyBinding::new("space", SheetConfirm, Some("InfoControls")),
        KeyBinding::new("enter", SheetConfirm, Some("InfoControls")),
        KeyBinding::new("escape", SheetCancel, Some("InfoControls")),
        KeyBinding::new("up", MoveUp, Some("InfoControls")),
        KeyBinding::new("down", MoveDown, Some("InfoControls")),
        KeyBinding::new("left", NoAction {}, Some("InfoControls")),
        KeyBinding::new("right", NoAction {}, Some("InfoControls")),
        KeyBinding::new("k", MoveUp, Some("InfoControls && vim")),
        KeyBinding::new("j", MoveDown, Some("InfoControls && vim")),
        KeyBinding::new("h", NoAction {}, Some("InfoControls && vim")),
        KeyBinding::new("l", NoAction {}, Some("InfoControls && vim")),
        KeyBinding::new("cmd-shift-p", TogglePreview, Some("Crow")),
        KeyBinding::new("ctrl-cmd-s", ToggleSidebar, Some("Crow")),
        KeyBinding::new("cmd-i", ShowInfo, Some("Crow")),
        KeyBinding::new("cmd-alt-p", CycleRightSidebar, Some("Crow")),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("ctrl-cmd-t", AddToSidebar, Some("Crow")),
        KeyBinding::new("cmd-backspace", RemoveFromSidebar, Some("Sidebar")),
        KeyBinding::new("cmd-alt-up", MoveFavoriteUp, Some("Sidebar")),
        KeyBinding::new("cmd-alt-down", MoveFavoriteDown, Some("Sidebar")),
        KeyBinding::new("alt-up", PreviousGroup, Some("Sidebar")),
        KeyBinding::new("alt-down", NextGroup, Some("Sidebar")),
        // The sidebar ejects its cursor row; elsewhere, the volume shown. A field keeps the key.
        KeyBinding::new("cmd-e", Eject, Some("Crow")),
        KeyBinding::new("cmd-e", NoAction {}, Some("TextInput")),
        KeyBinding::new("cmd-alt-t", ShowThemePicker, Some("Crow")),
        KeyBinding::new("up", MoveUp, Some("ThemePicker")),
        KeyBinding::new("down", MoveDown, Some("ThemePicker")),
        // A modal sheet owns Tab; it must not move focus to the window behind it.
        KeyBinding::new("tab", NoAction {}, Some("ThemePicker")),
        KeyBinding::new("shift-tab", NoAction {}, Some("ThemePicker")),
        KeyBinding::new("cmd-enter", ApplyThemeEverywhere, Some("ThemePicker")),
        KeyBinding::new("cmd-k", ShowCommandPalette, Some("Crow")),
        KeyBinding::new("cmd-f", ShowSearch, Some("Crow")),
        KeyBinding::new("cmd-shift-a", SearchEverything, Some("Search")),
        // Finder's Go ▸ Home; in a search, "go Home" means "search Home".
        KeyBinding::new("cmd-shift-h", SearchHome, Some("Search")),
        KeyBinding::new("cmd-shift-m", CycleMatch, Some("Search")),
        KeyBinding::new("cmd-shift-a", SearchEverything, Some("Crow")),
        KeyBinding::new("cmd-shift-h", SearchHome, Some("SearchResults")),
        KeyBinding::new("escape", CloseSearch, Some("SearchResults")),
        KeyBinding::new("up", MoveUp, Some("SearchResults")),
        KeyBinding::new("down", MoveDown, Some("SearchResults")),
        KeyBinding::new("shift-up", ExtendUp, Some("SearchResults")),
        KeyBinding::new("shift-down", ExtendDown, Some("SearchResults")),
        KeyBinding::new("alt-shift-up", ExtendToFirst, Some("SearchResults")),
        KeyBinding::new("alt-shift-down", ExtendToLast, Some("SearchResults")),
        // ↓ in the field enters the results (no sidebar fallback); ↑ on the first row
        // comes back. "Search" is the band's own context level, so it reaches the field
        // without stealing the results list's plain ↓ (that binding matches deeper).
        KeyBinding::new("down", SearchFocusResults, Some("Search")),
        KeyBinding::new("up", SearchFocusField, Some("SearchResults")),
        KeyBinding::new("alt-up", MoveToFirst, Some("SearchResults")),
        KeyBinding::new("alt-down", MoveToLast, Some("SearchResults")),
        KeyBinding::new("enter", OpenSelection, Some("SearchResults")),
        KeyBinding::new("f2", Rename, Some("SearchResults")),
        KeyBinding::new("space", QuickLook, Some("SearchResults")),
        KeyBinding::new("cmd-r", SearchReveal, Some("SearchResults")),
        KeyBinding::new("cmd-a", SelectAll, Some("SearchResults")),
        KeyBinding::new("cmd-c", CopyFiles, Some("SearchResults")),
        KeyBinding::new("cmd-x", CutFiles, Some("SearchResults")),
        KeyBinding::new("cmd-alt-c", CopyPath, Some("SearchResults")),
        KeyBinding::new("cmd-backspace", MoveToTrash, Some("SearchResults")),
        KeyBinding::new("cmd-alt-backspace", DeletePermanently, Some("SearchResults")),
        KeyBinding::new("up", MoveUp, Some("Palette")),
        KeyBinding::new("down", MoveDown, Some("Palette")),
        KeyBinding::new("cmd-enter", PaletteOpenInTab, Some("Palette")),
        // A sheet owns the keyboard: window-level keys must not act behind it.
        // Enter/Escape are the sheet's own; the picker's up/down and cmd-enter
        // are bound later and still win there.
        KeyBinding::new("ctrl-cmd-m", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-z", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-shift-z", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-alt-l", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-1", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-2", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-3", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-4", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-5", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-up", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-[", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-]", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-shift-g", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-shift-f", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-l", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-\\", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-shift-\\", NoAction {}, Some("Sheet")),
        KeyBinding::new("alt-enter", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-t", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-w", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-shift-t", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-shift-]", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-shift-[", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-i", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-alt-p", NoAction {}, Some("Sheet")),
        KeyBinding::new("ctrl-tab", NoAction {}, Some("Sheet")),
        KeyBinding::new("ctrl-shift-tab", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-n", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-,", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-shift-.", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-shift-p", NoAction {}, Some("Sheet")),
        KeyBinding::new("ctrl-cmd-t", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-alt-t", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-k", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-f", NoAction {}, Some("Sheet")),
        KeyBinding::new("cmd-shift-a", NoAction {}, Some("Sheet")),
    ]
}

/// The optional Vim layer, on top of the Finder keys.
pub fn vim_keymap() -> Vec<KeyBinding> {
    // `!TextInput` keeps plain letters for a rename field inside the list. The
    // filter field also carries `Filter`, but a rename does not.
    const LIST: &str = "FileList && vim && !ColumnView && !Filter && !TextInput";
    const COLUMNS: &str = "ColumnView && vim && !Filter && !TextInput";
    const ANY: &str = "FileList && vim && !Filter && !TextInput";
    vec![
        KeyBinding::new("j", MoveDown, Some(ANY)),
        KeyBinding::new("k", MoveUp, Some(ANY)),
        KeyBinding::new("shift-j", ExtendDown, Some(ANY)),
        KeyBinding::new("shift-k", ExtendUp, Some(ANY)),
        KeyBinding::new("h", MoveLeft, Some(LIST)),
        KeyBinding::new("l", MoveRight, Some(LIST)),
        KeyBinding::new("h", MoveLeft, Some(COLUMNS)),
        KeyBinding::new("l", MoveRight, Some(COLUMNS)),
        KeyBinding::new("-", OpenParent, Some(ANY)),
        KeyBinding::new("g g", MoveToFirst, Some(ANY)),
        KeyBinding::new("shift-g", MoveToLast, Some(ANY)),
        KeyBinding::new("y y", CopyFiles, Some(ANY)),
        // Like Vim's dd: the items go to the clipboard and move on paste; nothing is deleted.
        KeyBinding::new("d d", CutFiles, Some(ANY)),
        KeyBinding::new("p", PasteFiles, Some(ANY)),
        KeyBinding::new("u", Undo, Some(ANY)),
        KeyBinding::new("ctrl-r", Redo, Some(ANY)),
        KeyBinding::new("c w", Rename, Some(ANY)),
        KeyBinding::new("m", BeginMark, Some(ANY)),
        KeyBinding::new("'", BeginJump, Some(ANY)),
        KeyBinding::new("j", MoveDown, Some("Sidebar && vim")),
        KeyBinding::new("k", MoveUp, Some("Sidebar && vim")),
        KeyBinding::new("l", OpenSelection, Some("Sidebar && vim")),
        KeyBinding::new("j", MoveDown, Some("ThemePicker && vim")),
        KeyBinding::new("k", MoveUp, Some("ThemePicker && vim")),
        // No j/k in the palette: its input always has focus, and plain letters must type.
        KeyBinding::new("j", MoveDown, Some("Activity && vim")),
        KeyBinding::new("k", MoveUp, Some("Activity && vim")),
        KeyBinding::new("l", ShowActivityItems, Some("Activity && vim")),
        KeyBinding::new("h", HideActivityItems, Some("Activity && vim")),
        KeyBinding::new("j", MoveDown, Some("SearchResults && vim")),
        KeyBinding::new("k", MoveUp, Some("SearchResults && vim")),
    ]
}

#[cfg(test)]
mod tests {
    use gpui::{Action, KeyContext, Keymap, Keystroke};

    use super::*;

    fn keymap() -> Keymap {
        let mut keymap = Keymap::default();
        keymap.add_bindings(finder_keymap());
        keymap.add_bindings(vim_keymap());
        keymap.add_bindings(crate::text_input::keymap());
        keymap
    }

    fn resolved(keymap: &Keymap, input: &'static str, stack: &[&'static str]) -> Vec<Box<dyn Action>> {
        let stack: Vec<KeyContext> = stack.iter().map(|source| KeyContext::parse(source).expect("context")).collect();
        let (bindings, _) = keymap.bindings_for_input(&[Keystroke::parse(input).expect("keystroke")], &stack);
        bindings.iter().map(|binding| binding.action().boxed_clone()).collect()
    }

    fn wins(keymap: &Keymap, input: &'static str, stack: &[&'static str], action: &dyn Action) -> bool {
        resolved(keymap, input, stack).first().is_some_and(|found| found.partial_eq(action))
    }

    #[test]
    fn search_field_arrows_enter_and_leave_the_results() {
        let keymap = keymap();
        let field = ["Crow", "Search", "TextInput"];
        let results = ["Crow", "Search", "SearchResults"];
        assert!(wins(&keymap, "down", &field, &SearchFocusResults), "↓ in the field enters the results");
        assert!(wins(&keymap, "up", &results, &SearchFocusField), "↑ on a row leaves them");
        // The Vim layer's letters keep typing in the field.
        assert!(!wins(&keymap, "j", &field, &MoveDown));
    }

    #[test]
    fn filter_field_context_disables_list_keys() {
        let keymap = keymap();
        let field = ["Crow", "FileList ColumnView vim Filtered", "Filter", "TextInput"];
        // The filter field is inside the list. Plain characters must reach it, not
        // trigger list actions.
        for input in ["j", "l", "/", "space", "cmd-backspace", "cmd-d"] {
            assert!(!wins(&keymap, input, &field, &MoveDown), "{input} must not move down");
            assert!(!wins(&keymap, input, &field, &MoveRight), "{input} must not move right");
            assert!(!wins(&keymap, input, &field, &StartFilter), "{input} must not reopen the filter");
            assert!(!wins(&keymap, input, &field, &QuickLook), "{input} must not quick look");
            assert!(!wins(&keymap, input, &field, &MoveToTrash), "{input} must not trash");
            assert!(!wins(&keymap, input, &field, &Duplicate), "{input} must not duplicate");
        }
        assert!(wins(&keymap, "down", &field, &FilterFocusResults), "↓ in the field enters the matches");
        assert!(!wins(&keymap, "up", &field, &MoveUp), "↑ in the field does nothing");
        assert!(wins(&keymap, "cmd-f", &field, &ShowSearch));
        assert!(wins(&keymap, "escape", &field, &crate::text_input::Cancel));

        // List focused while filtering: the M6 keys still work, and ↑ on the first
        // row returns to the field.
        let list = ["Crow", "FileList vim Filtered"];
        assert!(wins(&keymap, "/", &list, &StartFilter));
        assert!(wins(&keymap, "j", &list, &MoveDown));
        assert!(wins(&keymap, "k", &list, &MoveUp), "Vim k stays MoveUp, as in search");
        assert!(wins(&keymap, "down", &list, &MoveDown));
        assert!(wins(&keymap, "up", &list, &FilterFocusField));
        assert!(wins(&keymap, "escape", &list, &ClearFilter));

        // `!Filter` must not match `Filtered`.
        let unfiltered = ["Crow", "FileList vim"];
        assert!(wins(&keymap, "/", &unfiltered, &StartFilter));
        assert!(wins(&keymap, "j", &unfiltered, &MoveDown));
        assert!(wins(&keymap, "up", &unfiltered, &MoveUp));
    }

    #[test]
    fn sheets_mask_every_view_shortcut() {
        let keymap = keymap();
        let sheet = ["Crow", "Sheet"];
        for input in ["cmd-1", "cmd-2", "cmd-3", "cmd-4", "cmd-5"] {
            // A NoAction binding is consumed by the keymap: nothing is left to dispatch.
            assert!(resolved(&keymap, input, &sheet).is_empty(), "{input} must not change a view behind a sheet");
        }
        let finder = ["Crow", "FileList"];
        assert!(wins(&keymap, "cmd-1", &finder, &ViewAsIcons));
        assert!(wins(&keymap, "cmd-2", &finder, &ViewAsList));
        assert!(wins(&keymap, "cmd-4", &finder, &ViewAsGallery));
        assert!(wins(&keymap, "cmd-5", &finder, &ViewAsSpace));
    }
}
