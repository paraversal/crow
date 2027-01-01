//! Every side effect that escapes Crow's process, behind one seam.
//!
//! Production installs [`SystemEffects`], which calls the AppKit and `open(1)`
//! code unchanged. Tests and the fuzzer install [`RecordingEffects`], which
//! records each call and answers from a script, so no app launches, no sound
//! plays and the user's pasteboard and Trash are never touched.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use crow_macos::{
    AudioStatus, ComboDrag, ContextMenuEntry, MountError, OpenWithApp, OpenWithApps, QuickLookKey, Sound, SpotlightHit,
};
use gpui::{App, Bounds, Global, Pixels, Window};

/// One method per escaping effect. `Send + Sync` so background tasks (opening a
/// config file, ejecting a disk, Spotlight) can hold the same seam.
pub trait Effects: Send + Sync {
    /// Open `path` in the app that owns it, like a double-click (`open path`).
    fn open_path(&self, path: &Path) -> Result<(), String>;
    /// Open `path` in the default text editor (`open -t path`).
    fn open_text(&self, path: &Path) -> Result<(), String>;
    /// Open a config file: its default app, then a text editor (`open -t`).
    fn open_config(&self, path: &Path) -> Result<(), String>;
    /// Open `path` with its default app through AppKit; false when nothing opened it.
    fn open_in_default_app(&self, path: &Path) -> bool;
    /// Show the folder `path` itself in Finder; false when Finder did not open.
    fn open_folder_in_finder(&self, path: &Path) -> bool;
    /// Show `paths` selected in Finder windows.
    fn reveal_in_finder(&self, paths: &[PathBuf]);
    /// The apps that open every one of `paths`, the shared default first. Blocks on
    /// Launch Services: call it off the main thread.
    fn apps_to_open(&self, paths: &[PathBuf]) -> OpenWithApps;
    /// Every installed app, for Open With's chooser. Reads the disk: off the main thread.
    fn installed_apps(&self) -> Vec<OpenWithApp>;
    /// Open `paths` together in `app`.
    fn open_with(&self, paths: &[PathBuf], app: &Path) -> Result<(), String>;
    /// Get Info's Change All: every file of `like`'s type opens in `app` from now on.
    /// Waits for the system (which may ask the user): off the main thread.
    fn set_default_app(&self, app: &Path, like: &Path) -> Result<(), String>;
    /// What Finder stores on a file to open it in `app`. Reads only.
    fn open_with_value(&self, app: &Path) -> Result<Vec<u8>, String>;
    /// Share… `paths`: the system's share picker, pointing at `anchor` (window coordinates).
    /// False when it could not open.
    fn share(&self, window: &mut Window, paths: Vec<PathBuf>, anchor: Bounds<Pixels>) -> bool;
    /// Open `path` in the terminal app `app` (`open -a`); the folder is its document.
    fn open_terminal(&self, app: &str, path: &Path) -> Result<(), String>;

    /// Toggle Quick Look on `path`.
    fn toggle_quick_look(&self, path: &Path);
    /// Follow the cursor in an open Quick Look panel.
    fn update_quick_look(&self, path: &Path);
    /// Route the panel's arrow keys back into the window.
    fn set_quick_look_key_handler(&self, handler: Box<dyn Fn(QuickLookKey) + 'static>);

    /// Put `paths` on the general pasteboard as file URLs; the new change count.
    fn write_file_urls(&self, paths: &[PathBuf]) -> Option<isize>;
    /// The file URLs another app put on the pasteboard.
    fn read_file_urls(&self) -> Vec<PathBuf>;
    /// The general pasteboard's change count, to tell our own contents from another app's.
    fn pasteboard_change_count(&self) -> Option<isize>;

    /// Load `sounds` now, so the first play does no disk I/O.
    fn preload_sounds(&self, sounds: &[Sound]);
    fn play_sound(&self, sound: &Sound, volume: f32);
    fn stop_sound(&self, sound: &Sound);
    fn set_sound_volume(&self, sound: &Sound, volume: f32);
    fn beep(&self);

    /// Play the previewed audio file from `from` on. Returns at once; `audio_status` tells how it goes.
    fn play_audio(&self, path: &Path, from: Duration);
    fn stop_audio(&self);
    fn audio_status(&self) -> AudioStatus;

    /// Show a native context menu; `done` receives the chosen slot, or none.
    /// False when no menu opened (not on the main thread, or no window).
    fn show_context_menu(
        &self,
        window: &mut Window,
        entries: Vec<ContextMenuEntry>,
        done: Box<dyn FnOnce(Option<usize>)>,
    ) -> bool;
    /// Keep the current event for a context menu whose lines are still being read off the
    /// main thread (Open With's apps); the returned call shows it there later, as
    /// `show_context_menu` would have. `None` when no menu can open.
    fn hold_context_menu(&self, window: &mut Window) -> Option<HeldMenu>;
    fn show_about_panel(&self);
    fn set_app_icon(&self, png: &[u8]);
    /// Start a native drag of `drag`'s items; false to let GPUI's own drag run.
    fn begin_drag(&self, window: &mut Window, drag: &ComboDrag<'_>) -> bool;
    /// True when a native drop arrives while the mouse button is still physically down. A
    /// window switcher such as AltTab posts a synthetic mouse-up when it focuses a window,
    /// which AppKit reads as the end of the drag.
    fn drop_is_premature(&self) -> bool;
    /// Move the window from an app-owned titlebar drag (`app_owns_titlebar_drag`).
    fn start_window_move(&self, window: &mut Window);
    /// The titlebar's double-click action, as the system's preference chooses it.
    fn titlebar_double_click(&self, window: &mut Window);

    /// Eject the volume at `path`.
    fn eject(&self, path: &Path) -> Result<(), crow_macos::EjectError>;
    /// Eject a busy volume anyway, after the user said so.
    fn force_eject(&self, path: &Path, busy: &crow_macos::Busy) -> Result<(), String>;
    /// Start mounting the server at `url`, which the system signs in to in its own
    /// window. Returns at once; `done` gets the mount point on a background thread,
    /// unless the returned cancel runs first.
    fn mount_server(&self, url: &str, done: MountDone) -> Result<MountCancel, MountError>;
    /// Have Finder empty the Trash, for when Crow itself may not read it.
    /// Blocks; call off the main thread.
    fn finder_empty_trash(&self) -> Result<(), String>;
    /// Run Spotlight (`mdfind`) for `query`, streaming hits into `sink`.
    fn spotlight_names(
        &self,
        query: &str,
        sink: Box<dyn FnMut(Vec<SpotlightHit>) + Send>,
        cancel: &AtomicBool,
    ) -> Result<(), String>;
    /// Run a raw metadata-only `mdfind` expression (empty text, predicates only).
    fn spotlight_expression(
        &self,
        expression: &str,
        sink: Box<dyn FnMut(Vec<SpotlightHit>) + Send>,
        cancel: &AtomicBool,
    ) -> Result<(), String>;
    /// Finder's Recents under `home`, narrowed to names containing `name`; each
    /// hit carries its last-used date.
    fn spotlight_recents(
        &self,
        home: &Path,
        name: &str,
        sink: Box<dyn FnMut(Vec<SpotlightHit>) + Send>,
        cancel: &AtomicBool,
    ) -> Result<(), String>;
    /// Spotlight's last-opened dates for the items directly inside `dir`.
    fn last_opened_in(&self, dir: &Path, cancel: &AtomicBool) -> Result<HashMap<PathBuf, SystemTime>, String>;

    #[cfg(any(test, feature = "fuzz"))]
    fn as_any(&self) -> &dyn std::any::Any;
}

/// What a finished mount reports to.
pub type MountDone = Box<dyn FnOnce(Result<PathBuf, MountError>) + Send>;
/// Stops waiting for a mount.
pub type MountCancel = Box<dyn FnOnce() + Send>;

/// A context menu waiting for its lines: call it with them and the choice callback.
pub type HeldMenu = Box<dyn FnOnce(Vec<ContextMenuEntry>, Box<dyn FnOnce(Option<usize>)>) -> bool>;

/// Start `command` without waiting for it here. A thread collects its exit status:
/// a finished child nobody waits for stays a zombie until Crow quits.
fn spawn_reaped(command: &mut Command) -> io::Result<JoinHandle<io::Result<ExitStatus>>> {
    let mut child = command.spawn()?;
    std::thread::Builder::new().name("crow-reap".into()).spawn(move || child.wait())
}

/// The real thing: AppKit, `open(1)`, `mdfind` and `diskutil`, exactly as before.
pub struct SystemEffects;

impl Effects for SystemEffects {
    fn open_path(&self, path: &Path) -> Result<(), String> {
        spawn_reaped(Command::new("open").arg(path)).map(drop).map_err(|e| e.to_string())
    }

    fn open_text(&self, path: &Path) -> Result<(), String> {
        spawn_reaped(Command::new("open").arg("-t").arg(path)).map(drop).map_err(|e| e.to_string())
    }

    fn open_config(&self, path: &Path) -> Result<(), String> {
        crow_macos::open_path(path, false).or_else(|_| crow_macos::open_path(path, true)).map_err(|e| e.to_string())
    }

    fn open_in_default_app(&self, path: &Path) -> bool {
        crow_macos::open_in_default_app(path)
    }

    fn open_folder_in_finder(&self, path: &Path) -> bool {
        crow_macos::open_folder_in_finder(path)
    }

    fn reveal_in_finder(&self, paths: &[PathBuf]) {
        crow_macos::reveal_in_finder(paths);
    }

    fn apps_to_open(&self, paths: &[PathBuf]) -> OpenWithApps {
        crow_macos::apps_to_open(paths)
    }

    fn installed_apps(&self) -> Vec<OpenWithApp> {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        crow_fs::apps::list_applications(&crow_fs::apps::application_folders(&home))
            .into_iter()
            .map(|path| OpenWithApp { name: crow_macos::app_name(&path), path })
            .collect()
    }

    fn open_with(&self, paths: &[PathBuf], app: &Path) -> Result<(), String> {
        crow_macos::open_with_app(paths, app)
    }

    fn set_default_app(&self, app: &Path, like: &Path) -> Result<(), String> {
        crow_macos::set_default_app(app, like)
    }

    fn open_with_value(&self, app: &Path) -> Result<Vec<u8>, String> {
        crow_macos::open_with_value(app)
    }

    fn share(&self, window: &mut Window, paths: Vec<PathBuf>, anchor: Bounds<Pixels>) -> bool {
        let anchor = crow_macos::ShareAnchor {
            x: f32::from(anchor.left()),
            y: f32::from(anchor.top()),
            width: f32::from(anchor.size.width),
            height: f32::from(anchor.size.height),
        };
        crow_macos::show_share_picker(window, paths, anchor)
    }

    fn open_terminal(&self, app: &str, path: &Path) -> Result<(), String> {
        // Waits, unlike `open_path`: the status line names an app that is missing
        // or a folder the app refused. Callers run this off the main thread.
        let output = Command::new("/usr/bin/open")
            .arg("-a")
            .arg(app)
            .arg(path)
            .output()
            .map_err(|e| format!("Terminal: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(if detail.is_empty() { format!("Terminal: could not open “{app}”") } else { detail })
    }

    fn toggle_quick_look(&self, path: &Path) {
        crow_macos::toggle_quick_look(path);
    }

    fn update_quick_look(&self, path: &Path) {
        crow_macos::update_quick_look(path);
    }

    fn set_quick_look_key_handler(&self, handler: Box<dyn Fn(QuickLookKey) + 'static>) {
        crow_macos::set_quick_look_key_handler(handler);
    }

    fn write_file_urls(&self, paths: &[PathBuf]) -> Option<isize> {
        crow_macos::write_file_urls(paths)
    }

    fn read_file_urls(&self) -> Vec<PathBuf> {
        crow_macos::read_file_urls()
    }

    fn pasteboard_change_count(&self) -> Option<isize> {
        crow_macos::pasteboard_change_count()
    }

    fn preload_sounds(&self, sounds: &[Sound]) {
        crow_macos::preload(sounds);
    }

    fn play_sound(&self, sound: &Sound, volume: f32) {
        crow_macos::play(sound, volume);
    }

    fn stop_sound(&self, sound: &Sound) {
        crow_macos::stop(sound);
    }

    fn set_sound_volume(&self, sound: &Sound, volume: f32) {
        crow_macos::set_volume(sound, volume);
    }

    fn beep(&self) {
        crow_macos::beep();
    }

    fn play_audio(&self, path: &Path, from: Duration) {
        crow_macos::play_audio(path, from);
    }

    fn stop_audio(&self) {
        crow_macos::stop_audio();
    }

    fn audio_status(&self) -> AudioStatus {
        crow_macos::audio_status()
    }

    fn show_context_menu(
        &self,
        window: &mut Window,
        entries: Vec<ContextMenuEntry>,
        done: Box<dyn FnOnce(Option<usize>)>,
    ) -> bool {
        crow_macos::show_context_menu(window, entries, done)
    }

    fn hold_context_menu(&self, window: &mut Window) -> Option<HeldMenu> {
        let anchor = crow_macos::capture_menu_anchor(window)?;
        Some(Box::new(move |entries, done| anchor.show(entries, done)))
    }

    fn show_about_panel(&self) {
        crow_macos::show_about_panel();
    }

    fn set_app_icon(&self, png: &[u8]) {
        crow_macos::set_app_icon(png);
    }

    fn begin_drag(&self, window: &mut Window, drag: &ComboDrag<'_>) -> bool {
        crow_macos::begin_drag(window, drag)
    }

    fn drop_is_premature(&self) -> bool {
        crow_macos::drop_is_premature()
    }

    fn start_window_move(&self, window: &mut Window) {
        // AppKit's drag first; if the window stays put, move it from the mouse events.
        let drag = crow_macos::TitlebarDrag::begin(window);
        window.start_window_move();
        if let Some(drag) = drag {
            drag.started();
        }
    }

    fn titlebar_double_click(&self, window: &mut Window) {
        window.titlebar_double_click();
    }

    fn eject(&self, path: &Path) -> Result<(), crow_macos::EjectError> {
        crow_macos::eject(path)
    }

    fn force_eject(&self, path: &Path, busy: &crow_macos::Busy) -> Result<(), String> {
        crow_macos::force_eject(path, busy)
    }

    fn mount_server(&self, url: &str, done: MountDone) -> Result<MountCancel, MountError> {
        let request = crow_macos::mount_url(url, done)?;
        Ok(Box::new(move || request.cancel()))
    }

    fn finder_empty_trash(&self) -> Result<(), String> {
        crow_macos::finder_empty_trash()
    }

    fn spotlight_names(
        &self,
        query: &str,
        sink: Box<dyn FnMut(Vec<SpotlightHit>) + Send>,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        crow_macos::spotlight_names(query, sink, cancel)
    }

    fn spotlight_expression(
        &self,
        expression: &str,
        sink: Box<dyn FnMut(Vec<SpotlightHit>) + Send>,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        crow_macos::spotlight_expression(expression, sink, cancel)
    }

    fn spotlight_recents(
        &self,
        home: &Path,
        name: &str,
        sink: Box<dyn FnMut(Vec<SpotlightHit>) + Send>,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        crow_macos::spotlight_recents(home, name, sink, cancel)
    }

    fn last_opened_in(&self, dir: &Path, cancel: &AtomicBool) -> Result<HashMap<PathBuf, SystemTime>, String> {
        crow_macos::last_opened_in(dir, cancel)
    }

    #[cfg(any(test, feature = "fuzz"))]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The installed seam. One global, so every view and background task sees it.
pub struct EffectHost(pub Arc<dyn Effects>);

impl Global for EffectHost {}

pub fn install(cx: &mut App, effects: Arc<dyn Effects>) {
    cx.set_global(EffectHost(effects));
}

/// The installed seam. Cloning the `Arc` is cheap; call sites keep it for the
/// length of one effect.
pub fn effects(cx: &App) -> Arc<dyn Effects> {
    cx.global::<EffectHost>().0.clone()
}

/// Put `text` on the general pasteboard (Copy Path, a text field's copy and cut).
/// With a recorder installed it stays in the recorder, so a fuzz run in a real
/// window never replaces the user's clipboard.
pub fn write_text(text: String, cx: &mut App) {
    #[cfg(any(test, feature = "fuzz"))]
    if let Some(recorder) = recording(cx) {
        recorder.write_text(text);
        return;
    }
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
}

/// The general pasteboard's text (a text field's paste); the recorder's own
/// text when one is installed.
pub fn read_text(cx: &mut App) -> Option<String> {
    #[cfg(any(test, feature = "fuzz"))]
    if let Some(recorder) = recording(cx) {
        return recorder.read_text();
    }
    cx.read_from_clipboard().and_then(|item| item.text())
}

/// The installed recorder, when tests or the fuzzer installed one.
#[cfg(any(test, feature = "fuzz"))]
pub fn recording(cx: &App) -> Option<&RecordingEffects> {
    cx.global::<EffectHost>().0.as_any().downcast_ref::<RecordingEffects>()
}

/// What a recorded effect was asked to do. Paths and labels only: never the
/// pasteboard contents or icon bytes.
#[cfg(any(test, feature = "fuzz"))]
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    OpenPath(PathBuf),
    OpenText(PathBuf),
    OpenConfig(PathBuf),
    OpenInDefaultApp(PathBuf),
    OpenFolderInFinder(PathBuf),
    RevealInFinder(Vec<PathBuf>),
    Share(Vec<PathBuf>),
    AppsToOpen(Vec<PathBuf>),
    InstalledApps,
    /// The files, then the app.
    OpenWith(Vec<PathBuf>, PathBuf),
    /// The app, then the file whose type it takes.
    SetDefaultApp(PathBuf, PathBuf),
    OpenTerminal(String, PathBuf),
    ToggleQuickLook(PathBuf),
    UpdateQuickLook(PathBuf),
    SetQuickLookKeyHandler,
    WriteFileUrls(Vec<PathBuf>),
    ReadFileUrls,
    WriteText,
    ReadText,
    PasteboardChangeCount,
    PreloadSounds(Vec<Sound>),
    PlaySound(Sound, f32),
    StopSound(Sound),
    SetSoundVolume(Sound, f32),
    Beep,
    PlayAudio(PathBuf, Duration),
    StopAudio,
    ContextMenu(Vec<ContextMenuEntry>),
    AboutPanel,
    AppIcon(usize),
    BeginDrag(Vec<PathBuf>),
    FinderEmptyTrash,
    StartWindowMove,
    TitlebarDoubleClick,
    Eject(PathBuf),
    ForceEject(PathBuf),
    /// Start mounting this URL.
    MountServer(String),
    CancelMount(String),
    Spotlight(String),
    SpotlightExpression(String),
    /// Recents under the home folder, with the name filter.
    SpotlightRecents(String),
    LastOpenedIn(PathBuf),
}

/// Answers the scripted questions; everything else succeeds without doing anything.
#[cfg(any(test, feature = "fuzz"))]
#[derive(Default)]
struct Script {
    /// `None` leaves the menu unopened (tests drive `choose_*` themselves);
    /// `Some(choice)` answers at once, as the native menu would.
    context_menu_choice: Option<Option<usize>>,
    /// The native menu cannot be shown (off the main thread, no window).
    refuse_context_menu: bool,
    file_urls: Vec<PathBuf>,
    pasteboard_change_count: Option<isize>,
    write_change_count: Option<isize>,
    open_error: Option<String>,
    begin_drag: bool,
    /// How the recorded audio is going; nothing plays, so tests move it along.
    audio: AudioStatus,
    /// Makes every native drop look like one that arrived with the button still down.
    premature_drop: bool,
    /// Makes the scripted eject find the disk busy, held by these.
    eject_busy: Option<Vec<String>>,
    /// Makes the scripted Finder Empty Trash fail with this message.
    finder_trash_error: Option<String>,
    /// The recorder's stand-in for the pasteboard's text.
    text: Option<String>,
    /// Every text written since the last `take_written`, in order.
    written: Vec<String>,
    /// Scripted Spotlight answers, one batch queue per call. Empty means no hits.
    spotlight_hits: std::collections::VecDeque<Vec<SpotlightHit>>,
    /// What `last_opened_in` answers, for any folder: the dates of its children.
    last_opened: HashMap<PathBuf, SystemTime>,
    /// What `apps_to_open` answers.
    open_with_apps: OpenWithApps,
    /// What `installed_apps` answers.
    installed_apps: Vec<OpenWithApp>,
    /// Mounts started and not yet answered by `finish_mount`, oldest first.
    mounts: Vec<MountDone>,
}

/// Records every effect and answers from [`Script`]. Installed by
/// `ui::init_for_tests`; the fuzzer scripts a context-menu choice when it wants
/// the item's action to run.
#[cfg(any(test, feature = "fuzz"))]
pub struct RecordingEffects {
    calls: Arc<std::sync::Mutex<Vec<Call>>>,
    script: Arc<std::sync::Mutex<Script>>,
    /// Keep the paths of `write_file_urls` calls. Tests assert them; the live
    /// fuzzer never reads them, and a 100k copy would clone every path.
    record_file_urls: bool,
}

#[cfg(any(test, feature = "fuzz"))]
impl Default for RecordingEffects {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(test, feature = "fuzz"))]
#[allow(dead_code)] // the fuzzer scripts answers; not every test uses each setter yet
impl RecordingEffects {
    pub fn new() -> Self {
        RecordingEffects {
            calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            script: Arc::new(std::sync::Mutex::new(Script::default())),
            record_file_urls: true,
        }
    }

    /// A recorder that only counts clipboard writes, for the live fuzzer: a
    /// 100k-file copy would otherwise clone every path into the call log.
    pub fn without_file_urls() -> Self {
        RecordingEffects { record_file_urls: false, ..Self::new() }
    }

    /// Every call since the last `take_calls`, in order.
    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("the effect recorder is not poisoned").clone()
    }

    /// The calls since the last take, clearing them.
    pub fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut *self.calls.lock().expect("the effect recorder is not poisoned"))
    }

    pub fn clear(&self) {
        self.calls.lock().expect("the effect recorder is not poisoned").clear();
    }

    /// Answer the next context menu with `choice` (`None` closes it without acting).
    pub fn set_context_menu_choice(&self, choice: Option<usize>) {
        self.script.lock().expect("the effect script is not poisoned").context_menu_choice = Some(choice);
    }

    /// Make context menus fail to open, as `crow_macos` does without a window.
    pub fn refuse_context_menu(&self, refuse: bool) {
        self.script.lock().expect("the effect script is not poisoned").refuse_context_menu = refuse;
    }

    /// Stop answering context menus; tests that drive `choose_*` need this.
    pub fn clear_context_menu_choice(&self) {
        self.script.lock().expect("the effect script is not poisoned").context_menu_choice = None;
    }

    /// What another app has on the pasteboard.
    pub fn set_file_urls(&self, paths: Vec<PathBuf>) {
        self.script.lock().expect("the effect script is not poisoned").file_urls = paths;
    }

    /// The pasteboard's change count; `None` means "not readable here" (as in tests today).
    pub fn set_pasteboard_change_count(&self, count: Option<isize>) {
        self.script.lock().expect("the effect script is not poisoned").pasteboard_change_count = count;
    }

    /// The count `write_file_urls` reports; `None` keeps tests' own-clipboard semantics.
    pub fn set_write_change_count(&self, count: Option<isize>) {
        self.script.lock().expect("the effect script is not poisoned").write_change_count = count;
    }

    /// Make `eject` find the disk busy, held by `users`.
    pub fn busy_ejects(&self, users: Vec<String>) {
        self.script.lock().expect("the effect script is not poisoned").eject_busy = Some(users);
    }

    /// Make Finder's Empty Trash fail with `error`.
    pub fn set_finder_trash_error(&self, error: Option<String>) {
        self.script.lock().expect("the effect script is not poisoned").finder_trash_error = error;
    }

    /// Make `open_path` fail with `error`.
    pub fn set_open_error(&self, error: Option<String>) {
        self.script.lock().expect("the effect script is not poisoned").open_error = error;
    }

    /// Whether a native drag should claim the drag (false lets GPUI's own run).
    pub fn set_begin_drag(&self, enabled: bool) {
        self.script.lock().expect("the effect script is not poisoned").begin_drag = enabled;
    }

    /// How far the audio a test "plays" is.
    pub fn set_audio_status(&self, status: AudioStatus) {
        self.script.lock().expect("the effect script is not poisoned").audio = status;
    }

    /// Whether native drops arrive while the button is still down.
    pub fn set_premature_drop(&self, premature: bool) {
        self.script.lock().expect("the effect script is not poisoned").premature_drop = premature;
    }

    /// What Open With offers for any files, and what its chooser lists.
    pub fn set_open_with_apps(&self, apps: OpenWithApps, installed: Vec<OpenWithApp>) {
        let mut script = self.script.lock().expect("the effect script is not poisoned");
        script.open_with_apps = apps;
        script.installed_apps = installed;
    }

    /// Answer the newest unanswered mount; false when there is none. Nothing is
    /// mounted by a test: `Ok` names a folder the test made.
    pub fn finish_mount(&self, result: Result<PathBuf, MountError>) -> bool {
        let done = self.script.lock().expect("the effect script is not poisoned").mounts.pop();
        done.map(|done| done(result)).is_some()
    }

    /// Answer the next Spotlight calls with these batches, in order.
    pub fn set_spotlight_hits(&self, batches: Vec<Vec<SpotlightHit>>) {
        self.script.lock().expect("the effect script is not poisoned").spotlight_hits = batches.into();
    }

    /// Last-opened dates `last_opened_in` reports (each folder gets its children's).
    pub fn set_last_opened(&self, dates: HashMap<PathBuf, SystemTime>) {
        self.script.lock().expect("the effect script is not poisoned").last_opened = dates;
    }

    pub fn clear_spotlight_hits(&self) {
        self.script.lock().expect("the effect script is not poisoned").spotlight_hits.clear();
    }

    /// The text Crow last put on the (recorded) pasteboard.
    pub fn text(&self) -> Option<String> {
        self.script.lock().expect("the effect script is not poisoned").text.clone()
    }

    /// Forget the recorded pasteboard text, so a test can wait for a new write.
    pub fn clear_text(&self) {
        self.script.lock().expect("the effect script is not poisoned").text = None;
    }

    /// Every text written since the last call, so a test can say what a stray write held.
    pub fn take_written(&self) -> Vec<String> {
        std::mem::take(&mut self.script.lock().expect("the effect script is not poisoned").written)
    }

    fn write_text(&self, text: String) {
        self.record(Call::WriteText);
        let mut script = self.script.lock().expect("the effect script is not poisoned");
        script.written.push(text.clone());
        script.text = Some(text);
    }

    fn read_text(&self) -> Option<String> {
        self.record(Call::ReadText);
        self.text()
    }

    fn record(&self, call: Call) {
        self.calls.lock().expect("the effect recorder is not poisoned").push(call);
    }

    fn open_result(&self, call: Call) -> Result<(), String> {
        self.record(call);
        match self.script.lock().expect("the effect script is not poisoned").open_error.clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[cfg(any(test, feature = "fuzz"))]
impl Effects for RecordingEffects {
    fn open_path(&self, path: &Path) -> Result<(), String> {
        self.open_result(Call::OpenPath(path.to_path_buf()))
    }

    fn open_text(&self, path: &Path) -> Result<(), String> {
        self.open_result(Call::OpenText(path.to_path_buf()))
    }

    fn open_config(&self, path: &Path) -> Result<(), String> {
        self.open_result(Call::OpenConfig(path.to_path_buf()))
    }

    fn open_in_default_app(&self, path: &Path) -> bool {
        self.record(Call::OpenInDefaultApp(path.to_path_buf()));
        true
    }

    fn open_folder_in_finder(&self, path: &Path) -> bool {
        self.record(Call::OpenFolderInFinder(path.to_path_buf()));
        true
    }

    fn reveal_in_finder(&self, paths: &[PathBuf]) {
        self.record(Call::RevealInFinder(paths.to_vec()));
    }

    fn share(&self, _window: &mut Window, paths: Vec<PathBuf>, _anchor: Bounds<Pixels>) -> bool {
        self.record(Call::Share(paths));
        true
    }

    fn apps_to_open(&self, paths: &[PathBuf]) -> OpenWithApps {
        self.record(Call::AppsToOpen(paths.to_vec()));
        self.script.lock().expect("the effect script is not poisoned").open_with_apps.clone()
    }

    fn installed_apps(&self) -> Vec<OpenWithApp> {
        self.record(Call::InstalledApps);
        self.script.lock().expect("the effect script is not poisoned").installed_apps.clone()
    }

    fn open_with(&self, paths: &[PathBuf], app: &Path) -> Result<(), String> {
        self.open_result(Call::OpenWith(paths.to_vec(), app.to_path_buf()))
    }

    fn set_default_app(&self, app: &Path, like: &Path) -> Result<(), String> {
        self.open_result(Call::SetDefaultApp(app.to_path_buf(), like.to_path_buf()))
    }

    /// No bundle to read in tests: the app's own path stands in.
    fn open_with_value(&self, app: &Path) -> Result<Vec<u8>, String> {
        Ok(app.as_os_str().as_encoded_bytes().to_vec())
    }

    fn open_terminal(&self, app: &str, path: &Path) -> Result<(), String> {
        self.open_result(Call::OpenTerminal(app.to_owned(), path.to_path_buf()))
    }

    fn toggle_quick_look(&self, path: &Path) {
        self.record(Call::ToggleQuickLook(path.to_path_buf()));
    }

    fn update_quick_look(&self, path: &Path) {
        self.record(Call::UpdateQuickLook(path.to_path_buf()));
    }

    fn set_quick_look_key_handler(&self, _handler: Box<dyn Fn(QuickLookKey) + 'static>) {
        self.record(Call::SetQuickLookKeyHandler);
    }

    fn write_file_urls(&self, paths: &[PathBuf]) -> Option<isize> {
        if self.record_file_urls {
            self.record(Call::WriteFileUrls(paths.to_vec()));
        }
        self.script.lock().expect("the effect script is not poisoned").write_change_count
    }

    fn read_file_urls(&self) -> Vec<PathBuf> {
        self.record(Call::ReadFileUrls);
        self.script.lock().expect("the effect script is not poisoned").file_urls.clone()
    }

    fn pasteboard_change_count(&self) -> Option<isize> {
        self.record(Call::PasteboardChangeCount);
        self.script.lock().expect("the effect script is not poisoned").pasteboard_change_count
    }

    fn preload_sounds(&self, sounds: &[Sound]) {
        self.record(Call::PreloadSounds(sounds.to_vec()));
    }

    fn play_sound(&self, sound: &Sound, volume: f32) {
        self.record(Call::PlaySound(sound.clone(), volume));
    }

    fn stop_sound(&self, sound: &Sound) {
        self.record(Call::StopSound(sound.clone()));
    }

    fn set_sound_volume(&self, sound: &Sound, volume: f32) {
        self.record(Call::SetSoundVolume(sound.clone(), volume));
    }

    fn beep(&self) {
        self.record(Call::Beep);
    }

    fn play_audio(&self, path: &Path, from: Duration) {
        self.record(Call::PlayAudio(path.to_path_buf(), from));
        self.set_audio_status(AudioStatus::Playing(from));
    }

    fn stop_audio(&self) {
        self.record(Call::StopAudio);
        self.set_audio_status(AudioStatus::Stopped);
    }

    fn audio_status(&self) -> AudioStatus {
        self.script.lock().expect("the effect script is not poisoned").audio
    }

    fn show_context_menu(
        &self,
        _window: &mut Window,
        entries: Vec<ContextMenuEntry>,
        done: Box<dyn FnOnce(Option<usize>)>,
    ) -> bool {
        recorded_menu(&self.calls, &self.script, entries, done)
    }

    fn hold_context_menu(&self, _window: &mut Window) -> Option<HeldMenu> {
        if self.script.lock().expect("the effect script is not poisoned").refuse_context_menu {
            return None;
        }
        let (calls, script) = (self.calls.clone(), self.script.clone());
        Some(Box::new(move |entries, done| recorded_menu(&calls, &script, entries, done)))
    }

    fn show_about_panel(&self) {
        self.record(Call::AboutPanel);
    }

    fn set_app_icon(&self, png: &[u8]) {
        self.record(Call::AppIcon(png.len()));
    }

    fn begin_drag(&self, _window: &mut Window, drag: &ComboDrag<'_>) -> bool {
        self.record(Call::BeginDrag(drag.paths.iter().map(|(path, _)| path.clone()).collect()));
        self.script.lock().expect("the effect script is not poisoned").begin_drag
    }

    fn drop_is_premature(&self) -> bool {
        self.script.lock().expect("the effect script is not poisoned").premature_drop
    }

    fn start_window_move(&self, _window: &mut Window) {
        self.record(Call::StartWindowMove);
    }

    fn titlebar_double_click(&self, _window: &mut Window) {
        self.record(Call::TitlebarDoubleClick);
    }

    fn eject(&self, path: &Path) -> Result<(), crow_macos::EjectError> {
        self.record(Call::Eject(path.to_path_buf()));
        match &self.script.lock().expect("the effect script is not poisoned").eject_busy {
            Some(users) => Err(crow_macos::EjectError::Busy(crow_macos::Busy::scripted(users.clone()))),
            None => Ok(()),
        }
    }

    fn force_eject(&self, path: &Path, _busy: &crow_macos::Busy) -> Result<(), String> {
        self.record(Call::ForceEject(path.to_path_buf()));
        Ok(())
    }

    fn mount_server(&self, url: &str, done: MountDone) -> Result<MountCancel, MountError> {
        self.record(Call::MountServer(url.to_owned()));
        self.script.lock().expect("the effect script is not poisoned").mounts.push(done);
        let (calls, url) = (self.calls.clone(), url.to_owned());
        Ok(Box::new(move || calls.lock().expect("the effect recorder is not poisoned").push(Call::CancelMount(url))))
    }

    fn finder_empty_trash(&self) -> Result<(), String> {
        self.record(Call::FinderEmptyTrash);
        match self.script.lock().expect("the effect script is not poisoned").finder_trash_error.clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn spotlight_names(
        &self,
        query: &str,
        mut sink: Box<dyn FnMut(Vec<SpotlightHit>) + Send>,
        _cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.record(Call::Spotlight(query.to_owned()));
        if let Some(batch) = self.script.lock().expect("the effect script is not poisoned").spotlight_hits.pop_front() {
            sink(batch);
        }
        Ok(())
    }

    fn spotlight_expression(
        &self,
        expression: &str,
        mut sink: Box<dyn FnMut(Vec<SpotlightHit>) + Send>,
        _cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.record(Call::SpotlightExpression(expression.to_owned()));
        if let Some(batch) = self.script.lock().expect("the effect script is not poisoned").spotlight_hits.pop_front() {
            sink(batch);
        }
        Ok(())
    }

    fn spotlight_recents(
        &self,
        _home: &Path,
        name: &str,
        mut sink: Box<dyn FnMut(Vec<SpotlightHit>) + Send>,
        _cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.record(Call::SpotlightRecents(name.to_owned()));
        if let Some(batch) = self.script.lock().expect("the effect script is not poisoned").spotlight_hits.pop_front() {
            sink(batch);
        }
        Ok(())
    }

    fn last_opened_in(&self, dir: &Path, _cancel: &AtomicBool) -> Result<HashMap<PathBuf, SystemTime>, String> {
        self.record(Call::LastOpenedIn(dir.to_path_buf()));
        let script = self.script.lock().expect("the effect script is not poisoned");
        Ok(script
            .last_opened
            .iter()
            .filter(|(path, _)| path.parent() == Some(dir))
            .map(|(path, date)| (path.clone(), *date))
            .collect())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The recorder's context menu: record the lines, then answer from the script.
#[cfg(any(test, feature = "fuzz"))]
fn recorded_menu(
    calls: &std::sync::Mutex<Vec<Call>>,
    script: &std::sync::Mutex<Script>,
    entries: Vec<ContextMenuEntry>,
    done: Box<dyn FnOnce(Option<usize>)>,
) -> bool {
    calls.lock().expect("the effect recorder is not poisoned").push(Call::ContextMenu(entries));
    let (scripted, refuse) = {
        let script = script.lock().expect("the effect script is not poisoned");
        (script.context_menu_choice, script.refuse_context_menu)
    };
    if refuse {
        return false;
    }
    match scripted {
        Some(choice) => {
            done(choice);
            true
        }
        // No script: the menu "stays open" (the callback is never answered), so a
        // test can call `choose_context_item` itself.
        None => {
            std::mem::forget(done);
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spawned_child_is_waited_for() {
        let status = spawn_reaped(&mut Command::new("/usr/bin/false")).unwrap().join().unwrap().unwrap();
        assert_eq!(status.code(), Some(1));
    }

    #[test]
    fn a_missing_program_is_reported() {
        assert!(spawn_reaped(&mut Command::new("/nonexistent/crow-test")).is_err());
    }
}
