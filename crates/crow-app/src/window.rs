//! One Crow window: title bar, tabs, sidebar, the active pane, preview and path bar.

use gpui::AnimationExt as _;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crow_core::drag::{DragMachine, Finish, Spring};
use crow_core::{History, Location, Panes, SidebarEdit, Tabs, TipId, TipsMode, ViewMode, ZeroMatchStreak};
use gpui::{
    App, Bounds, Context, CursorStyle, Entity, ExternalPaths, FocusHandle, Focusable, FontWeight, IntoElement,
    MouseButton, Render, Role, ScrollHandle, SharedString, Subscription, Task, TitlebarOptions, Toggled, Window,
    WindowBounds, WindowOptions, div, point, prelude::*, px, size, transparent_black,
};

use crate::actions::{
    AddToShelf, AddToSidebar, ApplyThemeEverywhere, CalculateFolderSizes, ClearShelf, CloseTab, ConnectToServer,
    CopyShelfHere, CycleRightSidebar, EditPath, EditSavedSearch, Eject, EmptyTrash, GoBack, GoForward, GoToFolder,
    GoToRecents, GoToTrash, IconCaptionLines, IconCaptionOff, IconSizeCompact, IconSizeLarge, IconSizeStandard,
    KeyboardShortcuts, Minimize, MoveDown, MoveShelfHere, MoveUp, NewTab, NewWindow, NextTab, OpenParent,
    PaletteOpenInTab, PathHover, PathUnhover, PluginCommand, PluginCommandResult, PreviousTab, RemoveSavedSearch,
    ReopenClosedTab, ResetFolderView, SaveSearch, SearchEverything, SearchHome, ShowCommandPalette, ShowFolderMenu,
    ShowInfo, ShowSearch, ShowSpaceUsed, ShowThemePicker, StopConnecting, StopScan, SwitchFocus, ToggleHiddenFiles,
    TogglePreview, ToggleSidebar, UseViewAsDefaults, ViewAsColumns, ViewAsGallery, ViewAsIcons, ViewAsList,
    ViewAsSpace, Zoom,
};
use crate::bottom_bar::{
    self, BarError, BarFocus, BarState, Count, Path as BarPath, Primary, RunningView, search_count, sidebar_count,
};
use crate::chrome::{self, Keycap, KeycapWeight, SheetWidth, with_action_tooltip, with_tooltip};
use crate::drag_drop::{DropHit, DropLocation, DropSurface, SpringCue};
use crate::icons::{self, Glyph};
use crate::info_pane::{self, InfoKey, InfoPane, InfoPaneEvent, InfoTab, InfoTarget};
use crate::keys::{self, KeyScope};
use crate::operations::{self, Clipboard, Operations};
use crate::palette;
use crate::pane::PaneEvent;
use crate::pane::{DraggedSelection, Pane};
use crate::preview;
use crate::search::{SearchEvent, SearchView};
use crate::sidebar::{Sidebar, SidebarEvent};
use crate::style::{
    BAND_HEIGHT, active_selection, color, color_alpha, content_opacity, cursor_ring, highlight_text,
    truncate_middle_with_ranges, ui_font,
};
use crate::text_input::{TextInput, TextInputEvent};
use crate::ui::{self, SettingChange, Ui, reload_theme};
use crow_fs::Entry;
use crow_fs::ops::{Request, Resolution};

/// Open a window on `dir`. New windows share one size from settings and step
/// 24 pt down and right from the previous one, so they never land at random sizes.
/// The folder Crow was started on. With no window open, the Dock icon and a ⌘Q that
/// has to ask about a running operation open a window here.
pub struct LaunchFolder(pub PathBuf);

impl gpui::Global for LaunchFolder {}

pub fn launch_folder(cx: &App) -> PathBuf {
    cx.try_global::<LaunchFolder>()
        .map(|folder| folder.0.clone())
        .unwrap_or_else(|| std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from))
}

pub fn open(
    dir: PathBuf,
    bench: bool,
    bench_filter: Option<String>,
    cx: &mut App,
) -> Task<Option<gpui::WindowHandle<CrowWindow>>> {
    let defaults = cx.global::<Ui>().settings.window.clone();
    let opening = cx.default_global::<OpeningWindows>().0;
    let step = px(24.0 * (cx.windows().len() + opening) as f32);
    let mut bounds = Bounds::centered(None, size(px(defaults.width as f32), px(defaults.height as f32)), cx);
    bounds.origin = point(bounds.origin.x + step, bounds.origin.y + step);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Crow".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(14.), px(19.))),
        }),
        // The band draws its own titlebar and starts the move itself, so a drag on
        // a toolbar control never moves the window (D3).
        app_owns_titlebar_drag: true,
        // The toolbar sits right of the sidebar column: below this its parts no longer fit.
        window_min_size: Some(size(px(760.), px(400.))),
        window_background: ui::window_background(cx.global::<Ui>().translucent),
        ..Default::default()
    };
    cx.default_global::<OpeningWindows>().0 += 1;
    let created = cx.open_window(options, move |window, cx| {
        cx.default_global::<OpeningWindows>().0 -= 1;
        cx.new(|cx| CrowWindow::new(dir, bench, bench_filter, window, cx))
    });
    cx.spawn(async move |cx| match created.await {
        Ok(handle) => Some(handle),
        Err(e) => {
            tracing::error!("open window: {e}");
            cx.update(|cx| cx.default_global::<OpeningWindows>().0 = 0);
            None
        }
    })
}

/// Windows asked for but not yet created. GPUI creates them on a later turn, and the
/// next one still has to step past them.
#[derive(Default)]
pub(crate) struct OpeningWindows(pub(crate) usize);

impl gpui::Global for OpeningWindows {}

/// Open a path from the command line: a folder in a new window, a file in its
/// folder with the file selected. `is_dir` comes from the caller's background stat.
pub fn open_path(path: PathBuf, is_dir: bool, cx: &mut App) {
    let (dir, reveal) = if is_dir {
        (path, None)
    } else {
        let parent = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
        (parent, Some(path))
    };
    let opening = open(dir, false, None, cx);
    cx.spawn(async move |cx| {
        let Some(handle) = opening.await else { return };
        cx.update(|cx| {
            handle
                .update(cx, |this, window, cx| {
                    if let Some(path) = reveal {
                        this.pane().update(cx, |pane, cx| pane.reveal(path, cx));
                    }
                    window.activate_window();
                })
                .ok();
        });
    })
    .detach();
}

/// Apply the global `show_hidden_files` setting to every open browser window.
/// Idempotent, so a settings write and its reload can both call it.
pub fn apply_show_hidden(show: bool, cx: &mut App) {
    for handle in cx.windows() {
        let Some(handle) = handle.downcast::<CrowWindow>() else { continue };
        handle
            .update(cx, |window, _, cx| {
                if window.show_hidden == show {
                    return;
                }
                window.show_hidden = show;
                for pane in window.all_panes() {
                    pane.update(cx, |pane, cx| pane.set_show_hidden(show, cx));
                }
                if let Some(search) = &window.search {
                    search.update(cx, |search, cx| search.set_show_hidden(show, cx));
                }
                cx.notify();
            })
            .ok();
    }
}

/// Apply the global `search_includes_hidden` setting to every open browser
/// window: rerun an open search and rebuild an open palette. Idempotent, so a
/// settings write and its reload can both call it.
pub fn apply_search_includes_hidden(include: bool, cx: &mut App) {
    for handle in cx.windows() {
        let Some(handle) = handle.downcast::<CrowWindow>() else { continue };
        handle.update(cx, |window, _, cx| window.set_search_includes_hidden(include, cx)).ok();
    }
}

/// What `CrowWindow::open_search` starts from. U3 reuses it with a query.
pub struct SearchStart {
    pub folder: PathBuf,
    pub query: String,
    pub everything: bool,
}

/// Closes a sheet-like overlay by `retire`ing its state into `exits`, so its
/// last picture can fade out (`motion_ui::Leaving`) while focus has moved on.
macro_rules! retire {
    ($this:ident, $cx:expr, $field:ident) => {
        $crate::motion_ui::retire(
            &mut $this.$field,
            &mut $this.exits.$field,
            $cx.global::<$crate::ui::Ui>().feedback.mode,
            crow_core::motion::ms::SHEET_OUT,
            crow_core::motion::ms::SHEET_OUT,
        )
    };
}

/// How far the title's name slides right when the folder icon shows.
const TITLE_ICON_ROOM: f32 = 22.;
/// In a window narrower than this, a search hides the right sidebar unless it was asked for.
const NARROW_SEARCH: gpui::Pixels = px(900.);

/// How many closed tabs a window remembers.
const CLOSED_TABS_KEPT: usize = 20;

struct ClosedTab {
    index: usize,
    history: History<Location>,
    mode: ViewMode,
}

/// A tab growing in or shrinking away.
struct TabMotion {
    id: crow_core::TabId,
    opening: bool,
    started: std::time::Instant,
    /// Closing: the place it had and its name, drawn until it is gone.
    index: usize,
    name: String,
}

/// The right column opening or closing after ⇧⌘P or ⌘I.
#[derive(Clone, Copy)]
struct PaneSlide {
    started: std::time::Instant,
    opening: bool,
}

/// How the right column looks `slide` into its show or hide.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SlideLook {
    /// The share of the column's width that takes room (the list gives way).
    width: f32,
    /// The column's content opacity.
    opacity: f32,
    /// Low closes by fading a column that no longer takes room.
    overlay: bool,
}

/// Full eases the width and fades the content in after half the slide (and out
/// during the first half of a hide); Low snaps the width and fades the content.
fn slide_look(mode: crow_core::motion::Effective, opening: bool, t: f32) -> SlideLook {
    let f = if opening { t } else { 1.0 - t };
    match mode {
        crow_core::motion::Effective::Full => {
            SlideLook { width: f, opacity: ((f - 0.5) * 2.0).clamp(0.0, 1.0), overlay: false }
        }
        _ => SlideLook { width: if opening { 1.0 } else { 0.0 }, opacity: f, overlay: !opening },
    }
}

/// Closed overlays whose last picture is still fading out.
#[derive(Default)]
struct Exits {
    sheet: Option<crate::motion_ui::Leaving<Sheet>>,
    picker: Option<crate::motion_ui::Leaving<ThemePicker>>,
    palette: Option<crate::motion_ui::Leaving<palette_view::Palette>>,
    git_review: Option<crate::motion_ui::Leaving<git_review::GitReview>>,
    column_picker: Option<crate::motion_ui::Leaving<column_picker::ColumnPicker>>,
    tag_picker: Option<crate::motion_ui::Leaving<tag_picker::TagPicker>>,
    app_chooser: Option<crate::motion_ui::Leaving<app_chooser::AppChooser>>,
    tag_editor: Option<crate::motion_ui::Leaving<tag_editor::TagEditor>>,
    connect_sheet: Option<crate::motion_ui::Leaving<connect::ConnectSheet>>,
}

fn volume_paths(cx: &App) -> Vec<PathBuf> {
    cx.global::<Ui>().volumes.iter().map(|volume| volume.path.clone()).collect()
}

pub struct CrowWindow {
    tabs: Tabs<Panes<Entity<Pane>>>,
    /// Closed tabs, newest last, for Reopen Closed Tab.
    closed_tabs: Vec<ClosedTab>,
    /// The mounted volumes last seen, to notice one going away.
    volume_paths: Vec<PathBuf>,
    split_drag: Option<split::Resize>,
    split_motion: split::Motion,
    sidebar: Entity<Sidebar>,
    /// The right column's tab choice and Info target, shared by every tab.
    info: Entity<InfoPane>,
    /// The Info tab describes the sidebar's cursor folder.
    info_from_sidebar: bool,
    side_panes: side_panes::SidePanes,
    git_review: Option<git_review::GitReview>,
    column_picker: Option<column_picker::ColumnPicker>,
    tag_picker: Option<tag_picker::TagPicker>,
    /// Open With's app chooser (Other…, the palette's Open With…).
    app_chooser: Option<app_chooser::AppChooser>,
    /// Tags…: the selection's Finder tags.
    tag_editor: Option<tag_editor::TagEditor>,
    /// Go ▸ Connect to Server….
    connect_sheet: Option<connect::ConnectSheet>,
    /// The server this window is mounting; dropping it cancels.
    connecting: Option<connect::Connecting>,
    /// Benchmark runs leave Recent alone, so its saves don't land in the measurement.
    bench: bool,
    show_hidden: bool,
    /// The `search_includes_hidden` setting last applied to this window's search.
    search_includes_hidden: bool,
    /// A sheet asking before an operation runs (conflicts, permanent delete).
    sheet: Option<Sheet>,
    exits: Exits,
    /// The tabs of the last tab-bar draw, to see which opened or closed.
    last_tabs: Vec<(crow_core::TabId, String)>,
    tab_motions: Vec<TabMotion>,
    /// Cmd-F opening or closing the search band, and whether search was open last draw.
    search_motion: Option<(bool, std::time::Instant)>,
    last_search_open: bool,
    /// The title's folder icon sliding in on hover: from, target (0 hidden, 1 shown), since.
    title_hover: Option<(f32, f32, std::time::Instant)>,
    /// A ⇧⌘P / ⌘I show or hide of the right column that is still moving.
    pane_slide: Option<PaneSlide>,
    /// The left sidebar sliding in or out after ⌃⌘S.
    left_slide: Option<PaneSlide>,
    /// Set while a leaving overlay renders: its opacity (1 → 0).
    exit_fade: std::cell::Cell<Option<f32>>,
    /// The Activity panel's running row from the last draw, and a finished one fading away.
    activity_last: Option<String>,
    /// How tall the running row was drawn, for the picture it leaves behind.
    activity_row_height: std::rc::Rc<std::cell::Cell<gpui::Pixels>>,
    activity_ghost: Option<(String, std::time::Instant)>,
    activity_focus: FocusHandle,
    activity_controls: HashMap<(&'static str, u64), FocusHandle>,
    /// Open History rows, the keyboard cursor over them and their checked items.
    activity_rows: activity_rows::ActivityRows,
    picker: Option<ThemePicker>,
    /// Cmd-K, while open.
    palette: Option<palette_view::Palette>,
    /// Cmd-F, while its results replace the pane.
    search: Option<Entity<SearchView>>,
    /// The Cmd-F session hidden by a temporary spring-loaded folder.
    sprung_search: Option<Entity<SearchView>>,
    /// ⌘L or a double-click on empty path space: the bar's path slot is a field.
    path_edit: Option<path_edit::PathEdit>,
    /// Bumped for every typed-path lookup (⌘L Return/Tab/preview, ⌘K Return). A
    /// reply applies only while it is the latest and the tab still shows the
    /// folder it was resolved against.
    edit_generation: u64,
    /// The path bar's hover state, so the pill can fade.
    path_hovered: bool,
    /// A deferred re-focus into an open overlay is already scheduled.
    refocus_overlay: bool,
    /// The window was active last frame; regaining focus refreshes a visible saved
    /// destination (backstop for broad scopes with no watcher).
    window_was_active: bool,
    /// The contextual tip on screen, if any.
    tip: Option<TipId>,
    /// Consecutive filter sessions that ended with no matches (U9's ⌘F tip).
    zero_streak: ZeroMatchStreak,
    /// The folder a sidebar arrow walk is showing. Walking records no Recent visits
    /// (they would re-rank Recent under the cursor); leaving the sidebar records this one.
    walk_visit: Option<PathBuf>,
    /// Every pane this window has owned, so closing the window releases tab
    /// listings and surfaces that were not the active tab.
    panes: Rc<RefCell<Vec<gpui::WeakEntity<Pane>>>>,
    /// Spring-loaded folder navigation for the current drag.
    drag: DragMachine,
    /// The tab and pane that owned the drag when it began.
    drag_tab: Option<crow_core::TabId>,
    drag_pane: Option<Entity<Pane>>,
    drag_epoch: Option<std::time::Instant>,
    drag_timer_token: Option<u64>,
    /// A successful drop is planning or running; Exited must not undo the spring.
    drop_pending: bool,
    /// The path bar's segment bounds from the last frame.
    path_hits: bottom_bar::PathHits,
    /// The Back button's bounds from the last frame, for springing back.
    back_bounds: Rc<std::cell::Cell<Option<Bounds<gpui::Pixels>>>>,
    /// Where the shelf strip was last drawn, for drops onto it.
    shelf_bounds: Rc<std::cell::Cell<Option<Bounds<gpui::Pixels>>>>,
    /// The destination under the pointer during a drag, for surfaces whose
    /// hover outline the window draws (Back, path bar, search results).
    drop_hover: Option<DropHit>,
    /// Volumes of the current native drag's sources and targets, read off the
    /// main thread, so the drag cursor can show a copy across volumes.
    drag_devices: DragDevices,
    _subscriptions: Vec<Subscription>,
}

/// Device numbers for one drag, filled in by background reads.
#[derive(Default)]
struct DragDevices {
    /// The readable sources' devices, once read.
    sources: Option<Vec<u64>>,
    targets: HashMap<PathBuf, Option<u64>>,
    reading: HashSet<PathBuf>,
    reading_sources: bool,
    shown_operation: Option<gpui::DragOperation>,
}

/// View ▸ Theme…: "System" first, then every theme in the index. Moving the
/// cursor shows a theme at once; Return keeps it, Escape goes back.
struct ThemePicker {
    focus: FocusHandle,
    choice: crate::theme_choice::ThemeChoice,
}

impl CrowWindow {
    fn new(
        dir: PathBuf,
        bench: bool,
        bench_filter: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let show_hidden = cx.global::<Ui>().settings.show_hidden_files;
        let search_includes_hidden = cx.global::<Ui>().settings.search_includes_hidden;
        if !bench {
            ui::record_visit(&dir, cx);
        }
        let start_mode = Some(cx.global::<Ui>().views.default_view());
        let info = cx.new(InfoPane::new);
        let pane = cx.new(|cx| Pane::new(dir.clone(), show_hidden, start_mode, bench, bench_filter, info.clone(), cx));
        if let Some(service) = cx.try_global::<crate::folder_sizes::SizeService>() {
            let service = service.0.clone();
            cx.observe(&service, |_, _, cx| cx.notify()).detach();
        }
        let sidebar = cx.new(|cx| {
            let mut sidebar = Sidebar::new(cx);
            sidebar.set_current(dir, cx);
            sidebar
        });
        let focus = pane.read(cx).focus_handle().clone();
        window.focus(&focus, cx);
        let mut sheet = None;
        if !bench && crate::onboarding::take_pending(cx) {
            let focus = cx.focus_handle();
            let show = cx.focus_handle();
            let no = cx.focus_handle();
            window.focus(&focus, cx);
            sheet = Some(Sheet::Onboarding { focus, show, no });
        }
        let panes = Rc::new(RefCell::new(vec![pane.downgrade()]));
        let release_panes = panes.clone();
        let release_sidebar = sidebar.clone();
        let release_info = info.clone();
        let owner = cx.entity_id();
        let window_id = window.window_handle().window_id();
        // The red button and Cmd-W ask the coordinator before a last window closes
        // over pending work; GPUI calls this before tearing anything down.
        let close_owner = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            close_owner.update(cx, |this, cx| this.window_should_close(window, cx)).unwrap_or(true)
        });
        let subscriptions = vec![
            cx.observe(&pane, |_, _, cx| cx.notify()),
            cx.subscribe_in(&pane, window, |this, _, event, window, cx| this.on_pane_event(event, window, cx)),
            cx.observe(&info, |_, _, cx| cx.notify()),
            cx.subscribe_in(&info, window, |this, _, event, window, cx| this.on_info_event(event, window, cx)),
            cx.subscribe_in(&sidebar, window, |this, _, event, window, cx| this.on_sidebar_event(event, window, cx)),
            cx.observe_window_appearance(window, |_, _, cx| reload_theme(cx)),
            // Another window coming to the front mid-drag must be able to receive it,
            // even while the pointer stays inside Crow's bounds.
            cx.observe_window_activation(window, |this, window, cx| {
                crate::input_diag::log_activation(window);
                if window.is_window_active() {
                    // Tags made in Finder while Crow was in the background.
                    crate::tags::refresh_if_stale(cx);
                }
                if !window.is_window_active() {
                    window.promote_active_drag_to_platform(cx);
                    // The pointer can stay over the path while another app is active;
                    // the pill must not stay on screen with it.
                    this.path_hovered = false;
                    this.finish_side_pane_resize(cx);
                    cx.notify();
                }
            }),
            // Focus on an element that left the tree (an emptied results list, a hidden pane)
            // dispatches keys from the bare root, above the Crow context, so every key goes dead.
            cx.on_focus_lost(window, |this, window, cx| this.focus_center(window, cx)),
            // A reloaded views.toml applies to every tab's folder at once; a changed
            // show_preview is the column's new default for this window.
            cx.observe_global::<Ui>(|this, cx| {
                this.leave_gone_volumes(cx);
                let default = cx.global::<Ui>().settings.show_preview;
                this.info.update(cx, |info, cx| info.set_default(default, cx));
                for pane in this.all_panes() {
                    pane.update(cx, |pane, cx| pane.apply_view(cx));
                }
            }),
            // A closed window must not keep the app-wide tip on screen.
            cx.on_release(move |_, cx| crate::tips::closed(owner, cx)),
            cx.on_release(move |_, cx| crate::audio::window_closed(window_id, cx)),
            // Window teardown drops every view-owned coordinator binding: Info,
            // the sidebar and any tab that was not active when the window closed.
            cx.on_release(move |_, cx| {
                release_sidebar.update(cx, |sidebar, cx| sidebar.release_plugins(cx));
                release_info.update(cx, |info, cx| info.release_plugins(cx));
                for pane in release_panes.borrow().iter().filter_map(gpui::WeakEntity::upgrade) {
                    pane.update(cx, |pane, cx| pane.release_listings(cx));
                }
            }),
        ];
        Self {
            split_drag: None,
            split_motion: Default::default(),
            tabs: Tabs::new(Panes::new(pane)),
            closed_tabs: Vec::new(),
            volume_paths: volume_paths(cx),
            sidebar,
            info,
            info_from_sidebar: false,
            side_panes: side_panes::SidePanes::new(cx),
            git_review: None,
            column_picker: None,
            tag_picker: None,
            app_chooser: None,
            tag_editor: None,
            connect_sheet: None,
            connecting: None,
            bench,
            show_hidden,
            search_includes_hidden,
            sheet,
            exits: Exits::default(),
            search_motion: None,
            last_search_open: false,
            title_hover: None,
            last_tabs: Vec::new(),
            tab_motions: Vec::new(),
            pane_slide: None,
            left_slide: None,
            exit_fade: std::cell::Cell::new(None),
            activity_last: None,
            activity_row_height: Default::default(),
            activity_ghost: None,
            activity_focus: cx.focus_handle(),
            activity_controls: HashMap::new(),
            activity_rows: Default::default(),
            picker: None,
            palette: None,
            search: None,
            sprung_search: None,
            path_edit: None,
            edit_generation: 0,
            path_hovered: false,
            refocus_overlay: false,
            window_was_active: false,
            tip: None,
            zero_streak: ZeroMatchStreak::new(),
            walk_visit: None,
            panes,
            drag: DragMachine::default(),
            drag_tab: None,
            drag_pane: None,
            drag_epoch: None,
            drag_timer_token: None,
            drop_pending: false,
            path_hits: Default::default(),
            back_bounds: Default::default(),
            shelf_bounds: Default::default(),
            drop_hover: None,
            drag_devices: DragDevices::default(),
            _subscriptions: subscriptions,
        }
    }

    fn all_panes(&self) -> impl Iterator<Item = &Entity<Pane>> {
        self.tabs.iter().flat_map(|(_, panes)| panes.iter())
    }

    /// Move every tab off a volume that was ejected or unmounted. A rename also
    /// drops a path but adds one, and is left alone.
    fn leave_gone_volumes(&mut self, cx: &mut Context<Self>) {
        let now = volume_paths(cx);
        if now == self.volume_paths {
            return;
        }
        let before = std::mem::replace(&mut self.volume_paths, now);
        if self.volume_paths.iter().any(|path| !before.contains(path)) {
            return;
        }
        let home = cx.global::<Ui>().home.clone();
        let panes: Vec<_> = self.all_panes().cloned().collect();
        for gone in before.iter().filter(|path| !self.volume_paths.contains(path)) {
            for pane in &panes {
                pane.update(cx, |pane, cx| pane.leave_volume(gone, &home, cx));
            }
        }
    }

    fn pane(&self) -> &Entity<Pane> {
        self.tabs.active().focused()
    }

    /// The search session that owns the center: the transient Cmd-F overlay, or
    /// the active tab's saved-query destination.
    fn active_search(&self, cx: &App) -> Option<Entity<SearchView>> {
        self.search.clone().or_else(|| {
            let pane = self.pane().read(cx);
            if pane.saved_unavailable(cx).is_some() { None } else { pane.saved_session() }
        })
    }

    /// Tell every tab whether it is visible; hidden saved sessions defer reruns.
    fn sync_tab_activity(&self, cx: &mut App) {
        let active = self.tabs.active_index();
        for (index, pane) in
            self.tabs.iter().enumerate().flat_map(|(i, (_, panes))| panes.iter().map(move |pane| (i, pane)))
        {
            pane.update(cx, |pane, cx| pane.set_tab_active(index == active, cx));
        }
    }

    /// Focus whatever fills the center: the search field while search covers the pane,
    /// else the active pane. Never the pane under an open search, which isn't rendered.
    fn focus_center(&self, window: &mut Window, cx: &mut App) {
        if let Some(search) = &self.search {
            search.update(cx, |search, cx| search.focus_input(window, cx));
            return;
        }
        if let Some(search) = self.active_search(cx) {
            if !search.update(cx, |search, cx| search.focus_results(window, cx)) {
                search.update(cx, |search, cx| search.focus_input(window, cx));
            }
            return;
        }
        let handle = self.pane().read(cx).focus_handle().clone();
        window.focus(&handle, cx);
    }

    /// Whether any modal surface (sheet, palette, pickers, review) is open. Every
    /// way of opening one checks this, so two never stack and none steals focus.
    pub(crate) fn overlay_open(&self) -> bool {
        self.sheet.is_some()
            || self.picker.is_some()
            || self.palette.is_some()
            || self.git_review.is_some()
            || self.column_picker.is_some()
            || self.tag_picker.is_some()
            || self.app_chooser.is_some()
            || self.tag_editor.is_some()
            || self.connect_sheet.is_some()
    }

    /// The focus surfaces the topmost overlay owns, in the precedence the fuzzer's
    /// focus invariant uses. Empty when no overlay is open: the pane, the sidebar
    /// and their text fields own focus then.
    fn overlay_focus_surfaces(&self, cx: &App) -> Vec<(&'static str, FocusHandle)> {
        let mut allowed: Vec<(&'static str, FocusHandle)> = Vec::new();
        if let Some(sheet) = &self.sheet {
            if let Sheet::SavedQuery(form) = sheet {
                allowed.extend(form.focus_surfaces(cx).into_iter().map(|focus| ("saved query field", focus)));
            }
            allowed.push(("sheet", sheet.focus().clone()));
            // The first-launch sheet's two choices are its tab ring; the render
            // invariant must not pull focus back to the panel.
            if let Sheet::Onboarding { show, no, .. } = sheet {
                allowed.push(("sheet choice", show.clone()));
                allowed.push(("sheet choice", no.clone()));
            }
            if let Some(buttons) = sheet.buttons() {
                allowed.extend(buttons.iter().cloned().map(|focus| ("sheet button", focus)));
            }
            if let Sheet::Conflict { controls, .. } = sheet {
                allowed.extend(controls.iter().cloned().map(|focus| ("conflict control", focus)));
            }
            if let Sheet::BatchRename(batch) = sheet {
                allowed.extend(batch.focus_surfaces(cx).into_iter().map(|focus| ("batch rename field", focus)));
            }
        } else if let Some(palette) = &self.palette {
            allowed.push(("palette", palette.input.read(cx).focus_handle(cx)));
        } else if let Some(chooser) = &self.app_chooser {
            allowed.push(("app chooser", chooser.input.read(cx).focus_handle(cx)));
        } else if let Some(editor) = &self.tag_editor {
            allowed.extend(editor.focus_surfaces(cx).into_iter().map(|focus| ("tag editor", focus)));
        } else if let Some(sheet) = &self.connect_sheet {
            allowed.extend(sheet.focus_surfaces(cx).into_iter().map(|focus| ("connect sheet", focus)));
        } else if let Some(picker) = &self.picker {
            allowed.push(("picker", picker.focus.clone()));
        } else if let Some(picker) = &self.column_picker {
            allowed.push(("column picker", picker.focus.clone()));
            allowed.extend(picker.buttons.iter().cloned().map(|focus| ("column picker button", focus)));
        } else if let Some(picker) = &self.tag_picker {
            allowed.push(("tag picker", picker.focus.clone()));
            allowed.extend(picker.buttons().iter().cloned().map(|focus| ("tag picker button", focus)));
        } else if let Some(review) = &self.git_review {
            allowed.push(("git review", review.focus.clone()));
        } else if let Some(search) = &self.search {
            let search = search.read(cx);
            allowed.push(("search field", search.input_focus_handle(cx)));
            allowed.push(("search results", search.results_focus_handle()));
            // The documented Tab cycle goes field -> results -> sidebar -> field.
            if self.sidebar_takes_focus(cx) {
                allowed.push(("sidebar", self.sidebar.read(cx).focus_handle(cx)));
            }
            allowed.push(("sidebar divider", self.side_panes.left_focus.clone()));
            allowed.push(("preview divider", self.info.read(cx).splitter_focus().clone()));
            let controls = self.info.read(cx).control_focus_handles();
            allowed.extend(controls.iter().cloned().map(|focus| ("info control", focus)));
            // ⌘L can edit the path while search is open; the bar's field owns focus then.
            if let Some(edit) = &self.path_edit {
                allowed.push(("path field", edit.input.read(cx).focus_handle(cx)));
            }
        }
        allowed
    }

    // ----- window actions -----

    fn new_window(&mut self, _: &NewWindow, _window: &mut Window, cx: &mut Context<Self>) {
        if self.pane().read(cx).in_trash() {
            let home = cx.global::<Ui>().home.clone();
            let opening = open(home, false, None, cx);
            cx.spawn(async move |_, cx| {
                let Some(handle) = opening.await else { return };
                let _ = handle.update(cx, |this, _, cx| {
                    this.pane().update(cx, |pane, cx| pane.open_trash(cx));
                });
            })
            .detach();
            return;
        }
        let dir = self.pane().read(cx).current_dir(cx);
        open(dir, false, None, cx).detach();
    }

    fn minimize(&mut self, _: &Minimize, window: &mut Window, _: &mut Context<Self>) {
        window.minimize_window();
    }

    fn zoom(&mut self, _: &Zoom, window: &mut Window, _: &mut Context<Self>) {
        window.zoom_window();
    }

    fn new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.pane().read(cx).in_trash() {
            let home = cx.global::<Ui>().home.clone();
            self.open_tab_at(home, window, cx);
            self.pane().update(cx, |pane, cx| pane.open_trash(cx));
            return;
        }
        let dir = self.pane().read(cx).current_dir(cx);
        self.open_tab_at(dir, window, cx);
    }

    fn open_tab_at(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| {
            pane.cancel_marquee(cx);
        });
        if self.search.is_some() {
            self.close_search(window, cx);
        }
        self.close_tip(cx);
        let pane = self.make_browser(dir, window, cx);
        self.tabs.open(Panes::new(pane));
        self.sync_tab_activity(cx);
        self.announce_active_scope(cx);
        self.focus_center(window, cx);
        cx.notify();
    }

    fn make_browser(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Entity<Pane> {
        // A new tab keeps the window's view when views don't follow folders.
        let mode = self.pane().read(cx).mode();
        self.make_browser_in(dir, mode, window, cx)
    }

    fn make_browser_in(
        &mut self,
        dir: PathBuf,
        mode: ViewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Pane> {
        let show_hidden = self.show_hidden;
        let start_mode = Some(mode);
        let pane = cx.new(|cx| Pane::new(dir, show_hidden, start_mode, false, None, self.info.clone(), cx));
        self._subscriptions.push(cx.observe(&pane, |_, _, cx| cx.notify()));
        self._subscriptions
            .push(cx.subscribe_in(&pane, window, |this, _, event, window, cx| this.on_pane_event(event, window, cx)));
        self.panes.borrow_mut().push(pane.downgrade());
        pane
    }

    /// A tab switch or the end of a search changes the active plugin scope even
    /// when the destination pane already announced the same folder.
    fn announce_active_scope(&self, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.announce_plugin_scope(cx));
    }

    fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| {
            pane.cancel_marquee(cx);
        });
        if self.search.is_some() {
            self.close_search(window, cx);
        }
        self.close_tip(cx);
        if self.tabs.active().other().is_some() {
            self.tabs.active_mut().focus_other();
            self.keep_focused(window, cx);
            return;
        }
        let index = self.tabs.active_index();
        if let Some(closed) = self.tabs.close_active() {
            let pane = closed.focused().read(cx);
            self.closed_tabs.push(ClosedTab { index, history: pane.history(), mode: pane.mode() });
            if self.closed_tabs.len() > CLOSED_TABS_KEPT {
                self.closed_tabs.remove(0);
            }
            // Free the closed tab's 100k listing off the main thread.
            for pane in closed.iter() {
                pane.update(cx, |pane, cx| pane.release_listings(cx));
            }
        } else {
            // The last tab closes the window; Crow stays running with no windows.
            // Pending work asks first, or the window stays open with its tab.
            if !self.window_should_close(window, cx) {
                return;
            }
            // Release its listing before the window drops.
            for pane in self.tabs.active().iter() {
                pane.update(cx, |pane, cx| pane.release_listings(cx));
            }
            window.remove_window();
            return;
        }
        self.sync_tab_activity(cx);
        self.announce_active_scope(cx);
        self.focus_center(window, cx);
        cx.notify();
    }

    fn reopen_closed_tab(&mut self, _: &ReopenClosedTab, window: &mut Window, cx: &mut Context<Self>) {
        let Some(closed) = self.closed_tabs.pop() else { return };
        self.pane().update(cx, |pane, cx| pane.cancel_marquee(cx));
        if self.search.is_some() {
            self.close_search(window, cx);
        }
        self.close_tip(cx);
        let home = cx.global::<Ui>().home.clone();
        let dir = closed.history.current().as_folder().map_or(home, Path::to_path_buf);
        let pane = self.make_browser_in(dir, closed.mode, window, cx);
        pane.update(cx, |pane, cx| pane.restore_history(closed.history, window, cx));
        self.tabs.open_at(closed.index, Panes::new(pane));
        self.sync_tab_activity(cx);
        self.announce_active_scope(cx);
        self.focus_center(window, cx);
        cx.notify();
    }

    fn cycle_tab(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| {
            pane.cancel_marquee(cx);
        });
        if self.search.is_some() {
            self.close_search(window, cx);
        }
        self.close_tip(cx);
        self.tabs.cycle(delta);
        self.sync_tab_activity(cx);
        if self.tabs.len() > 1 {
            self.announce_active_scope(cx);
        }
        self.focus_center(window, cx);
        cx.notify();
    }

    fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_tab(1, window, cx);
    }

    fn previous_tab(&mut self, _: &PreviousTab, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_tab(-1, window, cx);
    }

    fn switch_focus(&mut self, _: &SwitchFocus, window: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| {
            pane.cancel_marquee(cx);
        });
        let sidebar = self.sidebar.read(cx).focus_handle(cx);
        if sidebar.is_focused(window) {
            self.record_walk_visit(cx);
            self.focus_center(window, cx);
        } else {
            window.focus(&sidebar, cx);
        }
        cx.notify();
    }

    fn toggle_hidden(&mut self, _: &ToggleHiddenFiles, _: &mut Window, cx: &mut Context<Self>) {
        let show = !cx.global::<Ui>().settings.show_hidden_files;
        // This window is already borrowed: update it directly, then let the
        // setting update the other windows (its own handle update fails safely).
        self.show_hidden = show;
        for pane in self.all_panes() {
            pane.update(cx, |pane, cx| {
                pane.begin_list_fade();
                pane.set_show_hidden(show, cx);
            });
        }
        if let Some(search) = &self.search {
            search.update(cx, |search, cx| search.set_show_hidden(show, cx));
        }
        crate::ui::set_setting(crate::ui::SettingChange::ShowHiddenFiles(show), cx);
    }

    /// The `search_includes_hidden` setting changed: rerun this window's open
    /// search and rebuild its open palette. Idempotent.
    fn set_search_includes_hidden(&mut self, include: bool, cx: &mut Context<Self>) {
        if self.search_includes_hidden == include {
            return;
        }
        self.search_includes_hidden = include;
        if let Some(search) = &self.search {
            search.update(cx, |search, cx| search.set_search_includes_hidden(include, cx));
        }
        if self.palette.is_some() {
            let query =
                self.palette.as_ref().map(|palette| palette.input.read(cx).text().to_owned()).unwrap_or_default();
            self.refresh_palette(&query, cx);
        }
        cx.notify();
    }

    fn toggle_sidebar(&mut self, _: &ToggleSidebar, window: &mut Window, cx: &mut Context<Self>) {
        let hide = !cx.global::<Ui>().sidebar_hidden;
        cx.global_mut::<Ui>().sidebar_hidden = hide;
        // Focus must not stay in a column that is gone.
        if hide && self.sidebar.read(cx).focus_handle(cx).contains_focused(window, cx) {
            self.focus_center(window, cx);
        }
        self.left_slide = Some(PaneSlide { started: crate::clock::now(), opening: !hide });
        crate::menus::refresh(cx);
        cx.refresh_windows();
    }

    /// Whether focus may be in the left sidebar: it is shown, or still sliding away.
    /// A hidden sidebar that keeps focus is a trap the focus invariant must report.
    fn sidebar_takes_focus(&self, cx: &App) -> bool {
        !cx.global::<Ui>().sidebar_hidden || self.left_look(cx).is_some_and(|look| look.width > 0.0 || look.overlay)
    }

    /// How the left sidebar looks now: `None` when it is not moving, else its slide.
    fn left_look(&self, cx: &App) -> Option<SlideLook> {
        let slide = self.left_slide?;
        let mode = cx.global::<Ui>().feedback.mode;
        crow_core::motion::progress(
            mode,
            slide.started,
            crate::clock::now(),
            crow_core::motion::ms::PANE_SLIDE,
            crow_core::motion::ms::LOW_IN,
        )
        .map(|t| slide_look(mode, slide.opening, t))
    }

    /// The share of the sidebar's width that takes room: 1 shown, 0 hidden, between while it slides.
    fn left_share(&self, cx: &App) -> f32 {
        match self.left_look(cx) {
            Some(look) => {
                if look.overlay {
                    0.0
                } else {
                    look.width
                }
            }
            None => f32::from(!cx.global::<Ui>().sidebar_hidden),
        }
    }

    /// Start the right column's slide if its visibility changed since `was_visible`.
    fn begin_pane_slide(&mut self, was_visible: bool, cx: &mut Context<Self>) {
        let visible = self.info.read(cx).visible();
        if visible != was_visible {
            self.pane_slide = Some(PaneSlide { started: crate::clock::now(), opening: visible });
        }
    }

    fn toggle_preview(&mut self, _: &TogglePreview, _: &mut Window, cx: &mut Context<Self>) {
        let show = !self.info.read(cx).visible();
        let was_visible = !show;
        crate::ui::set_show_preview(show, cx);
        self.info.update(cx, |info, cx| {
            info.set_visible(show, cx);
            if show {
                info.set_tab(InfoTab::Preview, cx);
            }
        });
        self.begin_pane_slide(was_visible, cx);
        cx.notify();
    }

    /// View ▸ Fit Preview Text to Width: the choice holds for every window and the next launch.
    fn toggle_fit_preview_text(
        &mut self,
        _: &crate::actions::ToggleFitPreviewText,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fit = !cx.global::<Ui>().settings.preview_fit_text;
        crate::ui::set_setting(crate::ui::SettingChange::PreviewFitText(fit), cx);
    }

    fn scroll_preview_down(&mut self, _: &crate::actions::ScrollPreviewDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_preview(true, cx);
    }

    fn scroll_preview_up(&mut self, _: &crate::actions::ScrollPreviewUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_preview(false, cx);
    }

    /// Scroll the text preview on screen by a page: Gallery's cell, or the Preview tab.
    fn scroll_preview(&mut self, down: bool, cx: &mut Context<Self>) {
        use crate::code_view::Place;
        let pane_tab = {
            let info = self.info.read(cx);
            info.visible() && info.tab() == InfoTab::Preview
        };
        let (preview, place) = match self.active_search(cx) {
            Some(search) => (search.read(cx).preview_parts().and_then(|(_, preview)| preview), Place::Pane),
            None => {
                let pane = self.pane().read(cx);
                let place = if pane.mode() == ViewMode::Gallery { Place::Gallery } else { Place::Pane };
                (pane.preview(cx).cloned(), place)
            }
        };
        if let Some(code) = preview.and_then(|preview| preview.code).filter(|_| place == Place::Gallery || pane_tab) {
            code.page(place, down);
            // The box may belong to the pane's or the search's view.
            cx.refresh_windows();
        }
    }

    /// The audio files whose previews are on screen, the focused pane's first.
    pub(crate) fn shown_audio(&self, window: &Window, cx: &App) -> Vec<crate::audio::Shown> {
        let info = self.info.read(cx);
        let sidebar = info.visible() && info.tab() == InfoTab::Preview;
        let mut shown = Vec::new();
        if let Some(search) = self.active_search(cx) {
            // A narrow search hides the column unless it was asked for.
            let column = sidebar && (info.explicit() || window.viewport_size().width >= NARROW_SEARCH);
            let place = (search.entity_id(), None);
            let audio = search.read(cx).shown_audio().filter(|_| column);
            shown.extend(audio.map(|(path, duration)| crate::audio::Shown { place, path, duration }));
            if self.search.is_some() {
                return shown;
            }
        }
        let panes = self.tabs.active();
        for (pane, focused) in std::iter::once((panes.focused(), true)).chain(panes.other().map(|pane| (pane, false))) {
            let place = pane.entity_id();
            let pane = pane.read(cx);
            if pane.saved_session().is_none() {
                let audio = pane.shown_audio(sidebar && focused, cx).into_iter();
                let place = (place, Some(pane.mode()));
                shown.extend(audio.map(|(path, duration)| crate::audio::Shown { place, path, duration }));
            }
        }
        shown
    }

    /// What the audio commands act on: the file the player holds, or else the previewed one.
    fn audio_target(&self, window: &Window, cx: &App) -> Option<(PathBuf, Duration)> {
        crate::audio::current(window, cx).or_else(|| {
            let shown = self.shown_audio(window, cx);
            shown.into_iter().find_map(|shown| Some((shown.path, shown.duration?)))
        })
    }

    fn play_pause_preview(
        &mut self,
        _: &crate::actions::PlayPausePreview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((path, duration)) = self.audio_target(window, cx) {
            crate::audio::toggle(&path, duration, window, cx);
        }
    }

    fn skip_preview(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((path, duration)) = self.audio_target(window, cx) {
            crate::audio::skip(&path, duration, forward, window, cx);
        }
    }

    /// File ▸ Set Folder as Projects Root: the folder shown becomes the Projects root.
    fn add_project_root(&mut self, _: &crate::actions::AddProjectRoot, _: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.pane().read(cx).focused_path(cx) else { return };
        crate::ui::edit_sidebar(crow_core::SidebarEdit::AddProjectRoot(dir), cx);
        crate::git::refresh_projects(cx);
    }

    fn remove_project_root(&mut self, _: &crate::actions::RemoveProjectRoot, _: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.pane().read(cx).focused_path(cx) else { return };
        crate::ui::edit_sidebar(crow_core::SidebarEdit::RemoveProjectRoot(dir), cx);
        crate::git::refresh_projects(cx);
    }

    fn refresh_projects(&mut self, _: &crate::actions::RefreshProjects, _: &mut Window, cx: &mut Context<Self>) {
        crate::git::refresh_projects(cx);
    }

    /// ⌘I: open the right sidebar on Info (idempotent).
    /// Unlike ⇧⌘P this does not change the setting, so the column can be opened
    /// in a window whose default is off.
    fn show_git_diff(&mut self, _: &crate::actions::ShowGitDiff, _: &mut Window, cx: &mut Context<Self>) {
        if crate::git::provider_enabled(cx) {
            let was_visible = self.info.read(cx).visible();
            self.info.update(cx, |info, cx| {
                info.set_visible(true, cx);
                info.set_tab(InfoTab::GitDiff, cx);
            });
            self.begin_pane_slide(was_visible, cx);
            cx.notify();
        } else {
            crate::operations::message("Git Diff needs the Git plugin: approve it in Settings ▸ Plugins", false, cx);
        }
    }

    /// ⌘I shows the Info tab; pressed again, the keys go to its first control.
    fn show_info(&mut self, _: &ShowInfo, window: &mut Window, cx: &mut Context<Self>) {
        let info = self.info.clone();
        let visible = info.read(cx).visible();
        if visible && info.read(cx).tab() == InfoTab::Info {
            info.update(cx, |info, cx| info.focus_first_control(window, cx));
            cx.notify();
            return;
        }
        info.update(cx, |info, cx| {
            info.set_visible(true, cx);
            info.set_tab(InfoTab::Info, cx);
        });
        self.begin_pane_slide(visible, cx);
        cx.notify();
    }

    /// ⌥⌘P: open the right sidebar, or step to its next tab (Preview, Info, Activity, then Git Diff when the
    /// Git package is on) and around again.
    fn cycle_right_sidebar(&mut self, _: &CycleRightSidebar, _: &mut Window, cx: &mut Context<Self>) {
        let info = self.info.clone();
        let (visible, tab) = {
            let info = info.read(cx);
            (info.visible(), info.tab())
        };
        let git = crate::git::provider_enabled(cx);
        info.update(cx, |info, cx| {
            info.set_visible(true, cx);
            if visible {
                info.set_tab(
                    match tab {
                        InfoTab::Preview => InfoTab::Info,
                        InfoTab::Info => InfoTab::Activity,
                        InfoTab::Activity if git => InfoTab::GitDiff,
                        InfoTab::Activity | InfoTab::GitDiff => InfoTab::Preview,
                    },
                    cx,
                );
            }
        });
        self.begin_pane_slide(visible, cx);
        cx.notify();
    }

    fn refuse_folder_command(&self, cx: &mut Context<Self>) {
        let text = if self.pane().read(cx).in_trash() {
            "Nothing new can be made in the Trash"
        } else {
            "Open a folder to use this command"
        };
        operations::message(text, false, cx);
        cx.notify();
    }

    /// Go ▸ Trash: the Trash in this tab, like a sidebar click.
    fn go_to_trash(&mut self, _: &GoToTrash, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.is_some() {
            self.close_search(window, cx);
        }
        self.walk_visit = None;
        self.pane().update(cx, |pane, cx| pane.open_trash(cx));
        self.focus_center(window, cx);
        cx.notify();
    }

    fn go_to_recents(&mut self, _: &GoToRecents, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.is_some() {
            self.close_search(window, cx);
        }
        self.walk_visit = None;
        self.pane().update(cx, |pane, cx| pane.open_recents(window, cx));
        cx.notify();
    }

    /// Measure folders once, even when automatic folder sizes are off.
    fn calculate_folder_sizes(&mut self, _: &CalculateFolderSizes, _: &mut Window, cx: &mut Context<Self>) {
        let search = self.active_search(cx);
        let pane = self.pane().read(cx);
        if pane.folder().is_none() {
            self.refuse_folder_command(cx);
            return;
        }
        let paths = match search {
            Some(search) => search
                .read(cx)
                .selected_entry()
                .filter(|(_, is_dir)| *is_dir)
                .map(|(path, _)| path)
                .into_iter()
                .collect(),
            None => pane.folder_paths(cx),
        };
        let service = cx.global::<crate::folder_sizes::SizeService>().0.clone();
        service.update(cx, |service, cx| service.measure_once(&paths, cx));
        cx.notify();
    }

    /// The Info tab's Where link: leave search, show the parent folder, focus the list.
    fn on_info_event(&mut self, event: &InfoPaneEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            InfoPaneEvent::Navigate(path) => {
                if self.search.is_some() {
                    self.close_search(window, cx);
                }
                // The item's own folder is often the one shown: focus the list
                // without adding a duplicate history step.
                if self.pane().read(cx).focused_path(cx).as_ref() != Some(path) {
                    let path = path.clone();
                    self.pane().update(cx, |pane, cx| pane.navigate(path, cx));
                }
                self.focus_center(window, cx);
                cx.notify();
            }
            InfoPaneEvent::EditTags { paths } => {
                // The Info tab shows the search's selection while search is open.
                let paths = paths.clone().unwrap_or_else(|| match &self.search {
                    Some(search) => search.read(cx).selected_paths(),
                    None => self.pane().read(cx).selected_paths(cx),
                });
                self.open_tag_editor(paths, window, cx);
            }
            InfoPaneEvent::Change { paths, change } => {
                // Too many items for the tab to have read: the whole selection.
                let paths = paths.clone().unwrap_or_else(|| match &self.search {
                    Some(search) => search.read(cx).selected_paths(),
                    None => self.pane().read(cx).selected_paths(cx),
                });
                if !paths.is_empty() {
                    self.run_request(Request::SetMetadata { paths: paths.into(), change: *change }, window, cx);
                }
            }
            InfoPaneEvent::OpenWith { paths, app } => self.set_open_with(paths.clone(), app.clone(), window, cx),
            InfoPaneEvent::ChangeAll { app, extension, like } => {
                self.ask_change_all(app.clone(), extension, like.clone(), window, cx)
            }
            InfoPaneEvent::LeaveControls => {
                self.focus_center(window, cx);
                cx.notify();
            }
        }
    }

    /// Point the Info tab at what the keys currently describe: the search result,
    /// the sidebar's cursor folder, or the pane's cursor/selection.
    fn sync_info_target(&mut self, window: &Window, cx: &mut Context<Self>) {
        let info = self.info.clone();
        let (visible, tab) = {
            let info = info.read(cx);
            (info.visible(), info.tab())
        };
        let active_search = self.active_search(cx);
        let diff = if visible && tab == InfoTab::GitDiff && crate::git::provider_enabled(cx) {
            let entry = if let Some(search) = &active_search {
                search.read(cx).preview_parts().map(|(entry, _)| entry)
            } else {
                self.pane().read(cx).cursor_entry(cx)
            };
            entry.filter(|entry| !entry.is_dir && !entry.dataless).and_then(|entry| {
                let folder = entry.path.parent()?;
                let (snapshot, mut relative) = crate::git::snapshot_for_folder(cx, folder)?;
                relative.push(entry.path.file_name()?);
                (!snapshot.unavailable && snapshot.entries.get(&relative).is_some_and(|status| status.is_changed()))
                    .then_some((snapshot, relative))
            })
        } else {
            None
        };
        info.update(cx, |info, cx| {
            if info.tab() == InfoTab::GitDiff && !crate::git::provider_enabled(cx) {
                info.set_tab(InfoTab::Preview, cx);
            }
            info.sync_git_diff(diff, cx);
        });
        if !visible || tab != InfoTab::Info {
            // The column or tab went away with a control focused: the keys must
            // not stay with something that is no longer drawn.
            if info.read(cx).controls_focused(window) && self.sheet.is_none() {
                cx.defer_in(window, |this, window, cx| this.focus_center(window, cx));
            }
            return;
        }
        if self.sheet.is_some() || self.palette.is_some() || self.picker.is_some() {
            return;
        }
        // Using a control moves focus off the sidebar; keep describing its folder.
        let from_sidebar = self.sidebar.read(cx).focus_handle(cx).is_focused(window)
            || (self.info_from_sidebar && info.read(cx).controls_focused(window));
        self.info_from_sidebar = from_sidebar && active_search.is_none();
        let (target, key) = if let Some(search) = &active_search {
            search.read(cx).info_target()
        } else if from_sidebar {
            self.sidebar_info_target(cx)
        } else {
            self.pane().read(cx).info_target(cx)
        };
        info.update(cx, |info, cx| info.set_target(target, key, cx));
    }

    /// The sidebar's cursor row is a folder; its listing may already be the center's.
    fn sidebar_info_target(&self, cx: &App) -> (Option<InfoTarget>, Option<InfoKey>) {
        let Some(path) = self.sidebar.read(cx).cursor_path(cx) else { return (None, None) };
        let items = self.pane().read(cx).folder_items(&path, cx);
        let entry = Entry {
            name: crate::style::display_name(&path),
            path: path.clone(),
            is_dir: true,
            is_symlink: false,
            is_alias: false,
            package: Default::default(),
            icon_kind: crow_fs::IconKind::default(),
            hidden: false,
            dataless: false,
            size: 0,
            modified: None,
            created: None,
            added: None,
            opened: None,
        };
        (Some(InfoTarget::Single { entry, items }), Some(InfoKey::Single(path)))
    }

    /// Shift-Cmd-G: the palette with this folder's path typed, ready for a child's
    /// name, Tab completion or a whole new path (Finder's Go to Folder, in Cmd-K).
    fn go_to_folder(&mut self, _: &GoToFolder, window: &mut Window, cx: &mut Context<Self>) {
        let home = cx.global::<Ui>().home.clone();
        let current = self
            .pane()
            .read(cx)
            .focused_path(cx)
            .map(|path| crow_core::abbreviate_home(&path, &home))
            .unwrap_or_else(|| "~/".to_owned());
        let typed = if current.ends_with('/') { current } else { format!("{current}/") };
        self.open_palette(&typed, window, cx);
    }

    /// Tab completion for a typed path, off the main thread. The palette and the
    /// bar's field share it.
    fn complete_typed_path(&self, typed: String, cx: &mut Context<Self>) -> gpui::Task<Option<String>> {
        let home = cx.global::<Ui>().home.clone();
        let cwd = self.pane().read(cx).focused_path(cx).unwrap_or_else(|| home.clone());
        cx.background_spawn(async move { crow_core::complete_typed(&typed, &cwd, &home) })
    }

    fn view_as_icons(&mut self, _: &ViewAsIcons, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.set_mode(ViewMode::Icons, cx));
    }

    fn view_as_list(&mut self, _: &ViewAsList, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.set_mode(ViewMode::List, cx));
    }

    fn view_as_columns(&mut self, _: &ViewAsColumns, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
    }

    fn view_as_gallery(&mut self, _: &ViewAsGallery, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.set_mode(ViewMode::Gallery, cx));
    }

    fn view_as_space(&mut self, _: &ViewAsSpace, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.show_space_here(cx));
    }

    fn stop_scan(&mut self, _: &StopScan, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.cancel_space_scan(cx));
    }

    fn show_space_used(&mut self, _: &ShowSpaceUsed, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.show_space_used(cx));
    }

    fn icon_size_compact(&mut self, _: &IconSizeCompact, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.set_icon_size(crow_core::IconSize::Compact, cx));
    }

    fn icon_size_standard(&mut self, _: &IconSizeStandard, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.set_icon_size(crow_core::IconSize::Standard, cx));
    }

    fn icon_size_large(&mut self, _: &IconSizeLarge, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.set_icon_size(crow_core::IconSize::Large, cx));
    }

    fn icon_caption_off(&mut self, _: &IconCaptionOff, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.set_icon_caption(None, cx));
    }

    fn icon_caption_lines(&mut self, _: &IconCaptionLines, _: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.set_icon_caption(Some("git.lines-changed".to_owned()), cx));
    }

    fn open_parent(&mut self, _: &OpenParent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = self.active_search(cx) {
            search.update(cx, |search, cx| search.run_command(palette::CommandId::SearchReveal, window, cx));
        } else {
            self.pane().update(cx, |pane, cx| pane.open_parent(cx));
        }
    }

    fn go_back(&mut self, _: &GoBack, window: &mut Window, cx: &mut Context<Self>) {
        // An open search is a layer over the folder: Back closes it, like Esc.
        if self.search.is_some() {
            self.close_search(window, cx);
            return;
        }
        self.pane().update(cx, |pane, cx| pane.go_back(window, cx));
    }

    fn go_forward(&mut self, _: &GoForward, window: &mut Window, cx: &mut Context<Self>) {
        self.pane().update(cx, |pane, cx| pane.go_forward(window, cx));
    }

    // ----- rendering -----

    /// How far the title's folder icon has slid in, and whether it is still moving.
    fn title_slide(&self, mode: crow_core::motion::Effective, now: std::time::Instant) -> (f32, bool) {
        let Some((from, target, since)) = self.title_hover else { return (0.0, false) };
        match crow_core::motion::progress(
            mode,
            since,
            now,
            crow_core::motion::ms::SECTION,
            crow_core::motion::ms::LOW_IN,
        ) {
            Some(t) => (from + (target - from) * t, true),
            None => (target, false),
        }
    }

    fn set_title_hover(&mut self, hovered: bool, cx: &mut Context<Self>) {
        let mode = cx.global::<Ui>().feedback.mode;
        let now = crate::clock::now();
        let (from, _) = self.title_slide(mode, now);
        self.title_hover = Some((from, f32::from(hovered), now));
        cx.notify();
    }

    fn render_title_bar(&self, title: &str, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.global::<Ui>().theme.clone();
        let viewport = window.viewport_size().width;
        let left_share = self.left_share(cx);
        let width = viewport - self.side_panes.left_width() * left_share;
        let narrow = viewport < px(760.) || width < px(568.);
        // The fifth view segment costs 34 px: Search shrinks to its icon and then the segment goes later.
        let search_icon_only = width < px(558.);
        let no_space_segment = width < px(402.);
        let tight = width < px(458.);
        let (back, forward, mode, back_label, forward_label) = {
            let pane = self.pane().read(cx);
            let back_target = if self.search.is_some() { Some(pane.location()) } else { pane.back_target() };
            let back_label = back_target
                .map_or_else(|| "Back".to_owned(), |location| format!("Back to {}", self.location_name(location, cx)));
            let forward_label = pane.forward_target().map_or_else(
                || "Forward".to_owned(),
                |location| format!("Forward to {}", self.location_name(location, cx)),
            );
            (pane.can_go_back() || self.search.is_some(), pane.can_go_forward(), pane.mode(), back_label, forward_label)
        };
        // During a drag, Back is live whenever holding over it would spring back.
        let back = back || self.drag.can_spring_back();
        let back_drop = self.drop_hover.as_ref().is_some_and(|hit| hit.location == DropLocation::Back && hit.spring);
        let back_bounds = self.back_bounds.clone();
        let fg = color(theme.role("fg"));
        let muted = color(theme.role("fg-muted"));
        let surface = color(theme.role("surface"));
        let hover_icon = fg;
        let hover_surface = surface;
        let pressed_surface = color(theme.role("surface-raised"));
        let nav_button = |id: &'static str,
                          aria: String,
                          tooltip: String,
                          icon: Glyph,
                          enabled: bool,
                          action: &dyn gpui::Action,
                          cx: &App|
         -> gpui::Stateful<gpui::Div> {
            let icon = icons::glyph(icon, 16., "fg-muted", &theme).id("icon");
            let icon = if enabled { icon.group_hover(id, move |s| s.text_color(hover_icon)) } else { icon };
            let mut button = div()
                .id(id)
                .debug_selector(move || id.into())
                .role(Role::Button)
                .aria_label(aria)
                .aria_disabled(!enabled)
                .w(px(28.))
                .h(px(28.))
                .rounded(px(6.))
                .flex()
                .items_center()
                .justify_center()
                .child(icon);
            if enabled {
                button = button.group(id).hover(move |s| s.bg(hover_surface)).active(move |s| s.bg(pressed_surface));
            } else {
                button = button.opacity(0.4);
            }
            if enabled {
                with_action_tooltip(button, tooltip, action, KeyScope::Window, cx)
            } else {
                with_tooltip(button, tooltip, None)
            }
        };
        let nav = div()
            .flex()
            .gap(px(2.))
            .child(
                div()
                    .relative()
                    .on_children_prepainted(move |children, _, _| back_bounds.set(children.first().copied()))
                    .child(
                        nav_button("back", "Back".to_owned(), back_label, Glyph::Back, back, &GoBack, cx)
                            .on_click(cx.listener(|this, _, window, cx| this.go_back(&GoBack, window, cx))),
                    )
                    .when(back_drop, |wrap| {
                        wrap.child(
                            crate::style::drop_outline(&theme)
                                .inset_0()
                                .opacity(crate::drag_drop::back_cue_opacity(cx)),
                        )
                    }),
            )
            .child(
                nav_button("forward", "Forward".to_owned(), forward_label, Glyph::Forward, forward, &GoForward, cx)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.pane().update(cx, |p, cx| p.go_forward(window, cx))),
                    ),
            );

        // Finder's proxy icon: hovering the name slides it right and reveals the folder's
        // icon at its left, which drags the folder out. The name rests where it always
        // was; only the text moves, so nothing else in the toolbar shifts.
        let title_content = {
            let mode = cx.global::<Ui>().feedback.mode;
            let (slide, _) = self.title_slide(mode, crate::clock::now());
            let folder = {
                let pane = self.pane().read(cx);
                pane.location().as_folder().map(|_| pane.current_dir(cx))
            };
            let mut content = div()
                .id("title-content")
                .debug_selector(|| "title-content".into())
                .relative()
                .min_w_0()
                .flex()
                .items_center()
                .when(folder.is_some(), |content| {
                    content.on_hover(cx.listener(|this, hovered: &bool, _, cx| this.set_title_hover(*hovered, cx)))
                })
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .pl(px(TITLE_ICON_ROOM * slide))
                        .child(title.to_owned()),
                );
            if let Some(folder) = folder.filter(|_| slide > 0.0 || self.title_hover.is_some_and(|h| h.1 > 0.0)) {
                let source = crate::icon_packs::effective_icon_source(cx.global::<Ui>(), &folder);
                let resolver = crate::icon_packs::Resolver::for_source(cx, &source);
                let is_package = crow_fs::is_package_path(&folder);
                let ui = cx.global::<Ui>();
                let proxy = preview::styled_path_icon(
                    &resolver,
                    &folder,
                    true,
                    is_package,
                    ui.settings.icon_style,
                    &ui.home,
                    &theme,
                    16.,
                );
                let drag_icon = crate::style::icon(&folder, true, 22);
                let drag_label: SharedString = title.to_owned().into();
                let drag_entries = Arc::new(vec![(folder, true)]);
                let handoff = crate::pane::DragHandoff::new();
                content = content.child(
                    div()
                        .id("title-proxy-icon")
                        .debug_selector(|| "title-proxy-icon".into())
                        .role(Role::Button)
                        .aria_label(format!("Drag {title} folder"))
                        .absolute()
                        .left(px(-4. * (1.0 - slide)))
                        .top_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .opacity(slide)
                        .cursor(CursorStyle::OpenHand)
                        // A press on the icon drags the folder, not the window.
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(proxy)
                        .on_drag(DraggedSelection { entries: drag_entries }, {
                            let handoff = handoff.clone();
                            move |_value, offset, window, cx| {
                                crate::pane::drag_combo(drag_icon.clone(), &drag_label, offset, &handoff, window, cx)
                            }
                        })
                        .external_drag_payload::<DraggedSelection>(move |selection, window, cx| {
                            crate::pane::promote_drag(selection, &handoff, window, cx)
                        }),
                );
            }
            content
        };
        let title_label = div()
            .id("title")
            .debug_selector(|| "band-drag".into())
            .role(Role::Heading)
            .aria_level(1)
            .aria_label(title.to_owned())
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(15.))
            .text_color(fg)
            // The band's empty area is the title's flex box. AppKit no longer
            // drags the titlebar (app_owns_titlebar_drag), so a press here moves
            // the window, and a double-click does what the system setting says.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, event: &gpui::MouseDownEvent, window, cx| {
                    let effects = crate::effects::effects(cx);
                    if event.click_count > 1 {
                        effects.titlebar_double_click(window);
                    } else {
                        effects.start_window_move(window);
                    }
                }),
            )
            .child(title_content);
        // Full: the selected segment's fill glides to the new mode (a spring) while the
        // buttons themselves stay unfilled; the slots are 32 px wide with a 2 px gap.
        let glide_views = cx.global::<Ui>().feedback.mode == crow_core::motion::Effective::Full;
        let space = self.pane().read(cx).space_active();
        let slot = match mode {
            _ if space => 4.0,
            ViewMode::Icons => 0.0,
            ViewMode::List => 1.0,
            ViewMode::Columns => 2.0,
            ViewMode::Gallery => 3.0,
        };
        let view_fill = glide_views.then(|| {
            div()
                .absolute()
                .top(px(2.))
                .w(px(32.))
                .h(px(26.))
                .rounded(px(6.))
                .bg(color(theme.role("surface-raised")))
                .debug_selector(|| "view-glide".into())
                .with_spring("view-glide", crate::motion_ui::glide(px(2.0 + slot * 34.0)), |el, x| el.left(x))
        });
        let views = div()
            .id("view-switcher")
            .role(Role::RadioGroup)
            .aria_label("View")
            .relative()
            .flex()
            .flex_none()
            .gap(px(2.))
            .p(px(2.))
            .rounded(px(8.))
            .bg(surface)
            .children(view_fill)
            .child(
                with_action_tooltip(
                    view_button("view-icons", "as Icons", Glyph::Grid, mode == ViewMode::Icons, !glide_views, &theme),
                    "View as Icons",
                    &ViewAsIcons,
                    KeyScope::Window,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.pane().update(cx, |p, cx| p.set_mode(ViewMode::Icons, cx));
                })),
            )
            .child(
                with_action_tooltip(
                    view_button(
                        "view-list",
                        "as List",
                        Glyph::List,
                        mode == ViewMode::List && !space,
                        !glide_views,
                        &theme,
                    ),
                    "View as List",
                    &ViewAsList,
                    KeyScope::Window,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.pane().update(cx, |p, cx| p.set_mode(ViewMode::List, cx));
                })),
            )
            .child(
                with_action_tooltip(
                    view_button(
                        "view-columns",
                        "as Columns",
                        Glyph::Columns,
                        mode == ViewMode::Columns,
                        !glide_views,
                        &theme,
                    ),
                    "View as Columns",
                    &ViewAsColumns,
                    KeyScope::Window,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.pane().update(cx, |p, cx| p.set_mode(ViewMode::Columns, cx));
                })),
            )
            .child(
                with_action_tooltip(
                    view_button(
                        "view-gallery",
                        "as Gallery",
                        Glyph::Gallery,
                        mode == ViewMode::Gallery,
                        !glide_views,
                        &theme,
                    ),
                    "View as Gallery",
                    &ViewAsGallery,
                    KeyScope::Window,
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.pane().update(cx, |p, cx| p.set_mode(ViewMode::Gallery, cx));
                })),
            )
            // A toolbar this narrow has no room for a fifth segment; ⌘5 and the palette still reach Space.
            .when(!no_space_segment, |views| {
                views.child(
                    with_action_tooltip(
                        view_button("view-space", "as Space", Glyph::Space, space, !glide_views, &theme),
                        "View as Space",
                        &ViewAsSpace,
                        KeyScope::Window,
                        cx,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pane().update(cx, |p, cx| p.show_space_here(cx));
                    })),
                )
            });

        // The folder menu's button, then what is pinned from it. A narrow window keeps the
        // button alone: its menu still reaches every pin.
        let folder_group = {
            let items = crow_core::toolbar::folder_group(&cx.global::<Ui>().settings.toolbar_pins);
            let items = if narrow { crow_core::toolbar::collapsed(&items) } else { items };
            // The group gives way before Search does in a very narrow toolbar; ⌃⌘M still opens the menu.
            let items = if width < px(420.) { Vec::new() } else { items };
            // Only pins need the menu state, and only a shown Paste pin reads the system
            // pasteboard (this runs every frame, scrolling included).
            let (has_folder, state) = {
                let pane = self.pane().read(cx);
                let has_folder = pane.folder().is_some();
                let pinned = |id: &str| {
                    items.iter().any(|item| matches!(item, crow_core::toolbar::ToolbarItem::Pinned(p) if *p == id))
                };
                let state = if has_folder
                    && items.iter().any(|item| matches!(item, crow_core::toolbar::ToolbarItem::Pinned(_)))
                {
                    pane.folder_menu_state(pinned("paste"), cx)
                } else {
                    Default::default()
                };
                (has_folder, state)
            };
            let pins = crate::context_menu::pinnable();
            let mut group = div().id("toolbar-folder-group").flex().flex_none().gap(px(2.));
            for item in items {
                group = match item {
                    crow_core::toolbar::ToolbarItem::FolderMenu => group.child(
                        nav_button(
                            "toolbar-folder-menu",
                            "Folder menu".to_owned(),
                            "Folder menu".to_owned(),
                            Glyph::More,
                            has_folder,
                            &ShowFolderMenu,
                            cx,
                        )
                        .on_click(
                            cx.listener(|this, _, window, cx| this.show_folder_menu(&ShowFolderMenu, window, cx)),
                        ),
                    ),
                    crow_core::toolbar::ToolbarItem::Pinned(id) => {
                        let Some(pin) = pins.iter().find(|pin| pin.id == id).copied() else { continue };
                        let label = crate::context_menu::title(crate::context_menu::command(pin.command));
                        // Share… acts on the selection, as Finder's toolbar button does; every
                        // other pin on the folder.
                        let enabled = has_folder
                            && if pin.command == palette::CommandId::Share {
                                self.pane().read(cx).selected_count(cx) > 0
                            } else {
                                crate::context_menu::enabled(pin.command, state)
                            };
                        group.child(
                            nav_button(
                                pin.selector,
                                label.to_owned(),
                                label.to_owned(),
                                pin.glyph,
                                enabled,
                                crate::context_menu::command(pin.command).action,
                                cx,
                            )
                            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                                if enabled {
                                    this.run_pinned(pin.command, click_anchor(event), window, cx);
                                }
                            }))
                            .on_mouse_down(
                                gpui::MouseButton::Right,
                                cx.listener(move |this, _, window, cx| this.open_pin_menu(pin.id, window, cx)),
                            ),
                        )
                    }
                };
            }
            group
        };

        let go_to = div()
            .id("toolbar-go-to")
            .debug_selector(|| "toolbar-go-to".into())
            .role(Role::Button)
            .aria_label("Go to, Command K")
            .aria_keyshortcuts("Command+K")
            .flex_none()
            .h(px(30.))
            .rounded(px(8.))
            .bg(surface)
            .flex()
            .items_center()
            .text_size(px(13.))
            .text_color(muted)
            .group("go-to")
            .border_1()
            .border_color(transparent_black())
            .hover(|style| style.border_color(color(theme.role("border"))))
            .on_click(|_, window, cx| window.dispatch_action(Box::new(ShowCommandPalette), cx))
            .when(narrow, |button| button.w(px(30.)).justify_center())
            .when(!narrow, |button| button.px(px(10.)).gap(px(6.)))
            .child(
                icons::glyph(Glyph::GoTo, 15., "fg-muted", &theme)
                    .id("go-to-icon")
                    .group_hover("go-to", move |style| style.text_color(fg)),
            )
            .when(!narrow, |button| {
                button.child(
                    div().id("go-to-label").group_hover("go-to", move |style| style.text_color(fg)).child("Go to"),
                )
            });
        let go_to = with_action_tooltip(go_to, "Go to folder or command", &ShowCommandPalette, KeyScope::Window, cx);

        let search_field = div()
            .id("toolbar-search")
            .debug_selector(|| "toolbar-search".into())
            .role(Role::Button)
            .aria_label(format!("Search {title}, Command F"))
            .aria_keyshortcuts("Command+F")
            .h(px(30.))
            .rounded(px(8.))
            .bg(surface)
            .flex()
            .items_center()
            .border_1()
            .border_color(transparent_black())
            .hover(|style| style.border_color(color(theme.role("border"))))
            .cursor(CursorStyle::IBeam)
            .on_click(|_, window, cx| window.dispatch_action(Box::new(ShowSearch), cx))
            .when(search_icon_only, |field| field.w(px(30.)).flex_none().justify_center())
            .child(icons::glyph(Glyph::Search, 14., "fg-muted", &theme))
            .when(!search_icon_only, |field| {
                field.w(px(240.)).min_w(px(160.)).flex_shrink(1.).pl(px(10.)).pr(px(6.)).gap(px(8.)).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(13.))
                        .text_color(muted)
                        .child(format!("Search {title}")),
                )
            });
        let search_field =
            with_action_tooltip(search_field, "Search names and contents", &ShowSearch, KeyScope::Window, cx);

        let band_mode = cx.global::<Ui>().feedback.mode;
        let band_look = self.search_motion.and_then(|(opening, started)| {
            crow_core::motion::progress(
                band_mode,
                started,
                crate::clock::now(),
                crow_core::motion::ms::SEARCH_BAND,
                crow_core::motion::ms::LOW_IN,
            )
            .map(|t| crow_core::motion::band_look(band_mode, opening, t))
        });
        let band_opening = self.search_motion.is_some_and(|(opening, _)| opening);
        let active_search = self.active_search(cx);
        let right_sidebar_hidden = !self.info.read(cx).visible();
        // Leave room for the sidebar affordances as well as the query and its controls.
        let search_width = width - px(102. * (1.0 - left_share)) - px(if right_sidebar_hidden { 32. } else { 0. });
        let compact_search = active_search.is_some() && search_width < px(570.);
        let band = active_search.as_ref().map(|search| {
            let look = band_look.filter(|_| band_opening && !compact_search);
            search.update(cx, |search, cx| search.render_band(look, compact_search, window, cx).into_any_element())
        });
        // Closing: the toolbar's own field starts as wide as the band was and narrows back.
        let closing = band_look.filter(|_| !band_opening);

        div()
            .id("toolbar")
            .debug_selector(|| "toolbar".into())
            .role(Role::Toolbar)
            .aria_label("Toolbar")
            .relative()
            .h(px(BAND_HEIGHT + if compact_search { 30. } else { 0. }))
            .flex_none()
            // With the sidebar hidden the traffic lights sit at the toolbar's left, and the
            // button that brings the sidebar back sits right after them.
            .pl(px({
                let base = if tight { 8. } else { 12. };
                base + (86. + 30. - base) * (1.0 - left_share)
            }))
            .when(left_share < 1.0, |bar| {
                bar.child(div().absolute().top(px(12.)).left(px(84.)).opacity(1.0 - left_share).child(
                    chrome::sidebar_toggle(
                        "show-left-sidebar",
                        "Show Left Sidebar",
                        icons::Glyph::SidebarRight,
                        &ToggleSidebar,
                        &theme,
                        cx,
                    ),
                ))
            })
            .pr(px(if tight { 8. } else { 12. }))
            .flex()
            .items_center()
            .gap(px(if tight { 4. } else { 10. }))
            .border_b_1()
            .border_color(crate::style::hairline(&theme))
            .child(nav.when(compact_search, |nav| nav.self_start().mt(px(11.))))
            .children(band)
            .when(active_search.is_none(), |bar| {
                let search_field = match closing {
                    Some(look) if look.widen > 0.0 && !search_icon_only => {
                        // Narrowing back: the field keeps its 240 px basis and gives up a
                        // share of the free space (see Search::render_band).
                        let mut field = search_field.flex_basis(px(240.));
                        field.style().flex_grow = Some(look.widen);
                        field
                    }
                    _ => search_field,
                };
                let fade = closing.map_or(1.0, |look| look.fade);
                // The title gives back exactly the share the field takes (shares sum to 1).
                let title_label = match closing {
                    Some(look) if look.widen > 0.0 && !search_icon_only => {
                        let mut title_label = title_label;
                        title_label.style().flex_grow = Some(1.0 - look.widen);
                        title_label
                    }
                    _ => title_label,
                };
                bar.child(title_label.when(fade < 1.0, |el| el.opacity(fade)))
                    .child(views.when(fade < 1.0, |el| el.opacity(fade)))
                    .child(folder_group.when(fade < 1.0, |el| el.opacity(fade)))
                    .child(go_to.when(fade < 1.0, |el| el.opacity(fade)))
                    .child(search_field)
                    .child({
                        let label =
                            if self.tabs.active().other().is_some() { "Keep Focused Pane" } else { "Split View" };
                        nav_button(
                            "split-view",
                            label.into(),
                            label.into(),
                            Glyph::Split,
                            true,
                            &crate::actions::ToggleSplit,
                            cx,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_split(&crate::actions::ToggleSplit, window, cx)
                        }))
                    })
            })
            .when(right_sidebar_hidden, |bar| {
                bar.child(div().when(compact_search, |button| button.self_start().mt(px(11.))).child(
                    chrome::sidebar_toggle(
                        "show-right-sidebar",
                        "Show Right Sidebar",
                        icons::Glyph::SidebarLeft,
                        &TogglePreview,
                        &theme,
                        cx,
                    ),
                ))
            })
    }

    fn tab_name(&self, panes: &Panes<Entity<Pane>>, cx: &App) -> String {
        let mut names = panes.iter().map(|pane| self.location_name(pane.read(cx).location(), cx));
        let left = names.next().expect("nonempty tab");
        if let Some(right) = names.next() { format!("{left}  |  {right}") } else { left }
    }

    /// Notice tabs that opened or closed since the last draw and start their motion.
    fn track_tabs(&mut self, mode: crow_core::motion::Effective, now: std::time::Instant, cx: &mut Context<Self>) {
        let tabs: Vec<(crow_core::TabId, String)> =
            self.tabs.iter().map(|(id, panes)| (id, self.tab_name(panes, cx))).collect();
        if mode != crow_core::motion::Effective::Off && !self.last_tabs.is_empty() {
            let before: Vec<_> = self.last_tabs.iter().map(|(id, _)| *id).collect();
            let now_ids: Vec<_> = tabs.iter().map(|(id, _)| *id).collect();
            let changes = crow_core::tab_changes(&before, &now_ids);
            for id in changes.opened {
                self.tab_motions.push(TabMotion { id, opening: true, started: now, index: 0, name: String::new() });
            }
            for (index, id) in changes.closed {
                let name = self.last_tabs[index].1.clone();
                self.tab_motions.retain(|motion| motion.id != id);
                self.tab_motions.push(TabMotion { id, opening: false, started: now, index, name });
            }
        }
        self.tab_motions.retain(|motion| {
            crow_core::motion::progress(
                mode,
                motion.started,
                now,
                crow_core::motion::ms::TAB,
                crow_core::motion::ms::LOW_IN,
            )
            .is_some()
        });
        self.last_tabs = tabs;
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.global::<Ui>().theme.clone();
        let active = self.tabs.active_index();
        let count = self.tabs.len();
        let mode = cx.global::<Ui>().feedback.mode;
        let now = crate::clock::now();
        let progress = |motion: &TabMotion| {
            crow_core::motion::progress(
                mode,
                motion.started,
                now,
                crow_core::motion::ms::TAB,
                crow_core::motion::ms::LOW_IN,
            )
        };
        let moving = self.tab_motions.iter().any(|motion| progress(motion).is_some());
        // Full: the active tab's fill glides between equal slots (a spring). While tabs
        // grow or shrink the slots are not equal, so each tab fills itself then.
        let glide = mode == crow_core::motion::Effective::Full && !moving && count > 1;
        let fill = glide.then(|| {
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .w(gpui::relative(1.0 / count as f32))
                .bg(color(theme.role("bg")))
                .debug_selector(|| "tab-glide".into())
                .with_spring(("tab-glide", count), crate::motion_ui::glide(active as f32 / count as f32), |el, x| {
                    el.left(gpui::relative(x))
                })
        });
        let tab_bar_item =
            |i: usize, name: String, parent: Option<String>, selected: bool, grow: f32, fade: f32, live: bool| {
                let label = parent.map_or_else(|| name.clone(), |parent| format!("{name}, in {parent}"));
                let tab = div()
                    .id(("tab", i))
                    .debug_selector(move || if live { format!("tab-{i}") } else { "tab-ghost".into() })
                    .role(Role::Tab)
                    .aria_label(label.clone())
                    .aria_selected(selected)
                    // A closing tab's ghost uses a sentinel index (`usize::MAX - n`) and is not a
                    // member of the set; adding to it overflowed (debug panic, fuzz seed 1795532296032745000).
                    .when(live, |tab| tab.aria_position_in_set(i + 1).aria_size_of_set(count))
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.))
                    .border_r_1()
                    .border_color(crate::style::hairline(&theme))
                    .text_color(color(if selected { theme.role("fg") } else { theme.role("fg-muted") }))
                    .when(selected && !glide, |tab| tab.bg(color(theme.role("bg"))));
                let mut tab = tab.when(fade < 1.0, |tab| tab.opacity(fade));
                if grow != 1.0 {
                    tab.style().flex_grow = Some(grow);
                }
                tab.when(live, |tab| {
                    chrome::with_tooltip(tab, label, None).on_click(cx.listener(move |this, _, window, cx| {
                        if i == this.tabs.active_index() {
                            return;
                        }
                        if this.search.is_some() {
                            this.close_search(window, cx);
                        }
                        this.close_tip(cx);
                        this.tabs.activate(i);
                        this.sync_tab_activity(cx);
                        this.announce_active_scope(cx);
                        this.focus_center(window, cx);
                        cx.notify();
                    }))
                })
                .child(name)
                .into_any_element()
            };
        let mut items: Vec<gpui::AnyElement> = Vec::new();
        let mut ghosts: Vec<&TabMotion> = self
            .tab_motions
            .iter()
            .filter(|motion| {
                !motion.opening && mode == crow_core::motion::Effective::Full && progress(motion).is_some()
            })
            .collect();
        ghosts.sort_by_key(|motion| motion.index);
        for (ix, (id, pane)) in self.tabs.iter().enumerate() {
            let location = pane.focused().read(cx).location();
            let name = self.tab_name(pane, cx);
            let parent = match location {
                Location::Folder(path) if pane.other().is_none() => {
                    path.parent().map(|parent| crate::style::display_path(parent, &cx.global::<Ui>().home))
                }
                _ => None,
            };
            while let Some(ghost) = ghosts.first().filter(|ghost| ghost.index <= ix) {
                let left = 1.0 - progress(ghost).unwrap_or(1.0);
                items.push(tab_bar_item(usize::MAX - ghost.index, ghost.name.clone(), None, false, left, left, false));
                ghosts.remove(0);
            }
            let opening = self.tab_motions.iter().find(|motion| motion.id == id && motion.opening);
            let (grow, fade) = match opening.and_then(progress) {
                Some(t) if mode == crow_core::motion::Effective::Full => (t, t),
                Some(t) => (1.0, t),
                None => (1.0, 1.0),
            };
            items.push(tab_bar_item(ix, name, parent, ix == active, grow, fade, true));
        }
        for ghost in ghosts {
            let left = 1.0 - progress(ghost).unwrap_or(1.0);
            items.push(tab_bar_item(usize::MAX - ghost.index, ghost.name.clone(), None, false, left, left, false));
        }
        div()
            .id("tabs")
            .role(Role::TabList)
            .aria_label("Tabs")
            .h(px(30.))
            .flex_none()
            .relative()
            .flex()
            .border_b_1()
            .border_color(crate::style::hairline(&theme))
            .bg(color(theme.role("bg-inset")))
            .children(fill)
            .children(items)
    }

    /// List view's right-hand column (column view shows it as its last column).
    fn render_preview(&self, activity: Option<gpui::AnyElement>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.global::<Ui>().theme.clone();
        let (entry, preview) = {
            let pane = self.pane().read(cx);
            (pane.cursor_entry(cx), pane.preview(cx).cloned())
        };
        self.render_preview_pane(entry.as_ref(), preview.as_ref(), activity, &theme, cx)
    }

    /// The 300 px column chrome, shared by the pane and search: a tab strip and
    /// either the preview or the Info tab's fields.
    fn render_preview_pane(
        &self,
        entry: Option<&Entry>,
        preview: Option<&crate::preview::Preview>,
        activity: Option<gpui::AnyElement>,
        theme: &crow_theme::Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let tab = self.info.read(cx).tab();
        let folder_size = entry.and_then(|entry| {
            if !entry.is_dir {
                return None;
            }
            crate::folder_sizes::visible_size(&entry.path, cx).map(Into::into)
        });
        let cloud = entry.and_then(|entry| {
            cx.try_global::<crate::cloud_status::CloudStatusService>()
                .and_then(|service| service.0.read(cx).status(&entry.path))
        });
        let source = match &self.search {
            Some(search) => search.read(cx).icon_source(cx),
            None => self.pane().read(cx).icon_source(cx),
        };
        let resolver = crate::icon_packs::Resolver::for_source(cx, &source);
        let label = match tab {
            InfoTab::Preview => {
                entry.map_or_else(|| "Preview".to_owned(), |e| preview::spoken(e, preview, folder_size, cloud))
            }
            InfoTab::Info => self.info.read(cx).label(cx),
            InfoTab::Activity => "Activity".into(),
            InfoTab::GitDiff => "Git Diff".into(),
        };
        let body = match tab {
            InfoTab::Preview => match entry {
                Some(entry) => crate::motion_ui::fade_when_loaded(
                    preview::contents(entry, preview, theme, folder_size, cloud, &resolver),
                    preview.is_some_and(|p| p.image.is_some() || p.content.is_some()),
                    &entry.path,
                    cx.global::<Ui>().feedback.mode,
                ),
                None => div().into_any_element(),
            },
            InfoTab::Info => self.info.clone().into_any_element(),
            InfoTab::Activity => activity.unwrap_or_else(|| div().into_any_element()),
            InfoTab::GitDiff => InfoPane::git_diff_body(&self.info, theme, cx),
        };
        div()
            .id("preview")
            .debug_selector(|| "preview".into())
            .role(Role::Group)
            .aria_label(label)
            .w(self.side_panes.right_width())
            .relative()
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(crate::style::hairline(theme))
            .child(info_pane::tab_strip(&self.info, theme, cx))
            .child(side_panes::splitter(side_panes::Side::Right, self.info.read(cx).splitter_focus(), theme))
            .child(info_pane::tab_body(
                &self.info,
                body,
                (tab == InfoTab::Activity).then_some(&self.activity_rows.scroll),
                cx,
            ))
    }

    /// Which element owns the keys, for the bar's hints.
    fn bar_focus(&self, window: &Window, pane: &Pane, cx: &App) -> BarFocus {
        let overlay = self.sheet.is_some() || self.picker.is_some() || self.palette.is_some();
        if overlay || pane.is_renaming() {
            return BarFocus::Overlay;
        }
        if self.path_edit.is_some() {
            return BarFocus::PathEdit;
        }
        if let Some(search) = self.active_search(cx) {
            return if search.read(cx).input_focused(window, cx) {
                BarFocus::SearchField
            } else {
                BarFocus::SearchResults
            };
        }
        if self.sidebar.read(cx).focus_handle(cx).is_focused(window) {
            return BarFocus::Sidebar;
        }
        if pane.is_filtering() {
            return match pane.filter_focus(cx) {
                Some(focus) if focus.is_focused(window) => BarFocus::FilterField,
                _ => BarFocus::ListFiltered,
            };
        }
        BarFocus::List
    }

    /// Everything the bottom bar shows this frame. Rendering reads only this.
    fn bar_state(&self, window: &Window, cx: &App) -> BarState {
        let ui = cx.global::<Ui>();
        let pane = self.pane().read(cx);
        let ops = cx.global::<Operations>();

        // Errors never lose to hints: the token shows beside whatever else is primary.
        let error = if let Some((text, file)) = crate::ui::config_error_file(cx) {
            Some(BarError { text, file: Some(file) })
        } else if let Some(text) = pane.error(cx) {
            Some(BarError { text, file: None })
        } else {
            ops.message
                .as_ref()
                .filter(|(_, is_error)| *is_error)
                .map(|(message, _)| BarError { text: message.clone(), file: None })
        };
        // A click on the pill hides that error until a different one shows.
        let error = error.filter(|error| ops.dismissed_error.as_ref() != Some(&error.text));
        // A pane's load error names its folder; a newline there reaches GPUI's shaping.
        let error = error.map(|error| BarError {
            text: crate::style::display_text(&error.text).into_owned().into(),
            file: error.file,
        });
        let focus = self.bar_focus(window, pane, cx);
        // A typing run is the list's own state; the bar shows it only while the list owns the keys.
        let type_select = (focus == BarFocus::List).then(|| pane.type_select_prefix(cx)).flatten().map(Into::into);

        let sidebar_focused = focus == BarFocus::Sidebar;
        let active_search = self.active_search(cx);
        let count = if let Some(search) = &active_search {
            let search = search.read(cx);
            search_count(search.result_count(), search.selected_count(), search.is_searching(), !search.has_query(cx))
        } else if sidebar_focused {
            self.sidebar
                .read(cx)
                .cursor_group(cx)
                .map_or_else(|| bar_pane_count(pane, cx), |(group, rows)| sidebar_count(&group, rows))
        } else {
            bar_pane_count(pane, cx)
        };

        // Q8: search mode shows the selected result's path; otherwise the cursor's.
        let (virtual_path, virtual_icon) = active_search
            .as_ref()
            .and_then(|search| {
                let search = search.read(cx);
                (search.is_destination() && search.selected_entry().is_none()).then(|| {
                    let icon = if search.is_recents() { Glyph::Clock } else { Glyph::Search };
                    (SharedString::from(search.title().to_owned()), icon)
                })
            })
            .or_else(|| {
                (pane.in_trash() && pane.cursor_entry(cx).is_none())
                    .then(|| (SharedString::from(crow_core::Place::Trash.title()), Glyph::Trash))
            })
            .unzip();
        let (target, last_is_dir) =
            if virtual_path.is_some() { (PathBuf::new(), false) } else { self.bar_target(pane, cx) };
        let parts: Vec<(String, std::path::PathBuf)> = crate::style::display_components(&target)
            .iter()
            .map(|(name, path)| (crate::style::display_text(name).into_owned(), path.clone()))
            .collect();
        let spoken = parts.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>().join(", ");
        let path = BarPath { parts, last_is_dir, spoken, hidden: None };

        let primary = if let Some(hint) = pane.pending_hint() {
            Primary::Pending(hint)
        } else if let Some(running) = ops.running() {
            Primary::Running(RunningView::new(&running))
        } else if let Some((message, false)) = &ops.message {
            Primary::Message(message.clone())
        } else {
            let scope = match focus {
                BarFocus::List => {
                    if pane.mode() == ViewMode::Columns {
                        KeyScope::Columns
                    } else {
                        KeyScope::List
                    }
                }
                BarFocus::ListFiltered => {
                    if pane.mode() == ViewMode::Columns {
                        KeyScope::ColumnsFiltered
                    } else {
                        KeyScope::ListFiltered
                    }
                }
                BarFocus::FilterField => KeyScope::Filter,
                BarFocus::PathEdit => KeyScope::PathBar,
                BarFocus::Sidebar => KeyScope::Sidebar,
                BarFocus::SearchResults => KeyScope::SearchResults,
                BarFocus::SearchField => KeyScope::Search,
                BarFocus::Overlay => KeyScope::Window,
            };
            let sidebar_kind = if sidebar_focused { self.sidebar.read(cx).cursor_kind(cx) } else { None };
            // Hints never show beside an error token; pending, progress and messages outrank them.
            let hints = if error.is_none() { bottom_bar::hints(focus, scope, sidebar_kind, cx) } else { Vec::new() };
            Primary::Hints(hints)
        };

        let (progress_done, progress_id) = ops.progress_done.map_or((None, 0), |(fraction, id)| (Some(fraction), id));
        let mut state = BarState {
            primary,
            type_select,
            error,
            count,
            path,
            virtual_path,
            virtual_icon,
            path_bar: ui.settings.path_bar,
            editing: self.path_edit.as_ref().map(|edit| edit.input.clone()),
            transient_max: None,
            pill_width: px(0.),
            field_width: px(0.),
            message_id: ops.message_generation,
            progress_done,
            progress_id,
            sizing: cx
                .try_global::<crate::folder_sizes::SizeService>()
                .and_then(|service| service.0.read(cx).sizing())
                .filter(|_| ui.settings.folder_sizes == crow_core::FolderSizesMode::Visible),
            sizing_paused: cx
                .try_global::<crate::folder_sizes::SizeService>()
                .is_some_and(|service| service.0.read(cx).sizing_paused()),
            downloading: crate::cloud_commands::downloading(cx),
            scan: self.pane().read(cx).space_scan_activity(),
            connecting: self.connecting_label(),
            status: None,
            status_spoken: None,
        };
        if !ops.has_pending()
            && ops.message.is_none()
            && self.path_edit.is_none()
            && self.palette.is_none()
            && self.sheet.is_none()
            && self.picker.is_none()
        {
            let surface = self.active_search(cx).map_or_else(
                || self.pane().read(cx).current_plugin_surface(cx),
                |search| search.read(cx).plugin_surface(),
            );
            if let Some((text, title)) = crate::plugins::status_item(cx, surface)
                && !text.is_empty()
            {
                state.status_spoken = Some(format!("{title}: {text}").into());
                state.status = Some(text.into());
            }
        }
        // Narrow windows lose hints from the right and fold the path's middle (I7).
        let left = self.side_panes.left_width() * self.left_share(cx);
        bottom_bar::fit_to_window(&mut state, window, left);
        state
    }

    /// The path the bar shows and whether its last segment is a folder: the
    /// selected search result, else the cursor entry, else the folder. ⌘L edits
    /// this path, so entering edit mode never changes what the bar says.
    fn bar_target(&self, pane: &Pane, cx: &App) -> (PathBuf, bool) {
        if let Some(entry) = self.active_search(cx).as_ref().and_then(|search| search.read(cx).selected_entry()) {
            return entry;
        }
        pane.cursor_entry(cx).map_or_else(|| (pane.current_dir(cx), true), |entry| (entry.path, entry.is_dir))
    }

    fn render_bottom_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let state = self.bar_state(window, cx);
        let drop_hover = self
            .drop_hover
            .as_ref()
            .filter(|hit| hit.surface == DropSurface::PathBar)
            .and_then(|hit| hit.path().cloned());
        let this = cx.entity().downgrade();
        let path_menu: bottom_bar::PathMenu = std::rc::Rc::new(move |path, is_dir, window, cx| {
            this.update(cx, |this, cx| this.open_path_menu(path, is_dir, window, cx)).ok();
        });
        bottom_bar::render(
            state,
            self.pane().clone(),
            path_menu,
            self.path_hovered,
            &self.path_hits,
            drop_hover.as_deref(),
            cx,
        )
    }

    /// A right-click on a path-bar segment: the menu for the folder (or file) it names.
    fn open_path_menu(&mut self, target: PathBuf, is_dir: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() || self.path_edit.is_some() {
            return;
        }
        let shown = is_dir && self.pane().read(cx).folder().is_some_and(|dir| dir == target);
        let slots = crate::context_menu::path_slots(is_dir, shown);
        let can_paste = !operations::pasteboard_paths(cx).0.is_empty();
        let entries = crate::context_menu::path_entries(slots, shown, can_paste, cx);
        let (sender, receiver) = futures::channel::oneshot::channel();
        // Off the main thread (tests) the recorder answers at once; in the app the
        // native menu calls back when it closes.
        if !crate::effects::effects(cx).show_context_menu(
            window,
            entries,
            Box::new(move |chosen| {
                sender.send(chosen).ok();
            }),
        ) {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            let chosen = receiver.await.ok().flatten();
            this.update_in(cx, |this, window, cx| {
                this.path_menu_closed(target, is_dir, slots, chosen, window, cx);
            })
            .ok();
        })
        .detach();
    }

    /// The path menu closed with the line at `chosen` picked, or none.
    fn path_menu_closed(
        &mut self,
        target: PathBuf,
        is_dir: bool,
        slots: &'static [crate::context_menu::TitledSlot],
        chosen: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((id, _)) = chosen.and_then(|ix| slots.get(ix).copied().flatten()) else { return };
        match id {
            palette::CommandId::Open => {
                self.focus_center(window, cx);
                self.pane().update(cx, |pane, cx| {
                    if !is_dir {
                        pane.open_file(target, cx);
                    } else if pane.current_dir(cx) != target {
                        pane.navigate(target, cx);
                    }
                });
            }
            palette::CommandId::NewTab => self.open_tab_at(target, window, cx),
            palette::CommandId::CopyPath | palette::CommandId::ShowInFinder | palette::CommandId::OpenTerminal => {
                self.run_on_path(id, target, is_dir, cx);
            }
            palette::CommandId::ShowSpaceUsed => {
                self.focus_center(window, cx);
                self.pane().update(cx, |pane, cx| pane.show_space(target, cx));
            }
            palette::CommandId::AddToSidebar => {
                self.sidebar.update(cx, |sidebar, cx| sidebar.add_to_first_group(target, cx))
            }
            // These act on the folder shown, which only that segment offers.
            palette::CommandId::NewFolder | palette::CommandId::NewFile | palette::CommandId::Paste => {
                self.focus_center(window, cx);
                window.dispatch_action(crate::context_menu::command(id).action.boxed_clone(), cx);
            }
            _ => {}
        }
    }

    /// Copy Path, Show in Finder and Open Terminal on one given item; false for
    /// any other command.
    fn run_on_path(&mut self, id: palette::CommandId, target: PathBuf, is_dir: bool, cx: &mut Context<Self>) -> bool {
        match id {
            palette::CommandId::CopyPath => {
                crate::effects::write_text(target.to_string_lossy().into_owned(), cx);
                operations::message("Copied path", false, cx);
                cx.notify();
            }
            palette::CommandId::ShowInFinder => {
                let effects = crate::effects::effects(cx);
                if is_dir {
                    effects.open_folder_in_finder(&target);
                } else {
                    effects.reveal_in_finder(&[target]);
                }
            }
            palette::CommandId::OpenTerminal => self.pane().update(cx, |pane, cx| pane.open_terminal_in(target, cx)),
            _ => return false,
        }
        true
    }

    /// A folder-menu line or pin: every command acts on the folder that "New items
    /// go in" names (the shown folder, or the selected one), never on the selection.
    fn run_folder_command(&mut self, id: palette::CommandId, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.pane().read(cx).target_folder(cx);
        if !self.run_on_path(id, target, true, cx) {
            // New Folder, New File and Paste pick the same folder themselves.
            self.focus_center(window, cx);
            window.dispatch_action(crate::context_menu::command(id).action.boxed_clone(), cx);
        }
    }

    /// ⌃⌘M or the toolbar's menu button: the shown folder's whole menu, with its pins.
    fn show_folder_menu(&mut self, _: &ShowFolderMenu, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() || self.path_edit.is_some() || self.pane().read(cx).folder().is_none() {
            return;
        }
        let state = self.pane().read(cx).folder_menu_state(true, cx);
        let pins = cx.global::<Ui>().settings.toolbar_pins.clone();
        let entries = crate::context_menu::toolbar_entries(state, &pins, cx);
        self.open_native_menu(entries, window, cx, |this, chosen, window, cx| {
            this.folder_menu_closed(chosen, window, cx)
        });
    }

    /// Show `entries` and call `closed` with the choice, or none when it was dismissed.
    fn open_native_menu(
        &mut self,
        entries: Vec<crow_macos::ContextMenuEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
        closed: impl FnOnce(&mut Self, Option<usize>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let (sender, receiver) = futures::channel::oneshot::channel();
        // Off the main thread (tests) the recorder answers at once; in the app the
        // native menu calls back when it closes.
        if !crate::effects::effects(cx).show_context_menu(
            window,
            entries,
            Box::new(move |chosen| {
                sender.send(chosen).ok();
            }),
        ) {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            let chosen = receiver.await.ok().flatten();
            this.update_in(cx, |this, window, cx| closed(this, chosen, window, cx)).ok();
        })
        .detach();
    }

    fn folder_menu_closed(&mut self, chosen: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(chosen) = chosen else { return };
        let slots = crate::context_menu::slots(crate::context_menu::MenuKind::Folder);
        if let Some((entry, line)) = crow_macos::submenu_choice(chosen) {
            // The submenu follows the slots and one separator.
            if entry == slots.len() + 1
                && let Some(pin) = crate::context_menu::pinnable().get(line)
            {
                self.toggle_toolbar_pin(pin.id, cx);
            }
            return;
        }
        if let Some(id) = slots.get(chosen).copied().flatten() {
            self.run_folder_command(id, window, cx);
        }
    }

    /// Pin the folder-menu command `id` to the toolbar, or unpin it.
    fn toggle_toolbar_pin(&mut self, id: &str, cx: &mut Context<Self>) {
        let pins = crow_core::toolbar::toggled(&cx.global::<Ui>().settings.toolbar_pins, id);
        crate::ui::set_setting(crate::ui::SettingChange::ToolbarPins(pins), cx);
        cx.notify();
    }

    /// A pinned button: Share… shares the selection, its popover at the button; the rest
    /// act on the folder.
    fn run_pinned(
        &mut self,
        command: palette::CommandId,
        anchor: gpui::Bounds<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if command == palette::CommandId::Share {
            self.pane().update(cx, |pane, cx| pane.share_at(Some(anchor), window, cx));
        } else {
            self.run_folder_command(command, window, cx);
        }
    }

    /// Right-click on a pinned toolbar button: the one line, Unpin.
    fn open_pin_menu(&mut self, id: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let entries = vec![crow_macos::ContextMenuEntry::Item {
            title: "Unpin from Toolbar".to_owned(),
            shortcut: None,
            enabled: true,
            checked: false,
        }];
        self.open_native_menu(entries, window, cx, move |this, chosen, _, cx| {
            if chosen == Some(0) {
                this.toggle_toolbar_pin(id, cx);
            }
        });
    }

    // ----- external drag routing and spring-loaded folders -----

    fn path_hit_at(&self, pointer: gpui::Point<gpui::Pixels>) -> Option<DropHit> {
        if self.path_edit.is_some() {
            return None;
        }
        self.path_hits
            .borrow()
            .iter()
            .find(|hit| hit.bounds.contains(&pointer))
            .filter(|hit| hit.is_dir)
            .map(|hit| DropHit::folder(hit.path.clone(), 0, true).on(DropSurface::PathBar))
    }

    /// The deepest eligible destination under `pointer`. A modal blocks every
    /// target; the path bar and sidebar own their own surfaces.
    fn drop_hit_at<'a>(
        &self,
        pointer: gpui::Point<gpui::Pixels>,
        mut paths: impl Iterator<Item = &'a Path>,
        cx: &App,
    ) -> Option<DropHit> {
        if self.sheet.is_some()
            || self.palette.is_some()
            || self.picker.is_some()
            || self.git_review.is_some()
            || self.column_picker.is_some()
            || self.tag_picker.is_some()
            || self.app_chooser.is_some()
            || self.tag_editor.is_some()
            || self.connect_sheet.is_some()
        {
            return None;
        }
        if self.back_bounds.get().is_some_and(|bounds| bounds.contains(&pointer)) {
            return Some(DropHit::back(self.drag.can_spring_back()));
        }
        if let Some(hit) = self.shelf_hit_at(pointer, cx) {
            return Some(hit);
        }
        let hit = self
            .sidebar
            .read(cx)
            .drop_hit(pointer, cx)
            .map(|hit| hit.on(DropSurface::Sidebar))
            .or_else(|| self.path_hit_at(pointer));
        if let Some(hit) = hit {
            let acts = match &hit.location {
                DropLocation::Folder(path) => operations::drop_would_act(paths, path),
                DropLocation::Trash => paths.any(crate::trash::outside_trash(cx)),
                _ => true,
            };
            return acts.then_some(hit);
        }
        if let Some(search) = self.active_search(cx) {
            let hit = search.read(cx).drop_hit(pointer, cx)?;
            return hit
                .path()
                .is_some_and(|path| operations::drop_would_act(paths, path))
                .then(|| hit.on(DropSurface::Search));
        }
        self.browser_at(pointer, cx).read(cx).drop_hit_for(pointer, paths, cx)
    }

    fn active_tab_id(&self) -> Option<crow_core::TabId> {
        self.tabs.iter().nth(self.tabs.active_index()).map(|(id, _)| id)
    }

    fn drag_owner_is_current(&self) -> bool {
        self.drag.active().is_none() || self.drag_tab == self.active_tab_id()
    }

    fn drag_now(&self, cx: &App) -> u64 {
        let now = cx.background_executor().now();
        let started = self.drag_epoch.unwrap_or(now);
        now.saturating_duration_since(started).as_millis() as u64
    }

    /// One sample of the pointer during a drag: resolve a target, arm its timer,
    /// and finish a session whose drag ended without a drop callback.
    fn drag_pointer_moved(&mut self, position: gpui::Point<gpui::Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if self.drop_pending {
            return;
        }
        if !cx.has_active_drag() {
            self.end_drag_session(window, cx);
            return;
        }
        if !self.drag_owner_is_current() {
            self.end_drag_session(window, cx);
            return;
        }
        // Sidebar favorite reordering has its own model; only file drags spring.
        let file_drag =
            cx.active_drag_value::<ExternalPaths>().is_some() || cx.active_drag_value::<DraggedSelection>().is_some();
        if !file_drag {
            self.end_drag_session(window, cx);
            return;
        }
        if self.sheet.is_some() || self.palette.is_some() {
            return;
        }
        let browser = self.browser_at(position, cx).clone();
        if self.drag_pane.as_ref().is_some_and(|owner| owner != &browser) {
            self.end_drag_session(window, cx);
        }
        let now = cx.background_executor().now();
        let id = match self.drag.active() {
            Some(id) => id,
            None => {
                self.drag_epoch = Some(now);
                self.drag_devices = DragDevices::default();
                self.drag_tab = self.active_tab_id();
                self.drag_pane = Some(browser.clone());
                let pane = browser.read(cx);
                let origin = pane.focused_path(cx);
                let back = pane.back_folders();
                self.drag.begin(origin, back)
            }
        };
        let elapsed = self.drag_now(cx);
        let hit = self.drop_hit_at(position, crate::drag_drop::active_paths(cx), cx);
        let target = hit.as_ref().and_then(DropHit::spring_target);
        let cursor_changed = self.show_drop_operation(id, hit.as_ref(), window, cx);
        let hover_changed = self.drop_hover != hit;
        let timer_before = self.drag_timer_token;
        self.set_drop_hover(hit, cx);
        let pointer = (f32::from(position.x), f32::from(position.y));
        match self.drag.observe(id, pointer, target, elapsed) {
            Some(token) if self.drag_timer_token != Some(token) => {
                self.spawn_spring_timer(id, token, window, cx);
            }
            None => {
                self.drag_timer_token = None;
                self.clear_spring_cue(cx);
            }
            Some(_) => {}
        }
        if hover_changed || timer_before != self.drag_timer_token || cursor_changed {
            cx.notify();
        }
    }

    /// Tell the native drag cursor what a drop on `hit` would do, like Finder: a
    /// copy across volumes, a move within one, a copy with Option. Devices are
    /// read in the background once per path and drag; until they are known the
    /// platform keeps its own choice for this update.
    fn show_drop_operation(
        &mut self,
        session: crow_core::drag::DragId,
        hit: Option<&DropHit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(sources) = cx.active_drag_value::<ExternalPaths>() else { return false };
        let devices = &mut self.drag_devices;
        if hit.is_some_and(|hit| hit.location == DropLocation::Trash) {
            let operation = crate::trash::accepts_drag(window, cx).then_some(gpui::DragOperation::Move);
            window.set_file_drop_operation(operation);
            return std::mem::replace(&mut devices.shown_operation, operation) != operation;
        }
        let Some(target) = hit.and_then(DropHit::path).cloned() else {
            window.set_file_drop_operation(None);
            return devices.shown_operation.take().is_some();
        };
        if devices.sources.is_none() && !devices.reading_sources {
            devices.reading_sources = true;
            let sources = sources.paths().to_vec();
            let task = cx.background_spawn(async move {
                sources.iter().filter_map(|path| operations::volume_of(path, false)).collect::<Vec<_>>()
            });
            cx.spawn(async move |this, cx| {
                let read = task.await;
                this.update(cx, |this, _| {
                    if this.drag.active() == Some(session) {
                        this.drag_devices.sources = Some(read);
                    }
                })
                .ok();
            })
            .detach();
        }
        if !devices.targets.contains_key(&target) && devices.reading.insert(target.clone()) {
            let path = target.clone();
            let task = cx.background_spawn(async move { operations::volume_of(&path, true) });
            let path = target.clone();
            cx.spawn(async move |this, cx| {
                let read = task.await;
                this.update(cx, |this, _| {
                    if this.drag.active() == Some(session) {
                        this.drag_devices.reading.remove(&path);
                        this.drag_devices.targets.insert(path, read);
                    }
                })
                .ok();
            })
            .detach();
        }
        let volume = devices.targets.get(&target).and_then(|device| *device);
        let allowed = window.file_drop_operations();
        let options = operations::DropOptions {
            copy: window.modifiers().alt,
            allow_move: allowed.move_,
            allow_copy: allowed.copy,
        };
        let operation =
            devices.sources.as_ref().filter(|sources| !sources.is_empty()).zip(volume).and_then(|(sources, target)| {
                operations::drop_operation(options, sources.iter().all(|source| *source == target))
            });
        window.set_file_drop_operation(operation);
        std::mem::replace(&mut devices.shown_operation, operation) != operation
    }

    /// Remember the hovered destination; the search list draws its own outline
    /// from it, the window draws Back's and the path bar's.
    fn set_drop_hover(&mut self, hit: Option<DropHit>, cx: &mut Context<Self>) {
        if self.drop_hover == hit {
            return;
        }
        let search_path =
            hit.as_ref().filter(|hit| hit.surface == DropSurface::Search).and_then(|hit| hit.path().cloned());
        if let Some(search) = self.active_search(cx) {
            search.update(cx, |search, cx| search.set_drop_hover(search_path, cx));
        }
        self.drop_hover = hit;
    }

    fn clear_spring_cue(&mut self, cx: &mut Context<Self>) {
        if cx.try_global::<SpringCue>().is_some_and(|cue| cue.target.is_some()) {
            cx.set_global(SpringCue::default());
        }
    }

    /// One step of the armed target's blink. False once the timer is stale.
    fn step_spring_cue(
        &mut self,
        session: crow_core::drag::DragId,
        token: u64,
        opacity: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.drop_pending || self.drag.active() != Some(session) || self.drag_timer_token != Some(token) {
            return false;
        }
        let Some(target) = self.drop_hover.as_ref().map(|hit| hit.location.clone()) else { return false };
        cx.set_global(SpringCue { target: Some(target), opacity });
        window.refresh();
        true
    }

    fn spawn_spring_timer(
        &mut self,
        session: crow_core::drag::DragId,
        token: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drag_timer_token = Some(token);
        self.clear_spring_cue(cx);
        let delay = crow_core::drag::SPRING_DELAY_MS;
        let cue = crow_core::motion::spring_cue(cx.global::<Ui>().feedback.mode, delay);
        cx.spawn_in(window, async move |this, cx| {
            let mut waited = 0;
            for (at, opacity) in cue {
                cx.background_executor().timer(Duration::from_millis(at - waited)).await;
                waited = at;
                let live = this
                    .update_in(cx, |this, window, cx| this.step_spring_cue(session, token, opacity, window, cx))
                    .unwrap_or(false);
                if !live {
                    return;
                }
            }
            cx.background_executor().timer(Duration::from_millis(delay - waited)).await;
            this.update_in(cx, |this, window, cx| this.spring_timer_fired(session, token, window, cx)).ok();
        })
        .detach();
    }

    fn spring_timer_fired(
        &mut self,
        session: crow_core::drag::DragId,
        token: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drop_pending || !cx.has_active_drag() || self.drag.active() != Some(session) {
            return;
        }
        if !self.drag_owner_is_current() {
            self.end_drag_session(window, cx);
            return;
        }
        if self.drag_timer_token != Some(token) {
            return;
        }
        self.drag_timer_token = None;
        self.clear_spring_cue(cx);
        let position = window.mouse_position();
        let hit = self.drop_hit_at(position, crate::drag_drop::active_paths(cx), cx);
        let back = hit.as_ref().is_some_and(|hit| hit.location == DropLocation::Back);
        let target = hit.as_ref().and_then(DropHit::spring_target);
        let pointer = (f32::from(position.x), f32::from(position.y));
        let elapsed = self.drag_now(cx);
        let Some(spring) = self.drag.expire(session, token, pointer, target, elapsed) else { return };
        let Some(pane) = self.drag_pane.clone() else { return };
        match spring {
            Spring::Enter(path) => {
                self.set_drop_hover(None, cx);
                if self.sprung_search.is_none() {
                    self.sprung_search = self.search.take();
                }
                pane.update(cx, |pane, cx| pane.spring_enter(path, cx));
            }
            Spring::Origin => self.restore_spring(&pane, window, cx),
        }
        // Back does not reflow under a still pointer: keep stepping while held.
        if back {
            self.drop_hover = None;
            self.drag_pointer_moved(position, window, cx);
        }
        cx.notify();
    }

    fn restore_spring(&mut self, pane: &Entity<Pane>, window: &mut Window, cx: &mut Context<Self>) {
        pane.update(cx, |pane, cx| pane.spring_cancel(window, cx));
        if let Some(search) = self.sprung_search.take() {
            let visible = pane == self.pane() && self.search.is_none();
            if visible {
                self.search = Some(search);
                self.focus_center(window, cx);
            } else {
                Self::release_search(search, cx);
            }
        }
    }

    /// A drag ended without an accepted drop: undo a temporary folder and forget
    /// the timer. A pending accepted drop owns the spring until planning finishes.
    fn end_drag_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.drag.active() else { return };
        let finish = self.drag.finish(id, false);
        self.drag_tab = None;
        let pane = self.drag_pane.take();
        self.drag_epoch = None;
        self.drag_devices = DragDevices::default();
        self.drag_timer_token = None;
        self.clear_spring_cue(cx);
        self.set_drop_hover(None, cx);
        if let (Finish::Cancelled { restore: true }, Some(pane)) = (finish, pane) {
            self.restore_spring(&pane, window, cx);
        }
        self.drop_pending = false;
        cx.notify();
    }

    /// The drag left the window or Escape cancelled it: restore a sprung folder
    /// at once. A pending accepted drop owns the spring until planning finishes.
    pub(crate) fn drag_cancelled(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.drop_pending {
            self.end_drag_session(window, cx);
        }
    }

    fn drag_modifiers_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if cx.has_active_drag() && !self.drop_pending {
            self.drag_pointer_moved(window.mouse_position(), window, cx);
        }
    }

    fn drop_external(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        // The button is still down: the mouse-up was a window switcher's, not the user's.
        // The native session starts again, so the drop waits for the real release.
        if crate::effects::effects(cx).drop_is_premature() {
            return;
        }
        let operations = window.file_drop_operations();
        self.accept_drop(paths.paths().to_vec(), operations, window, cx);
    }

    fn drop_selection(&mut self, selection: &DraggedSelection, window: &mut Window, cx: &mut Context<Self>) {
        let paths = selection.entries.iter().map(|(path, _)| path.clone()).collect();
        // Crow is the source and allows both; the window's native mask belongs to
        // the last external drag and may be stale.
        self.accept_drop(paths, gpui::ExternalDragOperations::default(), window, cx);
    }

    /// Resolve the final target once, enqueue one request, and commit a sprung
    /// folder as one Back step only after the request exists.
    fn accept_drop(
        &mut self,
        paths: Vec<PathBuf>,
        operations: gpui::ExternalDragOperations,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drop_pending {
            return;
        }
        if !self.drag_owner_is_current() {
            self.end_drag_session(window, cx);
            return;
        }
        let pointer = window.mouse_position();
        let hit = self.drop_hit_at(pointer, paths.iter().map(PathBuf::as_path), cx);
        let finish = match self.drag.active() {
            Some(id) => self.drag.finish(id, true),
            None => Finish::None,
        };
        self.drag_tab = None;
        let owner = self.drag_pane.take();
        self.drag_epoch = None;
        self.drag_devices = DragDevices::default();
        self.drag_timer_token = None;
        self.clear_spring_cue(cx);
        self.set_drop_hover(None, cx);
        let sprung = matches!(finish, Finish::Accepted { sprung: true, .. });
        // Back springs but never takes a drop: releasing there is a cancel.
        let hit = hit.filter(|hit| hit.location != DropLocation::Back);
        let Some(hit) = hit else {
            if let (true, Some(pane)) = (sprung, owner) {
                self.restore_spring(&pane, window, cx);
            }
            return;
        };
        match hit.location {
            DropLocation::Back => {}
            DropLocation::Trash => {
                if let (true, Some(pane)) = (sprung, owner) {
                    self.restore_spring(&pane, window, cx);
                }
                if !operations.move_ || window.modifiers().alt {
                    return;
                }
                let outside = crate::trash::outside_trash(cx);
                let paths: Vec<PathBuf> = paths.into_iter().filter(|path| outside(path)).collect();
                if !paths.is_empty() {
                    self.run_request(Request::Trash { paths: paths.into() }, window, cx);
                }
            }
            DropLocation::Shelf => {
                if let (true, Some(pane)) = (sprung, owner) {
                    self.restore_spring(&pane, window, cx);
                }
                self.drop_onto_shelf(paths, window, cx);
            }
            DropLocation::SidebarInsertion(slot) => {
                if let (true, Some(pane)) = (sprung, owner) {
                    self.restore_spring(&pane, window, cx);
                }
                let sidebar = self.sidebar.clone();
                sidebar.update(cx, |sidebar, cx| sidebar.add_dropped_folders(slot, paths, cx));
            }
            DropLocation::Folder(into) => {
                let options = operations::DropOptions {
                    copy: window.modifiers().alt,
                    allow_move: operations.move_,
                    allow_copy: operations.copy,
                };
                self.drop_pending = true;
                let dropped = paths.clone();
                let task = cx.background_spawn(async move { operations::drop_request(&paths, into, options) });
                cx.spawn_in(window, async move |this, cx| {
                    let request = task.await;
                    this.update_in(cx, |this, window, cx| {
                        this.drop_pending = false;
                        match request {
                            Some(request) => {
                                if let (true, Some(pane)) = (sprung, owner.clone()) {
                                    pane.update(cx, |pane, cx| pane.spring_commit(dropped.clone(), cx));
                                    if let Some(search) = this.sprung_search.take() {
                                        Self::release_search(search, cx);
                                    }
                                }
                                this.run_request(request, window, cx);
                            }
                            None => {
                                if let (true, Some(pane)) = (sprung, owner) {
                                    this.restore_spring(&pane, window, cx);
                                }
                            }
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
        }
    }

    // ----- contextual tips -----

    /// Show `id` when nothing else owns the screen and its key is still unknown.
    /// Retirement, key uses, one-on-screen and the cooldown live in `tips::request`.
    fn offer_tip(&mut self, id: TipId, _window: &mut Window, cx: &mut Context<Self>) {
        if self.tip_blocked(cx) || (id == TipId::Filter && self.pane().read(cx).is_filtering()) {
            return;
        }
        if crate::tips::key_text(id, cx).is_none() {
            return;
        }
        if crate::tips::request(id, cx.entity_id(), cx) {
            self.tip = Some(id);
            self.pane().update(cx, |pane, cx| pane.set_tip_inset(true, cx));
            cx.notify();
        }
    }

    fn close_tip(&mut self, cx: &mut Context<Self>) {
        if self.tip.take().is_some() {
            self.pane().update(cx, |pane, cx| pane.set_tip_inset(false, cx));
            crate::tips::closed(cx.entity_id(), cx);
            cx.notify();
        }
    }

    /// "Don't show tips" on the card: close it and mute every later tip. Key
    /// hints stay as the `hints` setting has them.
    fn mute_tips(&mut self, cx: &mut Context<Self>) {
        self.close_tip(cx);
        ui::set_setting(SettingChange::Tips(TipsMode::Off), cx);
    }

    /// States a tip must not appear over, and that close one already up.
    fn tip_blocked(&self, cx: &App) -> bool {
        self.sheet.is_some()
            || self.picker.is_some()
            || self.palette.is_some()
            || self.search.is_some()
            || cx.has_active_drag()
            || self.pane().read(cx).is_renaming()
    }
}

fn bar_pane_count(pane: &Pane, cx: &App) -> Count {
    let (bytes, _folders) = pane.selected_bytes(cx);
    bottom_bar::pane_count(bottom_bar::PaneCounts {
        loading: pane.is_loading(cx),
        total: pane.item_count(cx),
        selected: pane.selected_count(cx),
        bytes,
        folder: crate::style::display_name(&pane.current_dir(cx)),
    })
}

fn view_button(
    id: &'static str,
    label: &'static str,
    icon: Glyph,
    selected: bool,
    // Whether the selected button paints its own fill (not when a glide does).
    fill: bool,
    theme: &crow_theme::Theme,
) -> gpui::Stateful<gpui::Div> {
    let hover_icon = color(theme.role("fg"));
    div()
        .id(id)
        .debug_selector(move || id.into())
        .role(Role::RadioButton)
        .aria_label(label)
        .aria_selected(selected)
        .w(px(32.))
        .h(px(26.))
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .group(id)
        .when(selected && fill, |b| b.bg(color(theme.role("surface-raised"))))
        .child(
            icons::glyph(icon, 16., if selected { "fg" } else { "fg-muted" }, theme)
                .id("icon")
                .group_hover(id, move |s| s.text_color(hover_icon)),
        )
}

/// A question to answer before an operation runs, or before one is cut off.
enum Sheet {
    /// One app-wide conflict question, shown by whichever window owns it.
    Conflict {
        focus: FocusHandle,
        controls: [FocusHandle; 6],
        job: crate::operations::RequestId,
        key: crow_fs::ops::ConflictKey,
        choice: Resolution,
        all: bool,
    },
    ConfirmDelete {
        paths: Arc<[PathBuf]>,
        /// What is locked in them: named, and deleted too. `None` while it is
        /// being looked for, when Delete does nothing.
        locked: Option<Vec<PathBuf>>,
        focus: FocusHandle,
        /// Cancel, then the confirming button, in Tab order.
        buttons: Vec<FocusHandle>,
    },
    /// Emptying is permanent and covers the home Trash and every volume.
    ConfirmEmptyTrash {
        folders: Vec<PathBuf>,
        /// macOS keeps Crow from listing a Trash folder (no Full Disk Access),
        /// so Finder does the emptying and the sheet says why.
        finder: bool,
        /// What is locked in the Trash: named, and deleted too. `None` while it
        /// is being looked for, when Empty Trash does nothing.
        locked: Option<Vec<PathBuf>>,
        focus: FocusHandle,
        /// Cancel, [Open Full Disk Access], then the confirming button, in Tab order.
        buttons: Vec<FocusHandle>,
    },
    /// Quitting or closing the last window would stop the queue partway.
    StopOperation {
        focus: FocusHandle,
        intent: crate::operations::StopIntent,
        /// Keep Running, then the stopping button, in Tab order.
        buttons: Vec<FocusHandle>,
    },
    /// The first launch asks whether tips should show.
    Onboarding { focus: FocusHandle, show: FocusHandle, no: FocusHandle },
    /// File ▸ Save Search… and the sidebar's Edit Saved Search… form.
    SavedQuery(Box<saved_query_form::SavedQueryForm>),
    /// Rename two or more selected entries with one rule and one preview.
    BatchRename(Box<batch_rename::BatchRenameSheet>),
    /// Get Info's Change All: every `.extension` document would open in `app`.
    ChangeAll {
        app: crow_macos::OpenWithApp,
        extension: String,
        /// A file of the type, which names it to the system.
        like: PathBuf,
        focus: FocusHandle,
        /// Cancel, then Change All, in Tab order.
        buttons: Vec<FocusHandle>,
    },
    /// Move to Trash met locked items: trash them all anyway, or nothing.
    TrashLocked {
        /// The locked ones, which the question names.
        locked: Vec<PathBuf>,
        paths: Arc<[PathBuf]>,
        focus: FocusHandle,
        /// Cancel, then Move to Trash, in Tab order.
        buttons: Vec<FocusHandle>,
    },
    /// An eject found the disk busy: force it, or leave it mounted.
    EjectBusy {
        volume: crow_macos::Volume,
        busy: crow_macos::Busy,
        focus: FocusHandle,
        /// Cancel, then Force Eject, in Tab order.
        buttons: Vec<FocusHandle>,
    },
    /// Put Back found an original folder gone: recreate it, or leave the items.
    RecreateFolder {
        /// The outermost missing folder.
        folder: PathBuf,
        items: Arc<[crow_fs::ops::PutBackItem]>,
        focus: FocusHandle,
        /// Cancel, then Recreate, in Tab order.
        buttons: Vec<FocusHandle>,
    },
}

impl Sheet {
    /// A confirmation's buttons in Tab order, for the sheets that have them.
    fn buttons(&self) -> Option<&[FocusHandle]> {
        match self {
            Sheet::ConfirmDelete { buttons, .. }
            | Sheet::ConfirmEmptyTrash { buttons, .. }
            | Sheet::StopOperation { buttons, .. }
            | Sheet::RecreateFolder { buttons, .. }
            | Sheet::EjectBusy { buttons, .. }
            | Sheet::ChangeAll { buttons, .. }
            | Sheet::TrashLocked { buttons, .. } => Some(buttons),
            _ => None,
        }
    }

    fn focus(&self) -> &FocusHandle {
        match self {
            Sheet::Conflict { focus, .. }
            | Sheet::ConfirmDelete { focus, .. }
            | Sheet::ConfirmEmptyTrash { focus, .. }
            | Sheet::StopOperation { focus, .. }
            | Sheet::RecreateFolder { focus, .. }
            | Sheet::EjectBusy { focus, .. }
            | Sheet::ChangeAll { focus, .. }
            | Sheet::TrashLocked { focus, .. }
            | Sheet::Onboarding { focus, .. } => focus,
            Sheet::SavedQuery(form) => &form.focus,
            Sheet::BatchRename(sheet) => &sheet.focus,
        }
    }
}

impl CrowWindow {
    /// The label shown in the toolbar and the search placeholder: the folder's
    /// display name for a real folder, or the place/destination's title (`"Trash"`,
    /// `"Recents"`, …) so `.Trash` never leaks into the chrome.
    fn window_title(&self, cx: &App) -> String {
        let pane = self.pane().read(cx);
        if pane.location().as_folder().is_some() {
            crate::style::display_name(&pane.current_dir(cx))
        } else {
            self.location_name(pane.location(), cx)
        }
    }

    /// A location's human name: a folder's last component, a saved title, or a
    /// clear unavailable label. Never a made-up path for a virtual destination.
    fn location_name(&self, location: &Location, cx: &App) -> String {
        match location {
            Location::Folder(path) => crate::style::display_name(path),
            Location::SavedQuery(id) => cx
                .global::<Ui>()
                .saved_queries
                .get(id)
                .map_or_else(|| "Saved search (unavailable)".to_owned(), |query| query.name.clone()),
            Location::Tag(id) => id.as_str().to_owned(),
            Location::Trash => crow_core::Place::Trash.title().to_owned(),
            Location::Recents => crow_core::Place::Recents.title().to_owned(),
        }
    }

    fn on_pane_event(&mut self, event: &PaneEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            PaneEvent::Run(request) => self.run_request(request.clone(), window, cx),
            PaneEvent::BatchRename(entries) => self.open_batch_rename(entries.clone(), window, cx),
            PaneEvent::ChooseTags => self.open_tag_picker(window, cx),
            PaneEvent::EditTags(paths) => self.open_tag_editor(paths.clone(), window, cx),
            PaneEvent::ChooseApp { paths, suggested } => {
                self.open_app_chooser(paths.clone(), suggested.clone(), window, cx)
            }
            PaneEvent::Copy { paths, cut } => self.copy_paths(paths.clone(), *cut, cx),
            PaneEvent::Entered(dir) => {
                // A stale message would otherwise outlive the place it described (Q2).
                operations::clear_message(cx);
                self.close_tip(cx);
                // Navigating behind the field (a sidebar click, a tab) leaves it stale.
                self.close_path_edit(false, window, cx);
                if self.search.is_some() {
                    self.close_search(window, cx);
                }
                if self.walk_visit.as_ref() != Some(dir) {
                    self.walk_visit = None;
                    if !self.bench {
                        ui::record_visit(dir, cx);
                    }
                }
            }
            PaneEvent::SaveSearch => self.save_search(&SaveSearch, window, cx),
            PaneEvent::FocusSidebar => {
                let sidebar = self.sidebar.read(cx).focus_handle(cx);
                window.focus(&sidebar, cx);
                cx.notify();
            }
            PaneEvent::DestinationChanged => {
                operations::clear_message(cx);
                self.close_tip(cx);
                self.close_path_edit(false, window, cx);
                self.announce_active_scope(cx);
                self.sync_info_target(window, cx);
                cx.notify();
            }
            PaneEvent::Mark { key, set } => self.mark(*key, *set, window, cx),
            PaneEvent::FilterEnded { empty, matches } => {
                if self.zero_streak.end_session(*empty, *matches) {
                    // A navigation's Entered event closes tips; offer after it.
                    cx.defer_in(window, |this, window, cx| this.offer_tip(TipId::Search, window, cx));
                }
            }
            PaneEvent::LongFolderScrolled => self.offer_tip(TipId::Filter, window, cx),
            PaneEvent::Paste { into, move_items } => {
                let (paths, cut) = operations::pasteboard_paths(cx);
                if paths.is_empty() {
                    return;
                }
                if cut {
                    cx.global_mut::<Operations>().clipboard = None;
                    self.notify_views(cx);
                }
                let into = into.clone();
                let request =
                    if cut || *move_items { Request::Move { paths, into } } else { Request::Copy { paths, into } };
                self.run_request(request, window, cx);
            }
        }
    }

    fn close_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Sheet::BatchRename(sheet)) = &self.sheet
            && let Some(cancel) = &sheet.validation_cancel
        {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // Escape or a click outside the first-launch sheet keeps the default:
        // record that it was asked, leave `tips` as the file has it.
        if matches!(self.sheet, Some(Sheet::Onboarding { .. })) {
            let show = cx.global::<Ui>().settings.tips == TipsMode::Auto;
            crate::onboarding::answer(show, cx);
        }
        if matches!(self.sheet, Some(Sheet::Conflict { .. }))
            && let Some(prompt) = cx.global_mut::<Operations>().prompt.as_mut()
            && prompt.host == Some(window.window_handle().window_id())
        {
            // The job keeps waiting; Activity can bring the sheet back.
            prompt.host = None;
        }
        retire!(self, cx, sheet);
        self.focus_center(window, cx);
        cx.notify();
    }

    /// The first-launch sheet's answer: record it, write `tips`, close.
    fn choose_tips(&mut self, show: bool, window: &mut Window, cx: &mut Context<Self>) {
        retire!(self, cx, sheet);
        crate::onboarding::answer(show, cx);
        ui::set_setting(SettingChange::Tips(if show { TipsMode::Auto } else { TipsMode::Off }), cx);
        self.focus_center(window, cx);
        cx.notify();
    }

    fn move_onboarding_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Sheet::Onboarding { show, no, .. }) = &self.sheet else { return };
        let (show, no) = (show.clone(), no.clone());
        let target = if forward {
            if show.is_focused(window) { no } else { show }
        } else if no.is_focused(window) {
            show
        } else {
            no
        };
        window.focus(&target, cx);
        cx.notify();
    }
}

impl CrowWindow {
    /// Tab, Return, → or a click out of the sidebar: if an arrow walk left the pane on
    /// its folder, that folder is a visit.
    fn record_walk_visit(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.walk_visit.take() else { return };
        if !self.bench && self.pane().read(cx).current_dir(cx) == dir {
            ui::record_visit(&dir, cx);
        }
    }

    fn on_sidebar_event(&mut self, event: &SidebarEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            SidebarEvent::Show(location) => {
                // An arrow over a virtual destination only moves the sidebar cursor.
                let Location::Folder(dir) = location else { return };
                let dir = dir.clone();
                if self.search.is_some() {
                    self.close_search(window, cx);
                }
                self.walk_visit = Some(dir.clone());
                self.pane().update(cx, |pane, cx| pane.show_from_sidebar(dir, cx));
                // close_search focuses the center; the cursor walk stays in the sidebar.
                let sidebar = self.sidebar.read(cx).focus_handle(cx);
                window.focus(&sidebar, cx);
                cx.notify();
            }
            SidebarEvent::Open(location) => {
                if self.search.is_some() {
                    self.close_search(window, cx);
                }
                match location {
                    Location::Folder(dir) => {
                        let dir = dir.clone();
                        self.pane().update(cx, |pane, cx| pane.open_from_sidebar(dir, cx));
                        self.record_walk_visit(cx);
                        self.focus_center(window, cx);
                    }
                    Location::SavedQuery(id) => {
                        self.walk_visit = None;
                        let id = id.clone();
                        self.pane().update(cx, |pane, cx| pane.open_saved_query(id, window, cx));
                    }
                    Location::Tag(id) => {
                        self.walk_visit = None;
                        let id = id.clone();
                        self.pane().update(cx, |pane, cx| pane.open_tag(id, window, cx));
                    }
                    Location::Trash => {
                        self.walk_visit = None;
                        self.pane().update(cx, |pane, cx| pane.open_trash(cx));
                        self.focus_center(window, cx);
                    }
                    Location::Recents => {
                        self.walk_visit = None;
                        self.pane().update(cx, |pane, cx| pane.open_recents(window, cx));
                    }
                }
            }
            SidebarEvent::ShowSpace(dir) => {
                if self.search.is_some() {
                    self.close_search(window, cx);
                }
                let dir = dir.clone();
                self.pane().update(cx, |pane, cx| pane.show_space(dir, cx));
                self.focus_center(window, cx);
            }
            SidebarEvent::OpenInNewTab(location) => {
                if self.search.is_some() {
                    self.close_search(window, cx);
                }
                let origin = self
                    .pane()
                    .read(cx)
                    .folder()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| cx.global::<Ui>().home.clone());
                match location {
                    Location::Folder(dir) => self.open_tab_at(dir.clone(), window, cx),
                    Location::SavedQuery(id) => {
                        self.open_tab_at(origin, window, cx);
                        let id = id.clone();
                        self.pane().update(cx, |pane, cx| pane.open_saved_query(id, window, cx));
                    }
                    Location::Tag(id) => {
                        self.open_tab_at(origin, window, cx);
                        let id = id.clone();
                        self.pane().update(cx, |pane, cx| pane.open_tag(id, window, cx));
                    }
                    Location::Trash => {
                        self.open_tab_at(origin, window, cx);
                        self.pane().update(cx, |pane, cx| pane.open_trash(cx));
                    }
                    Location::Recents => {
                        self.open_tab_at(origin, window, cx);
                        self.pane().update(cx, |pane, cx| pane.open_recents(window, cx));
                    }
                }
            }
            SidebarEvent::EditSavedQuery(id) => self.edit_saved_search_by_id(id.clone(), window, cx),
            SidebarEvent::RemoveSavedQuery(id) => {
                ui::remove_saved_query(id.clone(), None, cx);
                cx.notify();
            }
            SidebarEvent::Message(text, error) => {
                operations::message(text.clone(), *error, cx);
                cx.notify();
            }
            SidebarEvent::EjectBusy(volume, busy) => self.ask_force_eject(volume.clone(), busy.clone(), window, cx),
        }
    }

    /// Vim marks: `m x` marks the folder shown as favorite `x`; `'x` goes there.
    fn mark(&mut self, key: char, set: bool, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane().read(cx);
        let target = match pane.location().place() {
            Some(place) => crow_core::FavoriteTarget::Place(place),
            None => crow_core::FavoriteTarget::Folder(pane.current_dir(cx)),
        };
        if set {
            ui::edit_sidebar(SidebarEdit::SetKey { target, key }, cx);
            operations::message(format!("Marked as {key}"), false, cx);
            cx.notify();
            return;
        }
        let ui = cx.global::<Ui>();
        match ui.sidebar.find_key(key, &ui.home) {
            Some(target) => {
                let location = target.location();
                self.pane().update(cx, |pane, cx| pane.open_location(location, window, cx));
            }
            None => {
                crate::feedback::refuse(crate::feedback::RefuseTarget::None, window, cx);
                // A typo, not a lasting problem: an info message that retires.
                operations::message(format!("No mark {key}"), false, cx);
                cx.notify();
            }
        }
    }

    /// Finder's File ▸ Add to Sidebar: the selected folders, or the folder/place shown.
    /// ⌘E outside the sidebar, as in Finder: eject the disk the focused pane is on.
    fn eject_shown(&mut self, _: &Eject, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(dir) = self.pane().read(cx).location().as_folder().map(Path::to_path_buf) {
            self.sidebar.update(cx, |sidebar, cx| sidebar.eject_holding(&dir, cx));
        }
    }

    fn add_to_sidebar(&mut self, _: &AddToSidebar, _: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane().read(cx);
        let at = cx.global::<Ui>().favorites().first().map_or(0, |(_, f)| f.len());
        let paths: Vec<PathBuf> = if let Some(search) = self.active_search(cx) {
            search.read(cx).selected_entry().filter(|(_, is_dir)| *is_dir).map(|(path, _)| path).into_iter().collect()
        } else if pane.in_trash() {
            Vec::new()
        } else if pane.folder().is_some() {
            let selected: Vec<_> =
                pane.selected_entries(cx).iter().filter(|(_, is_dir)| *is_dir).map(|(path, _)| path.clone()).collect();
            if selected.is_empty() { pane.focused_path(cx).into_iter().collect() } else { selected }
        } else {
            Vec::new()
        };
        if paths.is_empty() {
            if let Some(place) = pane.location().place() {
                ui::edit_sidebar(SidebarEdit::Add { target: crow_core::FavoriteTarget::Place(place), at: (0, at) }, cx);
            }
            return;
        }
        ui::edit_sidebar(SidebarEdit::AddMany { paths, at: (0, at) }, cx);
    }

    /// The path counts the fuzz runner's bulk tag needs: the focused folder's
    /// selection and entries, the clipboard, and the next undo/redo record.
    #[cfg(feature = "fuzz")]
    pub fn fuzz_path_counts(&self, cx: &App) -> (usize, usize, usize, usize, usize) {
        let pane = self.pane().read(cx);
        let ops = cx.global::<Operations>();
        (pane.selected_count(cx), pane.item_count(cx), ops.clipboard_paths(), ops.undo_paths(), ops.redo_paths())
    }

    // ----- view settings -----

    fn use_view_as_defaults(&mut self, _: &UseViewAsDefaults, _: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.pane().read(cx).folder().map(Path::to_path_buf) else { return };
        ui::use_view_as_defaults(dir, cx);
        operations::message("This view is now the default for all folders", false, cx);
    }

    fn reset_folder_view(&mut self, _: &ResetFolderView, _: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.pane().read(cx).folder().map(Path::to_path_buf) else { return };
        ui::reset_view(dir, cx);
    }

    // ----- theme picker -----

    fn show_theme_picker(&mut self, _: &ShowThemePicker, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.is_some() {
            self.cancel_picker(window, cx);
            return;
        }
        let dir = cx.global::<Ui>().themes_dir.clone();
        let task = cx.background_spawn(async move { crow_theme::list_theme_infos(&dir) });
        cx.spawn_in(window, async move |this, cx| {
            let infos = task.await;
            this.update_in(cx, |this, window, cx| this.open_picker(infos, window, cx)).ok();
        })
        .detach();
    }

    fn open_picker(&mut self, infos: Vec<crow_theme::ThemeInfo>, window: &mut Window, cx: &mut Context<Self>) {
        // The list loads in the background; something else may have opened meanwhile.
        if self.overlay_open() {
            return;
        }
        let current = cx.global::<Ui>().settings.theme.clone();
        let choice = crate::theme_choice::ThemeChoice::new(infos, &current);
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.picker = Some(ThemePicker { focus, choice });
        cx.notify();
    }

    fn move_picker(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.picker else { return };
        if picker.choice.move_cursor(delta) {
            crate::theme_choice::preview(&picker.choice.current_id(), cx);
            cx.notify();
        }
    }

    fn select_picker(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.picker else { return };
        if picker.choice.select(index) {
            crate::theme_choice::preview(&picker.choice.current_id(), cx);
            cx.notify();
        }
    }

    fn confirm_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &self.picker else { return };
        let id = picker.choice.current_id();
        retire!(self, cx, picker);
        ui::choose_theme(&id, cx);
        self.focus_center(window, cx);
        cx.notify();
    }

    fn cancel_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        retire!(self, cx, picker);
        crate::theme_choice::clear_preview(cx);
        self.focus_center(window, cx);
        cx.notify();
    }

    /// "Apply to All Apps": the chosen theme becomes the global pick for its variant,
    /// and Crow follows "System" from then on.
    fn apply_everywhere(&mut self, _: &ApplyThemeEverywhere, window: &mut Window, cx: &mut Context<Self>) {
        // Without a theme index no other app reads the choice, so there is nothing to apply to.
        let Some(picker) = self.picker.as_ref().filter(|picker| picker.choice.index) else { return };
        let chosen = picker.choice.entries.get(picker.choice.cursor).cloned();
        retire!(self, cx, picker);
        match chosen {
            Some(Some(info)) => ui::apply_theme_everywhere(info.id, cx),
            _ => ui::choose_theme("system", cx),
        }
        self.focus_center(window, cx);
        cx.notify();
    }

    // ----- search -----

    fn show_search(&mut self, _: &ShowSearch, window: &mut Window, cx: &mut Context<Self>) {
        crate::usage::record(&ShowSearch, cx);
        if let Some(search) = self.pane().read(cx).saved_session() {
            // Cmd-F in a saved destination refocuses its own session; it does not
            // open the transient overlay over the tab.
            search.update(cx, |search, cx| search.select_all_input(window, cx));
            crate::tips::key_used(TipId::Search, cx);
            cx.notify();
            return;
        }
        if let Some(search) = &self.search {
            search.update(cx, |search, cx| search.select_all_input(window, cx));
            crate::tips::key_used(TipId::Search, cx);
            // The band's focus ring is drawn from the input's focus state.
            cx.notify();
            return;
        }
        // Another overlay owns the keys; don't move the filter's text into a search
        // that cannot open.
        if self.search_blocked() || self.pane().read(cx).folder().is_none() {
            return;
        }
        crate::tips::key_used(TipId::Search, cx);
        let pane = self.pane().clone();
        let folder = pane.read(cx).current_dir(cx);
        let query = pane.update(cx, |pane, cx| pane.take_filter(cx)).unwrap_or_default();
        self.open_search(SearchStart { folder, query, everything: false }, window, cx);
    }

    /// Whether an overlay other than search is open (search itself is checked by `open_search`).
    fn search_blocked(&self) -> bool {
        self.search.is_some() || self.picker.is_some() || self.sheet.is_some() || self.palette.is_some()
    }

    fn search_everything(&mut self, _: &SearchEverything, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = self.pane().read(cx).saved_session() {
            search.update(cx, |search, cx| {
                let on = !search.everything();
                search.set_everything(on, cx);
                search.focus_input(window, cx);
            });
            return;
        }
        if let Some(search) = &self.search {
            search.update(cx, |search, cx| {
                let on = !search.everything();
                search.set_everything(on, cx);
                search.focus_input(window, cx);
            });
            return;
        }
        let Some(folder) = self.pane().read(cx).focused_path(cx) else { return };
        self.open_search(SearchStart { folder, query: String::new(), everything: true }, window, cx);
    }

    /// Search Home. With a search open it switches that search's scope; without
    /// one it opens a search already scoped Home, as Search Everything does.
    fn search_home(&mut self, _: &SearchHome, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = self.pane().read(cx).saved_session() {
            search.update(cx, |search, cx| search.search_home(cx));
            return;
        }
        if let Some(search) = &self.search {
            search.update(cx, |search, cx| search.search_home(cx));
            return;
        }
        let Some(folder) = self.pane().read(cx).focused_path(cx) else { return };
        if self.open_search(SearchStart { folder, query: String::new(), everything: false }, window, cx)
            && let Some(search) = &self.search
        {
            search.update(cx, |search, cx| search.search_home(cx));
        }
    }

    /// Opens the search panel (Scope Folder) on `folder`, with `query` in the field and
    /// the rules set by `everything`. Does nothing while another overlay is open or
    /// search is already open.
    fn open_search(&mut self, start: SearchStart, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.search_blocked() {
            return false;
        }
        let (home, show_hidden) = (cx.global::<Ui>().home.clone(), self.show_hidden);
        let search = cx.new(|cx| SearchView::new(start.folder, home, show_hidden, start.query, start.everything, cx));
        self._subscriptions.push(cx.observe(&search, |_, _, cx| cx.notify()));
        self._subscriptions.push(cx.subscribe_in(&search, window, |this, search, event, window, cx| {
            this.on_search_event(search.clone(), event, window, cx)
        }));
        search.update(cx, |search, cx| search.focus_input(window, cx));
        self.search = Some(search);
        cx.notify();
        true
    }

    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = self.search.take() {
            Self::release_search(search, cx);
            self.announce_active_scope(cx);
            self.focus_center(window, cx);
            cx.notify();
        }
    }

    fn release_search(search: Entity<SearchView>, cx: &mut Context<Self>) {
        let surface = search.read(cx).plugin_surface();
        if cx.try_global::<crate::plugins::Plugins>().is_some() {
            cx.global_mut::<crate::plugins::Plugins>().surfaces.drop_surface(surface);
        }
        search.update(cx, |search, cx| search.cancel(cx));
    }

    fn on_search_event(
        &mut self,
        search: Entity<SearchView>,
        event: &SearchEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SearchEvent::Close => self.close_search(window, cx),
            SearchEvent::FocusResults => {
                // With no results there is no list to focus; the Tab cycle goes on to the sidebar.
                if !search.update(cx, |search, cx| search.focus_results(window, cx)) {
                    let sidebar = self.sidebar.read(cx).focus_handle(cx);
                    window.focus(&sidebar, cx);
                    cx.notify();
                }
            }
            SearchEvent::Reveal(path) => {
                self.pane().update(cx, |pane, cx| pane.reveal_search_result(path.clone(), cx));
                self.close_search(window, cx);
                self.focus_center(window, cx);
            }
            SearchEvent::Rename(path) => {
                let path = path.clone();
                self.close_search(window, cx);
                self.pane().update(cx, |pane, cx| pane.rename_search_result(path, cx));
                self.focus_center(window, cx);
            }
            SearchEvent::Open { path, is_dir } => {
                if *is_dir {
                    self.pane().update(cx, |pane, cx| pane.navigate(path.clone(), cx));
                    self.close_search(window, cx);
                    self.focus_center(window, cx);
                } else {
                    self.pane().update(cx, |pane, cx| pane.open_file(path.clone(), cx));
                }
            }
            SearchEvent::Run(request) => {
                self.close_search(window, cx);
                self.run_request(request.clone(), window, cx);
            }
            SearchEvent::Copy { paths, cut } => self.copy_paths(paths.clone(), *cut, cx),
            SearchEvent::Save => self.save_search(&SaveSearch, window, cx),
            SearchEvent::BatchRename(entries) => self.open_batch_rename(entries.clone(), window, cx),
            SearchEvent::EditTags(paths) => self.open_tag_editor(paths.clone(), window, cx),
            SearchEvent::ChooseApp { paths, suggested } => {
                self.open_app_chooser(paths.clone(), suggested.clone(), window, cx)
            }
        }
    }

    /// Redraw every pane and the search results after app-wide clipboard state
    /// changes (a copy's flash, a cut's mark, Escape/undo clearing it).
    fn notify_views(&self, cx: &mut App) {
        for pane in self.all_panes() {
            pane.update(cx, |_, cx| cx.notify());
        }
        if let Some(search) = &self.search {
            search.update(cx, |_, cx| cx.notify());
        }
    }

    fn copy_paths(&mut self, paths: Arc<[PathBuf]>, cut: bool, cx: &mut Context<Self>) {
        /// Above this many paths the system pasteboard write blocks the main
        /// thread for seconds and 100k items wedge the pasteboard server; Crow's
        /// own clipboard still pastes them.
        const PASTEBOARD_MAX: usize = 1000;
        let n = paths.len();
        let effects = crate::effects::effects(cx);
        let (change_count, crow_only) = if n <= PASTEBOARD_MAX {
            (effects.write_file_urls(&paths), false)
        } else {
            // Remember the count without writing: a paste uses our paths until
            // another app copies (its count differs, so the pasteboard is read).
            (effects.pasteboard_change_count(), true)
        };
        cx.global_mut::<Operations>().clipboard = Some(Clipboard::new(paths, cut, change_count));
        let what = if n == 1 { "1 item".to_owned() } else { format!("{n} items") };
        let message = match (cut, crow_only) {
            (false, false) => format!("Copied {what}"),
            (false, true) => format!("Copied {what} (Crow only)"),
            (true, false) => format!("Cut {what}: paste to move"),
            (true, true) => format!("Cut {what}: paste to move (Crow only)"),
        };
        operations::message(message, false, cx);
        self.notify_views(cx);
        cx.notify();
    }

    // ----- plugin commands -----

    fn run_plugin_command(&mut self, action: &PluginCommand, window: &mut Window, cx: &mut Context<Self>) {
        if !crate::plugins::command_available(action, window, cx) {
            return;
        }
        let Some(context) = cx.try_global::<crate::plugins::Plugins>().and_then(|p| p.command_context.clone()) else {
            return;
        };
        let Some(published) = cx
            .try_global::<crate::plugins::Plugins>()
            .and_then(|p| p.surfaces.snapshot().extension(&action.extension).cloned())
        else {
            return;
        };
        if published.generation != action.generation
            || !crate::plugins::command_matches(&published.descriptor, &context.selection)
        {
            return;
        }
        let Some(preparation) = crate::plugins::begin_command_preparation(cx) else {
            operations::message("A plugin command is already being prepared; try again.", true, cx);
            return;
        };
        let capture = crate::plugins::CommandCapture {
            surface: context.surface,
            scope: context.scope.clone(),
            selection: context.selection.clone(),
        };
        let descriptor = published.descriptor.clone();
        let action = action.clone();
        let window_id = window.window_handle().window_id();
        let selected = if descriptor.applies_to == crow_core::CommandTarget::Selection {
            capture.selection.clone()
        } else {
            Vec::new()
        };
        let task = cx.background_spawn(async move {
            selected
                .into_iter()
                .enumerate()
                .map(|(index, (path, is_dir))| {
                    // io-ok: inside background_spawn, no-follow identity before the call.
                    let identity = std::fs::symlink_metadata(&path).ok().map(|meta| (meta.dev(), meta.ino()));
                    (crow_core::EntryHandle(index as u32 + 1), path, is_dir, identity)
                })
                .collect::<Vec<_>>()
        });
        let this_capture = capture.clone();
        cx.spawn_in(window, async move |this, cx| {
            let prepared = task.await;
            // Also released if the window closes before this point and the task is dropped.
            drop(preparation);
            this.update_in(cx, |_, window, cx| {
                if !crate::plugins::command_available(&action, window, cx)
                    || !crate::plugins::capture_current(&this_capture, window, cx)
                {
                    return;
                }
                let mut entries = Vec::new();
                let mut table = HashMap::new();
                if descriptor.applies_to == crow_core::CommandTarget::Selection {
                    for (handle, path, is_dir, identity) in prepared {
                        let name = path.file_name().map_or_else(String::new, |name| {
                            crate::style::display_text(&name.to_string_lossy()).into_owned()
                        });
                        entries.push(crow_core::EntryData { handle, name, is_dir, size: 0, kind: String::new() });
                        table.insert(handle, (path, identity));
                    }
                }
                let selection = (entries.len() == 1).then_some(crow_core::EntryHandle(1));
                let input = crow_plugin::RequestInput {
                    snapshot: crow_core::Snapshot {
                        scope: this_capture.scope.path().display().to_string(),
                        selection,
                        entries,
                    },
                    excerpt: None,
                    host: None,
                };
                let Some(handle) = cx.try_global::<crate::plugins::Plugins>().and_then(|p| p.handle.clone()) else {
                    operations::message("The plugin service is not running.", true, cx);
                    return;
                };
                match handle.try_evaluate(
                    action.extension.clone(),
                    action.generation,
                    crate::plugins::capture_revision(&this_capture),
                    input,
                ) {
                    Ok(ticket) => cx.global_mut::<crate::plugins::Plugins>().surfaces.track_command(
                        ticket,
                        action.extension.clone(),
                        window_id,
                        this_capture,
                        table,
                    ),
                    Err(crow_plugin::SubmitError::Busy) => {
                        operations::message("The plugin is busy; try the command again.", true, cx)
                    }
                    Err(crow_plugin::SubmitError::Stopped) => {
                        operations::message("The plugin service stopped.", true, cx)
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn apply_plugin_command_result(
        &mut self,
        action: &PluginCommandResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action.window != window.window_handle().window_id()
            || !crate::plugins::capture_current(&action.capture, window, cx)
        {
            return;
        }
        match &action.effect {
            crate::plugins::PluginEffect::Message(text) => {
                let name = crate::plugins::plugin_name(&action.extension, cx);
                operations::message(format!("{name}: {text}"), false, cx);
                cx.notify();
            }
            crate::plugins::PluginEffect::CopyText(text) => {
                crate::effects::write_text(text.clone(), cx);
            }
            crate::plugins::PluginEffect::Reveal { path, identity } => {
                let target = path.clone();
                let path = path.clone();
                let identity = *identity;
                let task = cx.background_spawn(async move {
                    // io-ok: inside background_spawn, rechecking the revealed target.
                    std::fs::symlink_metadata(&path).ok().map(|meta| (meta.dev(), meta.ino()))
                });
                let capture = action.capture.clone();
                let extension = action.extension.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let live = task.await;
                    this.update_in(cx, |this, window, cx| {
                        if !crate::plugins::capture_current(&capture, window, cx) {
                            return;
                        }
                        if live != Some(identity) {
                            let name = crate::plugins::plugin_name(&extension, cx);
                            operations::message(
                                format!("{name}: the revealed item changed or is unavailable"),
                                true,
                                cx,
                            );
                            return;
                        }
                        if this.search.is_some() {
                            this.close_search(window, cx);
                        }
                        let pane = this.pane().clone();
                        pane.update(cx, |pane, cx| pane.reveal(target, cx));
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
        }
    }

    // ----- command palette -----

    fn run_command(&mut self, command: palette::CommandId, window: &mut Window, cx: &mut Context<Self>) {
        use palette::CommandId;
        match command {
            CommandId::ToggleSplit => self.toggle_split(&crate::actions::ToggleSplit, window, cx),
            CommandId::FocusOtherPane => self.focus_other_pane(&crate::actions::FocusOtherPane, window, cx),
            CommandId::SwapPanes => self.swap_panes(&crate::actions::SwapPanes, window, cx),
            CommandId::OpenOnRight => self.open_on_right(&crate::actions::OpenOnRight, window, cx),
            CommandId::CopyToOtherPane => self.copy_to_other_pane(&crate::actions::CopyToOtherPane, window, cx),
            CommandId::MoveToOtherPane => self.move_to_other_pane(&crate::actions::MoveToOtherPane, window, cx),
            CommandId::NewTab => self.new_tab(&NewTab, window, cx),
            CommandId::CloseTab => self.close_tab(&CloseTab, window, cx),
            CommandId::ReopenClosedTab => self.reopen_closed_tab(&ReopenClosedTab, window, cx),
            CommandId::NextTab => self.next_tab(&NextTab, window, cx),
            CommandId::PreviousTab => self.previous_tab(&PreviousTab, window, cx),
            CommandId::NewWindow => {
                let dir = self.pane().read(cx).current_dir(cx);
                open(dir, false, None, cx).detach();
            }
            CommandId::EmptyTrash => self.empty_trash(&EmptyTrash, window, cx),
            CommandId::SwitchFocus => self.switch_focus(&SwitchFocus, window, cx),
            CommandId::ToggleHiddenFiles => self.toggle_hidden(&ToggleHiddenFiles, window, cx),
            CommandId::TogglePreview => self.toggle_preview(&TogglePreview, window, cx),
            CommandId::ToggleFitPreviewText => {
                self.toggle_fit_preview_text(&crate::actions::ToggleFitPreviewText, window, cx)
            }
            CommandId::ScrollPreviewDown => self.scroll_preview(true, cx),
            CommandId::ScrollPreviewUp => self.scroll_preview(false, cx),
            CommandId::PlayPausePreview => self.play_pause_preview(&crate::actions::PlayPausePreview, window, cx),
            CommandId::SkipPreviewForward => self.skip_preview(true, window, cx),
            CommandId::SkipPreviewBack => self.skip_preview(false, window, cx),
            CommandId::ToggleSidebar => self.toggle_sidebar(&ToggleSidebar, window, cx),
            CommandId::ShowInfo => self.show_info(&ShowInfo, window, cx),
            CommandId::CycleRightSidebar => self.cycle_right_sidebar(&CycleRightSidebar, window, cx),
            CommandId::ShowGitDiff => self.show_git_diff(&crate::actions::ShowGitDiff, window, cx),
            CommandId::ChooseListColumns => self.choose_list_columns(&crate::actions::ChooseListColumns, window, cx),
            CommandId::CalculateFolderSizes => self.calculate_folder_sizes(&CalculateFolderSizes, window, cx),
            CommandId::OpenParent => self.open_parent(&OpenParent, window, cx),
            CommandId::GoBack => self.go_back(&GoBack, window, cx),
            CommandId::GoForward => self.go_forward(&GoForward, window, cx),
            CommandId::GoToFolder => self.go_to_folder(&GoToFolder, window, cx),
            CommandId::EditPath => self.edit_path(&EditPath, window, cx),
            CommandId::ViewAsIcons => self.view_as_icons(&ViewAsIcons, window, cx),
            CommandId::ViewAsList => self.view_as_list(&ViewAsList, window, cx),
            CommandId::ViewAsColumns => self.view_as_columns(&ViewAsColumns, window, cx),
            CommandId::ViewAsGallery => self.view_as_gallery(&ViewAsGallery, window, cx),
            CommandId::ViewAsSpace => self.view_as_space(&ViewAsSpace, window, cx),
            CommandId::ShowSpaceUsed => self.show_space_used(&ShowSpaceUsed, window, cx),
            CommandId::StopScan => self.stop_scan(&StopScan, window, cx),
            CommandId::IconSizeCompact => self.icon_size_compact(&IconSizeCompact, window, cx),
            CommandId::IconSizeStandard => self.icon_size_standard(&IconSizeStandard, window, cx),
            CommandId::IconSizeLarge => self.icon_size_large(&IconSizeLarge, window, cx),
            CommandId::IconCaptionOff => self.icon_caption_off(&IconCaptionOff, window, cx),
            CommandId::IconCaptionLines => self.icon_caption_lines(&IconCaptionLines, window, cx),
            CommandId::Undo => self.undo(None, cx),
            CommandId::Redo => self.redo(cx),
            CommandId::AddToSidebar => self.add_to_sidebar(&AddToSidebar, window, cx),
            CommandId::AddToShelf => self.add_to_shelf(&AddToShelf, window, cx),
            CommandId::MoveShelfHere => self.move_shelf_here(&MoveShelfHere, window, cx),
            CommandId::CopyShelfHere => self.copy_shelf_here(&CopyShelfHere, window, cx),
            CommandId::ClearShelf => self.clear_shelf(&ClearShelf, window, cx),
            CommandId::UseViewAsDefaults => self.use_view_as_defaults(&UseViewAsDefaults, window, cx),
            CommandId::ResetFolderView => self.reset_folder_view(&ResetFolderView, window, cx),
            CommandId::ShowThemePicker => self.show_theme_picker(&ShowThemePicker, window, cx),
            CommandId::OpenSettings => crate::settings_window::open_for_folder(self.focused_folder(cx), cx),
            CommandId::EditSettings => crate::ui::edit_settings_file(cx),
            CommandId::Acknowledgements => crate::ui::open_acknowledgements(cx),
            CommandId::ShowSearch => self.show_search(&ShowSearch, window, cx),
            CommandId::SearchEverything => self.search_everything(&SearchEverything, window, cx),
            CommandId::SearchHome => self.search_home(&SearchHome, window, cx),
            CommandId::SaveSearch => self.save_search(&SaveSearch, window, cx),
            CommandId::EditSavedSearch => self.edit_saved_search(&EditSavedSearch, window, cx),
            CommandId::RemoveSavedSearch => self.remove_saved_search(&RemoveSavedSearch, window, cx),
            CommandId::ShowCommandPalette => {}
            CommandId::SearchReveal => {
                if let Some(search) = self.active_search(cx) {
                    search.update(cx, |search, cx| search.run_command(command, window, cx));
                }
            }
            CommandId::ShowFolderMenu => self.show_folder_menu(&ShowFolderMenu, window, cx),
            CommandId::ToggleActivity => {
                self.toggle_activity(window, cx);
            }
            CommandId::ShowActivityItems => self.show_activity_items(window, cx),
            CommandId::HideActivityItems if self.activity_open(cx) => self.activity_close_row(cx),
            CommandId::RevealActivityItem if self.activity_open(cx) => self.activity_reveal(window, cx),
            CommandId::HideActivityItems | CommandId::RevealActivityItem => {}
            CommandId::RemoveFromSidebar | CommandId::MoveFavoriteUp | CommandId::MoveFavoriteDown => {
                self.sidebar.update(cx, |sidebar, cx| sidebar.run_command(command, window, cx));
            }
            CommandId::Eject if self.sidebar.read(cx).focus_handle(cx).is_focused(window) => {
                self.sidebar.update(cx, |sidebar, cx| sidebar.run_command(command, window, cx));
            }
            CommandId::Eject => self.eject_shown(&Eject, window, cx),
            CommandId::AddProjectRoot => self.add_project_root(&crate::actions::AddProjectRoot, window, cx),
            CommandId::RemoveProjectRoot => self.remove_project_root(&crate::actions::RemoveProjectRoot, window, cx),
            CommandId::RefreshProjects => self.refresh_projects(&crate::actions::RefreshProjects, window, cx),
            CommandId::ReviewGitChanges => self.review_git_command(&crate::actions::ReviewGitChanges, window, cx),
            CommandId::Quit => operation_ui::quit(cx),
            CommandId::GoToTrash => self.go_to_trash(&GoToTrash, window, cx),
            CommandId::GoToRecents => self.go_to_recents(&GoToRecents, window, cx),
            CommandId::ConnectToServer => self.open_connect_sheet(window, cx),
            CommandId::Paste | CommandId::PasteMove | CommandId::NewFolder | CommandId::NewFile
                if self.pane().read(cx).folder().is_none() || self.pane().read(cx).in_trash() =>
            {
                self.refuse_folder_command(cx);
            }
            other => {
                if let Some(search) = self.active_search(cx) {
                    search.update(cx, |search, cx| search.run_command(other, window, cx));
                } else if self.pane().read(cx).folder().is_some() {
                    self.pane().update(cx, |pane, cx| pane.run_command(other, window, cx));
                }
            }
        }
    }

    fn render_picker(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let picker = self.picker.as_ref()?;
        let ui = cx.global::<Ui>();
        let theme = ui.theme.clone();
        let vim = ui.settings.keymap == crow_core::KeymapLayer::Vim;
        let (fg, muted, accent) = (theme.role("fg"), theme.role("fg-muted"), theme.role("accent"));
        let count = picker.choice.entries.len();
        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        let mut last_group = None;
        for (i, entry) in picker.choice.entries.iter().enumerate() {
            let group = entry.as_ref().map(|e| (e.source, e.variant));
            if let Some((source, variant)) = group
                && group != last_group
            {
                let kind = if variant == crow_theme::Variant::Light { "Light" } else { "Dark" };
                // The source is named only when there are two: with no index, "Dark" and "Light" say it all.
                let title = if source == crow_theme::Source::Index && picker.choice.index {
                    format!("Theme index · {kind}")
                } else {
                    kind.to_owned()
                };
                rows.push(
                    div()
                        .px_2()
                        .pt_2()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color(muted))
                        .child(title)
                        .into_any_element(),
                );
                last_group = group;
            }
            let label = picker.choice.label(i);
            let selected = i == picker.choice.cursor;
            rows.push(
                div()
                    .id(("theme", i))
                    .role(Role::ListBoxOption)
                    .aria_label(label.clone())
                    .aria_selected(selected)
                    .aria_position_in_set(i + 1)
                    .aria_size_of_set(count)
                    .when(selected, |r| r.aria_active_descendant())
                    .px_2()
                    .py(px(3.))
                    .rounded_md()
                    .text_color(color(fg))
                    .when(selected, |r| r.bg(active_selection(&theme)))
                    .on_click(cx.listener(move |this, _, _, cx| this.select_picker(i, cx)))
                    .child(label)
                    .into_any_element(),
            );
        }
        let mut context = "Sheet ThemePicker".to_owned();
        if vim {
            context.push_str(" vim");
        }
        let button = |id: &'static str, label: &'static str, primary: bool| {
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .px_3()
                .py_1()
                .rounded_md()
                .bg(color(if primary { accent } else { theme.role("surface-raised") }))
                .text_color(color(if primary { theme.role("on-accent") } else { fg }))
                .child(label)
        };
        let keep = keys::text(&crate::actions::SheetConfirm, KeyScope::ThemePicker, cx);
        let everywhere = keys::text(&ApplyThemeEverywhere, KeyScope::ThemePicker, cx);
        let hint = match (keep, everywhere, picker.choice.index) {
            (Some(keep), Some(everywhere), true) => format!(
                "{keep} keeps it for Crow. Apply to All Apps ({everywhere}) sets it for every app that reads the theme index."
            ),
            (_, _, true) => "Apply to All Apps sets it for every app that reads the theme index.".to_owned(),
            (..) => String::new(),
        };
        let index = picker.choice.index;
        Some(chrome::sheet(
            chrome::sheet_panel("theme-picker", SheetWidth::Compact, &theme)
                .aria_label("Theme")
                // keys::context_stack (KeyScope::Palette/ThemePicker) mirrors this.
                .key_context(context.as_str())
                .track_focus(&picker.focus)
                .on_action(cx.listener(|this, _: &MoveUp, _, cx| this.move_picker(-1, cx)))
                .on_action(cx.listener(|this, _: &MoveDown, _, cx| this.move_picker(1, cx)))
                .on_action(
                    cx.listener(|this, _: &crate::actions::SheetConfirm, window, cx| this.confirm_picker(window, cx)),
                )
                .on_action(
                    cx.listener(|this, _: &crate::actions::SheetCancel, window, cx| this.cancel_picker(window, cx)),
                )
                .on_action(cx.listener(Self::apply_everywhere))
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Theme"))
                .child(
                    div()
                        .id("theme-list")
                        .role(Role::ListBox)
                        .aria_label("Themes")
                        .max_h(px(380.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .children(rows),
                )
                .when(index, |panel| panel.child(div().text_size(px(12.)).text_color(color(muted)).child(hint)))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .when(index, |row| {
                            row.child(
                                button("theme-everywhere", "Apply to All Apps", false)
                                    .debug_selector(|| "theme-everywhere".into())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.apply_everywhere(&ApplyThemeEverywhere, window, cx)
                                    })),
                            )
                        })
                        .child(div().flex_1())
                        .child(
                            button("theme-cancel", "Cancel", false)
                                .on_click(cx.listener(|this, _, window, cx| this.cancel_picker(window, cx))),
                        )
                        .child(
                            button("theme-ok", "Choose", true)
                                .on_click(cx.listener(|this, _, window, cx| this.confirm_picker(window, cx))),
                        ),
                ),
            &theme,
            cx.global::<Ui>().feedback.mode,
            self.exit_fade.get(),
            cx.listener(|this, _, window, cx| this.cancel_picker(window, cx)),
        ))
    }
}

impl Render for CrowWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active = window.is_window_active();
        if active
            && !self.window_was_active
            && !self.bench
            && let Some(search) = self.pane().read(cx).saved_session()
        {
            search.update(cx, |search, cx| search.refresh_now(cx));
        }
        self.window_was_active = active;
        // A deferred focus assignment (a new item's rename, the filter handing off
        // to the list) must not take focus from an overlay opened in between: the
        // keys the overlay blocks would land in a field behind it. This is the same
        // rule the fuzzer's focus invariant checks.
        if !self.refocus_overlay {
            let surfaces = self.overlay_focus_surfaces(cx);
            if !surfaces.is_empty()
                && !self.activity_owns_focus(window, cx)
                && !surfaces.iter().any(|(_, handle)| Some(handle) == window.focused(cx).as_ref())
            {
                self.refocus_overlay = true;
                cx.defer_in(window, |this, window, cx| {
                    this.refocus_overlay = false;
                    let surfaces = this.overlay_focus_surfaces(cx);
                    if !surfaces.is_empty()
                        && !this.activity_owns_focus(window, cx)
                        && !surfaces.iter().any(|(_, handle)| Some(handle) == window.focused(cx).as_ref())
                    {
                        window.focus(&surfaces[0].1, cx);
                        cx.notify();
                    }
                });
            }
        }
        self.sync_info_target(window, cx);
        if crate::audio::current(window, cx).is_some() {
            crate::audio::check(&self.shown_audio(window, cx), window, cx);
        }
        let ui = cx.global::<Ui>();
        let theme = ui.theme.clone();
        let show_preview = self.info.read(cx).visible();
        let (font, font_size) = (ui_font(&ui.settings.font_family), ui.settings.font_size);
        let title = self.window_title(cx);
        // The single-folder views share the preview column; column view has its own.
        let mode = self.pane().read(cx).mode();
        let list_view = mode != ViewMode::Columns || self.tabs.active().other().is_some();
        window.set_window_title(&title);
        let band_mode = cx.global::<Ui>().feedback.mode;
        let search_open = self.search.is_some();
        if search_open != self.last_search_open {
            self.last_search_open = search_open;
            self.search_motion =
                (band_mode != crow_core::motion::Effective::Off).then(|| (search_open, crate::clock::now()));
        }
        if self.search_motion.is_some() || self.title_slide(band_mode, crate::clock::now()).1 {
            window.request_animation_frame();
        }
        let tab_now = crate::clock::now();
        self.track_tabs(cx.global::<Ui>().feedback.mode, tab_now, cx);
        if !self.tab_motions.is_empty() {
            window.request_animation_frame();
        }
        let tab_bar = (self.tabs.len() > 1).then(|| self.render_tab_bar(cx));
        let pane = self.pane().read(cx);
        let (current, loaded) = pane.sidebar_location(cx);
        let active_saved = pane.location().saved_query_id().cloned();
        self.sidebar.update(cx, |s, cx| {
            s.sync_current(current, loaded, cx);
            s.set_active_saved(active_saved, cx);
        });
        let sidebar_focused = self.sidebar.read(cx).focus_handle(cx).is_focused(window);
        if self.pane().read(cx).sidebar_walk() && !sidebar_focused {
            self.pane().update(cx, |pane, _| pane.end_sidebar_walk());
        }
        if crate::plugins::has_sidebar(cx) {
            let walking = self.pane().read(cx).sidebar_walk() && sidebar_focused;
            let (dir, revision, dirs) = self.pane().read(cx).sidebar_plugin_dirs(walking, cx);
            self.sidebar.update(cx, |s, cx| s.set_plugin_dirs(dir, dirs, revision, cx));
        }
        let active_search = self.active_search(cx);
        self.side_panes.layout(
            window.viewport_size().width,
            cx.global::<Ui>().settings.window.sidebar_width,
            self.info.read(cx).preferred_width,
            show_preview && active_search.is_none() && mode == ViewMode::Gallery,
        );
        let title_bar = self.render_title_bar(&title, window, cx);
        let translucent = cx.global::<Ui>().translucent;
        let floating = cx.global::<Ui>().settings.sidebar_style == crow_core::SidebarStyle::FloatingPanel;
        let left_look = self.left_look(cx);
        if left_look.is_none() {
            self.left_slide = None;
        } else {
            window.request_animation_frame();
        }
        let sidebar_drawn =
            !cx.global::<Ui>().sidebar_hidden || left_look.is_some_and(|look| look.width > 0.0 || look.overlay);
        let shelf = sidebar_drawn.then(|| self.render_shelf(&theme, cx)).flatten();
        let sidebar = sidebar_drawn.then(|| {
            let tone = if translucent {
                // See-through enough for the blurred desktop to read, solid enough for the labels.
                color_alpha(theme.role("bg-inset"), crate::style::TRANSLUCENT_SIDEBAR_ALPHA)
            } else {
                color(theme.role("bg-inset"))
            };
            div()
                .relative()
                .h_full()
                .flex_none()
                .w(self.side_panes.left_width())
                .flex()
                .flex_col()
                .bg(tone)
                .child(
                    // The traffic lights' strip: it moves the window like the toolbar does.
                    div()
                        .relative()
                        .h(px(BAND_HEIGHT))
                        .flex_none()
                        .w_full()
                        .child(div().absolute().top(px(12.)).right(px(8.)).child(chrome::sidebar_toggle(
                            "hide-left-sidebar",
                            "Hide Left Sidebar",
                            icons::Glyph::SidebarLeft,
                            &ToggleSidebar,
                            &theme,
                            cx,
                        )))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_, event: &gpui::MouseDownEvent, window, cx| {
                                let effects = crate::effects::effects(cx);
                                if event.click_count > 1 {
                                    effects.titlebar_double_click(window);
                                } else {
                                    effects.start_window_move(window);
                                }
                            }),
                        ),
                )
                .child(if floating {
                    // One rounded, bordered panel lifted off the column, holding the rows and the shelf.
                    div()
                        .flex_1()
                        .min_h_0()
                        .mx(px(8.))
                        .mb(px(8.))
                        .rounded(px(14.))
                        .border_1()
                        .border_color(crate::style::hairline(&theme))
                        .bg(color(theme.role("bg")))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .child(div().flex_1().min_h_0().w_full().child(self.sidebar.clone()))
                        .children(shelf)
                        .into_any_element()
                } else {
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .flex()
                        .flex_col()
                        .child(div().flex_1().min_h_0().w_full().child(self.sidebar.clone()))
                        .children(shelf)
                        .into_any_element()
                })
                .child(side_panes::splitter(side_panes::Side::Left, &self.side_panes.left_focus, &theme))
                // One unbroken divider from the top of the window to the bottom, drawn over the
                // column's edge so the sidebar keeps its width.
                .child(div().absolute().top_0().bottom_0().right_0().w(px(1.)).bg(crate::style::hairline(&theme)))
        });
        // While it slides, the column keeps its width inside a clip that grows or shrinks (Low
        // fades it without moving anything), like the right column.
        let sidebar = sidebar.map(|column| match left_look {
            Some(look) => {
                let width = self.side_panes.left_width();
                let column = div().w(width).h_full().flex_none().opacity(look.opacity.max(0.35)).child(column);
                if look.overlay {
                    div().absolute().top_0().left_0().bottom_0().w(width).child(column).into_any_element()
                } else {
                    div().h_full().flex_none().overflow_hidden().w(width * look.width).child(column).into_any_element()
                }
            }
            None => column.into_any_element(),
        });
        let search_preview = active_search.as_ref().and_then(|search| search.read(cx).preview_parts());
        let narrow = window.viewport_size().width < NARROW_SEARCH;
        // A narrow search hides the column by default; ⌘I or ⇧⌘P still opens it.
        let explicit = self.info.read(cx).explicit();
        let mode_now = cx.global::<Ui>().feedback.mode;
        let slide = self.pane_slide.and_then(|slide| {
            crow_core::motion::progress(
                mode_now,
                slide.started,
                crate::clock::now(),
                crow_core::motion::ms::PANE_SLIDE,
                crow_core::motion::ms::LOW_IN,
            )
            .map(|t| slide_look(mode_now, slide.opening, t))
        });
        if slide.is_none() {
            self.pane_slide = None;
        } else {
            window.request_animation_frame();
        }
        // While a hide is still moving, the column is drawn though the setting is off.
        let sliding_out = slide.is_some() && !show_preview;
        // Activity needs no item, so it shows in every view, with or without a search.
        let activity_tab = (show_preview || sliding_out) && self.info.read(cx).tab() == InfoTab::Activity;
        let activity_body = activity_tab.then(|| self.render_activity(window, cx).into_any_element());
        let preview: Option<gpui::AnyElement> = if !show_preview && !sliding_out {
            None
        } else if active_search.is_some() {
            let target = if narrow && !explicit {
                None
            } else if activity_tab {
                Some((None, None))
            } else {
                search_preview.map(|(entry, preview)| (Some(entry), preview))
            };
            target.map(|(entry, preview)| {
                let column = self.render_preview_pane(entry.as_ref(), preview.as_ref(), activity_body, &theme, cx);
                if narrow {
                    // Search has no narrow mode: float the column over the results
                    // instead of squeezing their scope row and header into a sliver.
                    column.absolute().top_0().right_0().bottom_0().bg(color(theme.role("bg"))).into_any_element()
                } else {
                    column.into_any_element()
                }
            })
        } else if list_view || activity_tab {
            Some(self.render_preview(activity_body, cx).into_any_element())
        } else {
            None
        };
        let preview = match (preview, slide) {
            (Some(column), Some(look)) if active_search.is_none() || !narrow => {
                let width = f32::from(self.side_panes.right_width());
                let column = div().w(px(width)).h_full().flex_none().opacity(look.opacity).child(column);
                Some(if look.overlay {
                    div().absolute().top_0().right_0().bottom_0().w(px(width)).child(column).into_any_element()
                } else {
                    div()
                        .h_full()
                        .flex_none()
                        .overflow_hidden()
                        .w(px(width * look.width))
                        .child(column)
                        .into_any_element()
                })
            }
            (preview, _) => preview,
        };
        // The list gives way by the column's animated share of the width.
        let preview_share = slide.map_or(1.0, |look| if look.overlay { 0.0 } else { look.width });
        let path_bar = self.render_bottom_bar(window, cx);
        // Close a tip whose reason is gone: hints off, another window owns it, or a
        // blocking state started (rename, drag, overlay, activity).
        if self.tip.is_some()
            && (self.tip_blocked(cx)
                || cx.global::<Ui>().settings.tips_muted()
                || crate::tips::owner(cx) != Some(cx.entity_id()))
        {
            self.tip = None;
            self.pane().update(cx, |pane, cx| pane.set_tip_inset(false, cx));
            crate::tips::closed(cx.entity_id(), cx);
        }
        let tip = match self.tip {
            Some(id) => crate::tips::key_text(id, cx).map(|key| {
                crate::tips::render_tip(
                    id,
                    key,
                    &theme,
                    f32::from(window.viewport_size().width),
                    cx.global::<Ui>().feedback.mode,
                    cx.listener(|this, _, _, cx| this.close_tip(cx)),
                    cx.listener(|this, _, _, cx| this.mute_tips(cx)),
                )
            }),
            None => None,
        };
        // A closed overlay's last picture is lent back to its slot for this render
        // (`motion_ui::lend`) and fades out; it takes no input.
        let (mode, now) = (cx.global::<Ui>().feedback.mode, crate::clock::now());
        // Leaving pictures are drawn under the live overlays, so a new sheet's
        // buttons are never covered by an old panel that is still fading.
        let mut behind: Vec<gpui::AnyElement> = Vec::new();
        macro_rules! lend {
            ($field:ident, $render:expr) => {{
                match crate::motion_ui::lend(&mut self.$field, &mut self.exits.$field, mode, now) {
                    None => $render.map(IntoElement::into_any_element),
                    Some(loan) => {
                        self.exit_fade.set(Some(loan.fade));
                        let out = $render;
                        self.exit_fade.set(None);
                        crate::motion_ui::reclaim(&mut self.$field, &mut self.exits.$field, loan);
                        behind.extend(out.map(IntoElement::into_any_element));
                        None
                    }
                }
            }};
        }
        let sheet = lend!(sheet, self.render_sheet(window, cx));
        let picker = lend!(picker, self.render_picker(cx));
        let git_review = lend!(git_review, self.render_git_review(window, cx));
        let column_picker = lend!(column_picker, self.render_column_picker(window, cx));
        let tag_picker = lend!(tag_picker, self.render_tag_picker(cx));
        let palette = lend!(palette, self.render_palette(window, cx));
        let app_chooser = lend!(app_chooser, self.render_app_chooser(window, cx));
        let tag_editor = lend!(tag_editor, self.render_tag_editor(window, cx));
        let connect_sheet = lend!(connect_sheet, self.render_connect_sheet(window, cx));
        if !behind.is_empty() {
            window.request_animation_frame();
        }
        self.advance_split_motion(window, cx);
        let center: gpui::AnyElement = match &self.search {
            Some(search) => div().flex_1().min_w_0().h_full().child(search.clone()).into_any_element(),
            None => {
                let mut width = window.viewport_size().width - self.side_panes.left_width() * self.left_share(cx);
                if preview.is_some() {
                    width -= self.side_panes.right_width() * preview_share;
                }
                self.render_browsers(width, cx)
            }
        };
        div()
            .id("crow")
            .role(Role::Application)
            .aria_label("Crow")
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    this.resize_pair(event.position.x, cx);
                    this.drag_side_pane(event.position.x, cx);
                } else {
                    this.finish_side_pane_resize(cx);
                }
                if cx.has_active_drag() {
                    for browser in this.tabs.active().iter() {
                        browser.update(cx, |pane, cx| pane.update_drag_target(event.position, cx));
                    }
                }
                this.drag_pointer_moved(event.position, window, cx);
            }))
            .on_modifiers_changed(cx.listener(|this, _, window, cx| this.drag_modifiers_changed(window, cx)))
            .on_file_drop_exit(cx.listener(|this, _, window, cx| this.drag_cancelled(window, cx)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| this.drop_external(paths, window, cx)))
            .on_drop(
                cx.listener(|this, selection: &DraggedSelection, window, cx| {
                    this.drop_selection(selection, window, cx)
                }),
            )
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.finish_side_pane_resize(cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| this.finish_side_pane_resize(cx)))
            // keys::context_stack (KeyScope::Window) mirrors this; every overlay nests under it.
            .key_context("Crow")
            .on_action(cx.listener(Self::run_plugin_command))
            .on_action(cx.listener(Self::apply_plugin_command_result))
            .on_action(cx.listener(Self::toggle_split))
            .on_action(cx.listener(Self::focus_other_pane))
            .on_action(cx.listener(Self::swap_panes))
            .on_action(cx.listener(Self::open_on_right))
            .on_action(cx.listener(Self::copy_to_other_pane))
            .on_action(cx.listener(Self::move_to_other_pane))
            .on_action(cx.listener(Self::new_tab))
            .on_action(cx.listener(Self::new_window))
            .on_action(cx.listener(Self::minimize))
            .on_action(cx.listener(Self::zoom))
            .on_action(cx.listener(Self::empty_trash))
            .on_action(cx.listener(Self::add_to_shelf))
            .on_action(cx.listener(Self::move_shelf_here))
            .on_action(cx.listener(Self::copy_shelf_here))
            .on_action(cx.listener(Self::clear_shelf))
            .on_action(cx.listener(Self::keyboard_shortcuts))
            .on_action(cx.listener(Self::close_tab))
            .on_action(cx.listener(Self::reopen_closed_tab))
            .on_action(cx.listener(Self::next_tab))
            .on_action(cx.listener(Self::previous_tab))
            .on_action(cx.listener(Self::switch_focus))
            .on_action(cx.listener(Self::toggle_hidden))
            .on_action(cx.listener(Self::toggle_preview))
            .on_action(cx.listener(Self::toggle_fit_preview_text))
            .on_action(cx.listener(Self::scroll_preview_down))
            .on_action(cx.listener(Self::scroll_preview_up))
            .on_action(cx.listener(Self::play_pause_preview))
            .on_action(cx.listener(|this, _: &crate::actions::SkipPreviewForward, window, cx| {
                this.skip_preview(true, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &crate::actions::SkipPreviewBack, window, cx| {
                    this.skip_preview(false, window, cx)
                }),
            )
            .on_action(cx.listener(Self::cycle_right_sidebar))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(Self::show_info))
            .when(crate::git::provider_enabled(cx), |root| {
                root.on_action(cx.listener(Self::review_git_command))
                    .on_action(cx.listener(Self::show_git_diff))
                    .on_action(cx.listener(Self::add_project_root))
                    .on_action(cx.listener(Self::remove_project_root))
                    .on_action(cx.listener(Self::refresh_projects))
            })
            .when(list_view && self.search.is_none(), |root| root.on_action(cx.listener(Self::choose_list_columns)))
            .on_action(cx.listener(Self::calculate_folder_sizes))
            .on_action(cx.listener(Self::open_parent))
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::go_to_trash))
            .on_action(cx.listener(|this, _: &ConnectToServer, window, cx| this.open_connect_sheet(window, cx)))
            .on_action(cx.listener(|this, _: &StopConnecting, _, cx| {
                this.cancel_connect(cx);
            }))
            .on_action(cx.listener(Self::go_to_recents))
            .on_action(cx.listener(Self::go_forward))
            .on_action(cx.listener(Self::go_to_folder))
            .on_action(cx.listener(Self::edit_path))
            .when(self.pane().read(cx).folder().is_none(), |root| {
                root.on_action(
                    cx.listener(|this, _: &crate::actions::PasteFiles, _, cx| this.refuse_folder_command(cx)),
                )
                .on_action(
                    cx.listener(|this, _: &crate::actions::PasteMoveFiles, _, cx| this.refuse_folder_command(cx)),
                )
                .on_action(cx.listener(|this, _: &crate::actions::NewFolder, _, cx| this.refuse_folder_command(cx)))
                .on_action(cx.listener(|this, _: &crate::actions::NewFile, _, cx| this.refuse_folder_command(cx)))
            })
            .on_action(cx.listener(Self::path_edit_go))
            .on_action(cx.listener(|this, _: &PathHover, _, cx| {
                this.path_hovered = true;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &PathUnhover, _, cx| {
                this.path_hovered = false;
                cx.notify();
            }))
            .when(self.pane().read(cx).folder().is_some(), |root| {
                root.on_action(cx.listener(Self::view_as_icons))
                    .on_action(cx.listener(Self::view_as_list))
                    .on_action(cx.listener(Self::view_as_columns))
                    .on_action(cx.listener(Self::view_as_gallery))
                    .on_action(cx.listener(Self::view_as_space))
                    .on_action(cx.listener(Self::show_space_used))
                    .on_action(cx.listener(Self::stop_scan))
            })
            .on_action(cx.listener(Self::icon_size_compact))
            .on_action(cx.listener(Self::icon_size_standard))
            .on_action(cx.listener(Self::icon_size_large))
            .on_action(cx.listener(Self::icon_caption_off))
            .on_action(cx.listener(Self::icon_caption_lines))
            .on_action(cx.listener(|this, _: &crate::actions::Undo, _, cx| this.undo(None, cx)))
            .on_action(cx.listener(|this, _: &crate::actions::Redo, _, cx| this.redo(cx)))
            .on_action(cx.listener(|this, _: &crate::actions::CancelOperation, window, cx| {
                // Esc stops a running operation first; with none, it closes an open search
                // from wherever focus is (the sidebar, say).
                if cx.global::<Operations>().has_active() {
                    operations::cancel_active(cx);
                } else if this.cancel_connect(cx) {
                    // Esc stopped waiting for a server; the next one does the rest.
                } else if let Some(search) = &this.search
                    && search.update(cx, |search, cx| {
                        let closed = search.close_skipped();
                        if closed {
                            cx.notify();
                        }
                        closed
                    })
                {
                    // Esc closed the skipped list; the next one closes search.
                } else if this.search.is_none() && this.pane().read(cx).focus_handle().is_focused(window) {
                    // Nothing else wants Escape. A Vim mark waiting for its letter is a
                    // sequence in progress, so Escape cancels it before it deselects,
                    // as Vim's Esc does. Otherwise clear the list's highlight, as a
                    // click on empty space does. Filter and rename fields have their own
                    // deeper Escape bindings, and search is handled above.
                    let pane = this.pane().clone();
                    // A type-to-select run owns Escape first: dismiss its query, keep the
                    // selection, as Finder does.
                    let consumed = pane.update(cx, |pane, cx| pane.cancel_type_select(cx));
                    if !consumed && !pane.update(cx, |pane, cx| pane.cancel_pending(cx)) {
                        // A running Space scan stops first; the next Esc leaves Space.
                        if pane.update(cx, |pane, cx| pane.cancel_space_scan(cx)) {
                            this.notify_views(cx);
                            return;
                        }
                        // Space is a temporary look: Esc puts the folder's own view back first.
                        if pane.update(cx, |pane, cx| pane.exit_space(cx)) {
                            this.notify_views(cx);
                            return;
                        }
                        pane.update(cx, |pane, cx| {
                            pane.clear_selection(cx);
                        });
                        // Escape also ends the cut mark; the clipboard itself stays,
                        // so Cmd-V still moves the cut items.
                        if let Some(clipboard) = &mut cx.global_mut::<Operations>().clipboard {
                            clipboard.marked = false;
                        }
                        this.notify_views(cx);
                    }
                } else {
                    this.close_search(window, cx);
                }
            }))
            .on_action(cx.listener(Self::add_to_sidebar))
            .on_action(cx.listener(Self::eject_shown))
            .on_action(cx.listener(Self::use_view_as_defaults))
            .on_action(cx.listener(Self::reset_folder_view))
            .on_action(cx.listener(Self::show_theme_picker))
            .on_action(cx.listener(|this, _: &crate::actions::OpenSettings, _, cx| {
                crate::settings_window::open_for_folder(this.focused_folder(cx), cx);
            }))
            .on_action(cx.listener(|_, _: &crate::actions::Acknowledgements, _, cx| {
                crate::ui::open_acknowledgements(cx);
            }))
            .on_action(cx.listener(Self::show_palette))
            .on_action(cx.listener(Self::show_search))
            .on_action(cx.listener(Self::search_everything))
            .on_action(cx.listener(Self::search_home))
            .on_action(cx.listener(Self::save_search))
            .on_action(cx.listener(Self::edit_saved_search))
            .on_action(cx.listener(Self::remove_saved_search))
            .on_action(cx.listener(Self::show_folder_menu))
            .on_action(cx.listener(|this, _: &crate::actions::ToggleActivity, window, cx| {
                this.toggle_activity(window, cx);
            }))
            // The menu and palette reach Activity's rows from wherever focus is.
            .on_action(cx.listener(|this, _: &crate::actions::ShowActivityItems, window, cx| {
                this.show_activity_items(window, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::actions::HideActivityItems, _, cx| {
                if this.activity_open(cx) {
                    this.activity_close_row(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::actions::RevealActivityItem, window, cx| {
                if this.activity_open(cx) {
                    this.activity_reveal(window, cx);
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            // Translucent: the window shows the blurred desktop, so every part but the
            // sidebar column paints itself solid.
            .when(!translucent, |root| root.bg(color(theme.role("bg"))))
            .text_color(color(theme.role("fg")))
            .font_family(font)
            .text_size(px(font_size))
            .child(
                // Finder's layout: the sidebar is a full-height column (the traffic lights sit
                // at its top) and the toolbar, tabs, folder and path bar share the column to its right.
                div().relative().flex_1().min_h_0().w_full().flex().children(sidebar).child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .bg(color(theme.role("bg")))
                        .child(title_bar)
                        .children(tab_bar)
                        .child(div().relative().flex_1().min_h_0().flex().child(center).children(preview))
                        .child(path_bar),
                ),
            )
            .children(tip)
            .children(behind)
            .children(sheet)
            .children(picker)
            .children(git_review)
            .children(column_picker)
            .children(tag_picker)
            .children(palette)
            .children(app_chooser)
            .children(tag_editor)
            .children(connect_sheet)
    }
}

impl CrowWindow {
    /// The focused folder of the active tab, for Settings' Use Current Folder.
    pub fn focused_folder(&self, cx: &App) -> PathBuf {
        self.pane().read(cx).current_dir(cx)
    }
}

#[cfg(any(test, feature = "fuzz"))]
impl CrowWindow {
    /// The selectors a fuzzer can click in this window, in render order. Views
    /// cap their row lists; the runner drops selectors that are not laid out.
    pub fn debug_selectors(&self, cx: &App) -> Vec<String> {
        let mut out = vec![
            "toolbar".to_owned(),
            "toolbar-folder-menu".to_owned(),
            "toolbar-go-to".to_owned(),
            "toolbar-search".to_owned(),
            "path-bar".to_owned(),
        ];
        out.extend(self.pane().read(cx).debug_selectors(cx));
        out.extend(self.sidebar.read(cx).debug_selectors(cx));
        if cx.global::<Ui>().settings.show_preview {
            out.push("preview".to_owned());
        }
        if let Some(search) = &self.search {
            out.extend(search.read(cx).debug_selectors(cx));
        }
        if self.palette.is_some() {
            out.push("palette-commands-token".to_owned());
            out.push("palette-empty".to_owned());
        }
        if self.sheet.is_some() {
            out.extend(["sheet-panel", "sheet-scrim", "sheet-confirm", "sheet-cancel"].map(str::to_owned));
        }
        match &self.sheet {
            Some(Sheet::Conflict { .. }) => {
                out.extend((0..3).map(|value| format!("conflict-choice-{value}")));
                out.push("conflict-all".to_owned());
            }
            Some(Sheet::SavedQuery(_)) => out.extend(
                [
                    "saved-query-form",
                    "saved-exclusions-configured",
                    "saved-exclusions-everything",
                    "saved-hidden-enter",
                    "saved-hidden-include",
                    "saved-match-all",
                    "saved-match-contents",
                    "saved-match-names",
                    "saved-scope-folder",
                    "saved-scope-home",
                    "saved-scope-this-mac",
                    "saved-remove",
                    "saved-cancel",
                    "saved-save",
                ]
                .map(str::to_owned),
            ),
            Some(Sheet::BatchRename(_)) => out.extend(
                [
                    "batch-rename",
                    "batch-rule-replace",
                    "batch-rule-add",
                    "batch-rule-number",
                    "batch-keep-extension",
                    "batch-cancel",
                    "batch-rename-submit",
                    "batch-preview-0",
                    "batch-preview-1",
                ]
                .map(str::to_owned),
            ),
            Some(Sheet::Onboarding { .. }) => out.extend(["onboarding-no", "onboarding-show"].map(str::to_owned)),
            _ => {}
        }
        if self.app_chooser.is_some() {
            out.extend((0..6).map(|index| format!("app-chooser-row-{index}")));
        }
        if self.tag_editor.is_some() {
            out.extend((0..8).map(|index| format!("tag-line-{index}")));
            out.extend(["tag-editor-cancel", "tag-editor-done"].map(str::to_owned));
        }
        if self.connect_sheet.is_some() {
            out.extend((0..8).map(|index| format!("server-row-{index}")));
            out.extend(["server-add", "server-remove", "connect-cancel", "connect-submit"].map(str::to_owned));
        }
        if self.tag_picker.is_some() {
            out.extend((0..8).map(|index| format!("tag-toggle-{index}")));
            out.extend(["tags-clear", "tags-cancel", "tags-done"].map(str::to_owned));
        }
        if self.column_picker.is_some() {
            out.extend((0..8).map(|index| format!("column-toggle-{index}")));
            out.extend(["columns-default", "columns-cancel", "columns-done"].map(str::to_owned));
        }
        if self.git_review.is_some() {
            out.extend((0..2).map(|index| format!("git-review-scope-{index}")));
            out.extend((0..6).map(|index| format!("git-review-row-{index}")));
        }
        if self.activity_open(cx) {
            out.extend(["activity", "activity-empty-trash"].map(str::to_owned));
            let mut controls: Vec<_> = self.activity_controls.keys().map(|(name, id)| format!("{name}-{id}")).collect();
            controls.sort();
            out.extend(controls);
        }
        if self.picker.is_some() {
            out.push("theme-list".to_owned());
        }
        if self.tip.is_some() {
            out.extend(["tip", "tip-got-it"].map(str::to_owned));
        }
        out
    }

    /// Whether a text field has focus, so the fuzzer types instead of pressing keys.
    pub fn text_focused(&self, window: &Window, cx: &App) -> bool {
        if let Some(palette) = &self.palette {
            return palette.input.read(cx).focus_handle(cx).is_focused(window);
        }
        if let Some(edit) = &self.path_edit {
            return edit.input.read(cx).focus_handle(cx).is_focused(window);
        }
        if let Some(sheet) = &self.connect_sheet {
            return sheet.input.read(cx).focus_handle(cx).is_focused(window);
        }
        match &self.sheet {
            Some(Sheet::SavedQuery(form)) => {
                return [&form.name, &form.root, &form.text, &form.kind, &form.days, &form.tags]
                    .into_iter()
                    .any(|input| input.read(cx).focus_handle(cx).is_focused(window));
            }
            Some(Sheet::BatchRename(sheet)) => {
                return [&sheet.find, &sheet.replace, &sheet.add, &sheet.base, &sheet.start, &sheet.padding]
                    .into_iter()
                    .any(|input| input.read(cx).focus_handle(cx).is_focused(window));
            }
            _ => {}
        }
        if let Some(search) = &self.search {
            return search.read(cx).input_focused(window, cx);
        }
        self.pane().read(cx).text_focused(window, cx)
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// The folder the window shows, for the fuzz runner's jail check.
    #[cfg(feature = "fuzz")]
    pub fn current_dir(&self, cx: &App) -> PathBuf {
        self.pane().read(cx).current_dir(cx)
    }

    /// Bring the window back to the fuzz tree after a typed path or palette row
    /// left it.
    #[cfg(feature = "fuzz")]
    pub fn navigate_to(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let pane = self.pane().clone();
        pane.update(cx, |pane, cx| pane.navigate(dir, cx));
    }

    /// The active pane's listing, for the fuzz runner's deep check. The runner
    /// compares it to `read_dir` on a background thread.
    #[cfg(feature = "fuzz")]
    pub fn listing_snapshot(&self, cx: &App, root: Option<&std::path::Path>) -> Vec<(PathBuf, Vec<String>, bool)> {
        self.pane().read(cx).listing_snapshot(cx, root)
    }

    /// Bounds for a generated selector, from the views' layout state. Fixed
    /// chrome selectors go through `debug_bounds` in the runner instead.
    pub fn debug_selector_bounds(&self, selector: &str, cx: &App) -> Option<gpui::Bounds<gpui::Pixels>> {
        if let Some(index) = selector.strip_prefix("sidebar-").and_then(|index| index.parse().ok()) {
            return self.sidebar.read(cx).debug_row_bounds(index, cx);
        }
        self.pane().read(cx).debug_selector_bounds(selector, cx)
    }

    /// Whether any tab is still settling (loading, building rows, reconciling) or
    /// an operation is running; `fuzz::settle` waits on this.
    pub fn is_busy(&self, cx: &App) -> bool {
        self.all_panes().any(|pane| pane.read(cx).is_settling(cx))
            || cx.global::<crate::operations::Operations>().is_settling()
    }

    /// The H1 invariants. Cursor/selection rows, focus and modals are checked
    /// after every step; `deep` adds the listing = disk check, which belongs
    /// after a settle (the watcher may still be delivering a change).
    /// The runner adds the panic and error-log checks around each step.
    /// "The rename field exists only while renaming" needs no check: the field
    /// lives inside `Pane::renaming`.
    pub fn check_invariants(
        &self,
        window: &Window,
        cx: &App,
        deep: bool,
        root: Option<&std::path::Path>,
    ) -> Vec<crate::fuzz::Violation> {
        self.check_invariants_with_focus(window, cx, deep, root, true)
    }

    /// The H1 invariants. `focus_required` is false for an inactive window: it
    /// has no focused element by design while another window is key, and the
    /// live runner checks every browser window.
    pub fn check_invariants_with_focus(
        &self,
        window: &Window,
        cx: &App,
        deep: bool,
        root: Option<&std::path::Path>,
        focus_required: bool,
    ) -> Vec<crate::fuzz::Violation> {
        use crate::fuzz::Violation;
        let mut out = Vec::new();
        // First: the runner reports only the first violation, and a refused
        // operation outside the fuzz tree matters more than what follows from it.
        for path in &cx.global::<crate::operations::Operations>().refused {
            out.push(Violation::new("jail", format!("an operation tried to touch {}", path.display())));
        }
        // A listing is only expected to match disk once loading and operations
        // have finished; the runner's Settle step waits for that.
        let busy = self.is_busy(cx);
        let active = self.tabs.active_index();
        for (index, pane) in
            self.tabs.iter().enumerate().flat_map(|(i, (_, panes))| panes.iter().map(move |pane| (i, pane)))
        {
            let pane = pane.read(cx);
            for violation in pane.invariant_violations(cx) {
                out.push(Violation::new(violation.check, format!("tab {index}: {}", violation.detail)));
            }
            // Only the active tab's folders are shown; an inactive tab's listing
            // may lag behind a change made in another tab.
            if deep && !busy && index == active {
                for violation in pane.listing_violations(cx, root) {
                    out.push(Violation::new(violation.check, format!("tab {index}: {}", violation.detail)));
                }
            }
        }
        if deep
            && !busy
            && let Some(search) = &self.search
        {
            out.extend(search.read(cx).disk_violations(cx, !cx.global::<crate::operations::Operations>().disk_churn));
        }

        match window.focused(cx) {
            // Only the active window's focus is user-visible. GPUI keeps a
            // deactivated window's `focus` handle, so an inactive window can
            // still name a surface that has since closed (H4 batch 4 C2).
            Some(_) if !focus_required => {}
            Some(focused) => {
                // The topmost focus-owning overlay decides where focus must be. Tips do
                // not take focus, and the native context menu is not a GPUI overlay.
                let mut allowed = self.overlay_focus_surfaces(cx);
                if allowed.is_empty() {
                    let pane = self.pane().read(cx);
                    let sidebar = self.sidebar.read(cx);
                    allowed.push(("pane", pane.focus_handle().clone()));
                    if self.sidebar_takes_focus(cx) {
                        allowed.push(("sidebar", sidebar.debug_focus_handle(cx)));
                    }
                    // A saved search or tag destination fills the center with its own session.
                    if let Some(session) = pane.saved_session() {
                        let session = session.read(cx);
                        allowed.push(("saved search field", session.input_focus_handle(cx)));
                        allowed.push(("saved search results", session.results_focus_handle()));
                    }
                    for text in pane.text_focus_handles(cx) {
                        allowed.push(("pane text field", text));
                    }
                    let controls = self.info.read(cx).control_focus_handles();
                    allowed.extend(controls.iter().cloned().map(|focus| ("info control", focus)));
                    // The bottom bar's path field (⌘L) is a focus surface of its own.
                    if let Some(edit) = &self.path_edit {
                        allowed.push(("path field", edit.input.read(cx).focus_handle(cx)));
                    }
                }
                if !self.activity_owns_focus(window, cx) && !allowed.iter().any(|(_, handle)| handle == &focused) {
                    let surface = allowed.first().map_or("expected", |(name, _)| name);
                    out.push(Violation::new(
                        "focus",
                        format!(
                            "focus is outside the {surface} surface (active={}, {focused:?})",
                            window.is_window_active()
                        ),
                    ));
                }
            }
            None => {
                if let Some(violation) = missing_focus_violation(focus_required) {
                    out.push(violation);
                    return out;
                }
            }
        }

        if self.palette.is_some() && self.picker.is_some() {
            out.push(Violation::new("overlay", "the palette and the theme picker are both open"));
        }

        out.extend(crate::fuzz::a11y_violations(window, "a11y"));
        // Panels slide in and out, so the layout is only judged at rest: after a settle.
        if deep && !busy {
            out.extend(crate::fuzz::layout_violations(window));
            if self.left_look(cx).is_none() {
                out.extend(crate::fuzz::sidebar_toggle_violations(window, cx.global::<Ui>().sidebar_hidden));
            }
            out.extend(self.sidebar.read(cx).project_violations(cx));
        }
        out
    }
}

/// A window with no focused element is only a violation when focus is required:
/// an inactive window has none by design while another window is key.
#[cfg(any(test, feature = "fuzz"))]
fn missing_focus_violation(focus_required: bool) -> Option<crate::fuzz::Violation> {
    focus_required.then(|| crate::fuzz::Violation::new("focus", "nothing is focused"))
}

mod activity_rows;
mod app_chooser;
pub(crate) mod batch_rename;
pub(crate) mod column_picker;
mod connect;
pub(crate) mod git_review;
pub(crate) mod operation_ui;
mod palette_view;
mod path_edit;
pub(crate) mod saved_query_form;
pub(crate) mod shelf;
pub(crate) mod side_panes;
mod split;
mod tag_editor;
pub(crate) use app_chooser::open_with;
mod tag_picker;

/// A toolbar button's click as a small square to point a popover at: the button itself
/// when it was pressed from the keyboard, the pointer otherwise.
fn click_anchor(event: &gpui::ClickEvent) -> gpui::Bounds<gpui::Pixels> {
    match event {
        gpui::ClickEvent::Keyboard(event) => event.bounds,
        _ => gpui::Bounds::centered_at(event.position(), gpui::size(px(24.), px(24.))),
    }
}

#[cfg(test)]
mod tests;
