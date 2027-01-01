//! The preview's audio player: one file at a time, app-wide, only ever started by the
//! user. The sound itself is behind `effects`; this keeps what is loaded and how far it
//! is, and stops as soon as the window no longer shows the file's preview.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crow_fs::{AllowAll, ReadDecision, ReadGate, ReadHint};
use crow_macos::AudioStatus;
use gpui::{
    AccessibleAction, App, Bounds, DispatchPhase, EntityId, Global, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Role, Window, WindowId, canvas, div, prelude::*, px, relative,
};

use crate::actions::PlayPausePreview;
use crate::cloud_status::CloudStatusService;
use crate::code_view::Place;
use crate::effects::effects;
use crate::icons::{Glyph, glyph};
use crate::style::color;
use crate::ui::Ui;

/// The space the player takes at the bottom of a preview's picture.
pub const HEIGHT: f32 = 40.;
/// How far Skip Preview Forward and Back go.
pub const SKIP: Duration = Duration::from_secs(10);
/// How often the position is read while a file plays. Nothing runs otherwise.
const TICK: Duration = Duration::from_millis(100);
/// Gallery's cell can be very wide; a longer bar would not help.
const MAX_WIDTH: f32 = 480.;

/// A preview that is on screen. `duration` is `None` while the preview is still being read.
#[derive(Clone, Debug)]
pub struct Shown {
    pub place: Spot,
    pub path: PathBuf,
    pub duration: Option<Duration>,
}

/// Which folder or results view the preview belongs to, and the folder's view mode.
pub type Spot = (EntityId, Option<crow_core::ViewMode>);

struct Loaded {
    path: PathBuf,
    duration: Duration,
    window: WindowId,
    /// Where it was started; set by the first `check` after that.
    place: Option<Spot>,
    position: Duration,
    playing: bool,
    /// The bar being dragged.
    scrub: Option<Bounds<Pixels>>,
}

#[derive(Default)]
struct Player {
    loaded: Option<Loaded>,
    /// Counts starts and stops, so an older start's task ends itself.
    ticket: u64,
}

impl Global for Player {}

fn loaded(cx: &App) -> Option<&Loaded> {
    cx.try_global::<Player>()?.loaded.as_ref()
}

fn loaded_mut<'a>(path: &Path, cx: &'a mut App) -> Option<&'a mut Loaded> {
    cx.default_global::<Player>().loaded.as_mut().filter(|loaded| loaded.path == path)
}

/// Whether `path` plays, and how far it is.
pub fn state(path: &Path, cx: &App) -> (bool, Duration) {
    loaded(cx).filter(|loaded| loaded.path == path).map_or_else(Default::default, |now| (now.playing, now.position))
}

/// The file the player holds for `window`, playing or paused.
pub fn current(window: &Window, cx: &App) -> Option<(PathBuf, Duration)> {
    let now = loaded(cx).filter(|loaded| loaded.window == window.window_handle().window_id())?;
    Some((now.path.clone(), now.duration))
}

/// Make `path` the loaded file, paused at its start unless it already is.
fn load(path: &Path, duration: Duration, window: &Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    if loaded(cx).is_some_and(|now| now.path == path && now.window == id) {
        return;
    }
    stop(cx);
    cx.default_global::<Player>().loaded = Some(Loaded {
        path: path.to_path_buf(),
        duration,
        window: id,
        place: None,
        position: Duration::ZERO,
        playing: false,
        scrub: None,
    });
}

pub fn toggle(path: &Path, duration: Duration, window: &mut Window, cx: &mut App) {
    if state(path, cx).0 {
        pause(cx);
        return;
    }
    load(path, duration, window, cx);
    if let Some(now) = loaded_mut(path, cx)
        && now.position + TICK >= duration
    {
        now.position = Duration::ZERO;
    }
    start(window, cx);
}

/// Go to `to`; a file that plays goes on from there.
pub fn seek(path: &Path, duration: Duration, to: Duration, window: &mut Window, cx: &mut App) {
    load(path, duration, window, cx);
    let Some(now) = loaded_mut(path, cx) else { return };
    now.position = to.min(duration);
    if now.playing {
        start(window, cx);
    }
    cx.refresh_windows();
}

pub fn skip(path: &Path, duration: Duration, forward: bool, window: &mut Window, cx: &mut App) {
    let at = state(path, cx).1;
    seek(path, duration, if forward { at + SKIP } else { at.saturating_sub(SKIP) }, window, cx);
}

/// Play the loaded file from its position, if it may still be read, and follow it.
fn start(window: &mut Window, cx: &mut App) {
    let player = cx.default_global::<Player>();
    let Some(now) = player.loaded.as_mut() else { return };
    now.playing = true;
    let path = now.path.clone();
    player.ticket += 1;
    let ticket = player.ticket;
    let gate: Arc<dyn ReadGate> = match cx.try_global::<CloudStatusService>() {
        Some(service) => service.0.read(cx).gate(),
        None => Arc::new(AllowAll),
    };
    window
        .spawn(cx, async move |cx| {
            // iCloud may have dropped the file since its preview was read.
            let check = async move { gate.check(&path, ReadHint::for_path(&path)) == ReadDecision::Readable };
            let readable = cx.background_spawn(check).await;
            let begin = |_: &mut Window, cx: &mut App| {
                let player = cx.default_global::<Player>();
                let Some(now) = player.loaded.as_ref().filter(|_| player.ticket == ticket) else { return false };
                if !readable {
                    stop(cx);
                    cx.refresh_windows();
                    return false;
                }
                // A seek to the very end still has to end like the file does.
                let from = now.position.min(now.duration.saturating_sub(TICK / 2));
                let path = now.path.clone();
                effects(cx).play_audio(&path, from);
                true
            };
            let mut go_on = cx.update(begin).unwrap_or(false);
            while go_on {
                cx.background_executor().timer(TICK).await;
                go_on = cx.update(|window, cx| tick(ticket, window, cx)).unwrap_or(false);
            }
        })
        .detach();
    cx.refresh_windows();
}

/// Read how far the file is. Returns whether to come back.
fn tick(ticket: u64, window: &mut Window, cx: &mut App) -> bool {
    if cx.default_global::<Player>().ticket != ticket {
        return false;
    }
    // The window checks this whenever it draws, but a covered or minimized one doesn't draw.
    let shown = match window.root::<crate::window::CrowWindow>().flatten() {
        Some(root) => root.read(cx).shown_audio(window, cx),
        None => Vec::new(),
    };
    if !check(&shown, window, cx) {
        window.refresh();
        return false;
    }
    let status = effects(cx).audio_status();
    let player = cx.default_global::<Player>();
    let Some(now) = player.loaded.as_mut() else { return false };
    match status {
        AudioStatus::Playing(at) => {
            let at = at.min(now.duration);
            // Draw only what can be seen: another second, or a step of the bar.
            let moved = at.as_secs() != now.position.as_secs() || at.abs_diff(now.position) >= now.duration / 400;
            if moved && now.scrub.is_none() {
                now.position = at;
                window.refresh();
            }
            true
        }
        AudioStatus::Ended | AudioStatus::Stopped | AudioStatus::Failed => {
            now.playing = false;
            if now.scrub.is_none() && status == AudioStatus::Ended {
                now.position = Duration::ZERO;
            }
            player.ticket += 1;
            window.refresh();
            false
        }
    }
}

/// Stop unless the loaded file's preview is still where it was started. Returns whether it is.
pub fn check(shown: &[Shown], window: &Window, cx: &mut App) -> bool {
    let id = window.window_handle().window_id();
    let Some(now) = cx.default_global::<Player>().loaded.as_mut().filter(|now| now.window == id) else {
        return false;
    };
    let same = |shown: &&Shown| {
        shown.path == now.path
            && shown.duration.is_none_or(|duration| duration == now.duration)
            && now.place.is_none_or(|place| place == shown.place)
    };
    match shown.iter().find(same) {
        Some(shown) => {
            now.place = Some(shown.place);
            true
        }
        None => {
            stop(cx);
            false
        }
    }
}

/// Stop where it is; playing again goes on from there.
pub fn pause(cx: &mut App) {
    let status = effects(cx).audio_status();
    let player = cx.default_global::<Player>();
    let Some(now) = player.loaded.as_mut().filter(|now| now.playing) else { return };
    now.playing = false;
    if let AudioStatus::Playing(at) = status
        && now.scrub.is_none()
    {
        now.position = at.min(now.duration);
    }
    player.ticket += 1;
    effects(cx).stop_audio();
    cx.refresh_windows();
}

/// Stop and forget the file.
fn stop(cx: &mut App) {
    let player = cx.default_global::<Player>();
    player.ticket += 1;
    if player.loaded.take().is_some_and(|now| now.playing) {
        effects(cx).stop_audio();
    }
}

pub fn window_closed(window: WindowId, cx: &mut App) {
    if loaded(cx).is_some_and(|now| now.window == window) {
        stop(cx);
    }
}

/// Open or close Quick Look on `path`. Its panel has a player of its own, so ours pauses.
pub fn toggle_quick_look(path: &Path, cx: &mut App) {
    pause(cx);
    effects(cx).toggle_quick_look(path);
}

/// The time at `x` on a bar.
fn time_at(x: Pixels, bar: Bounds<Pixels>, duration: Duration) -> Duration {
    duration.mul_f32(((x - bar.left()) / bar.size.width.max(px(1.))).clamp(0., 1.))
}

/// "0:07", "3:25", "1:02:03".
fn clock_text(time: Duration) -> String {
    let seconds = time.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") }
}

/// Play/pause, the time, a bar to click or drag, and the length.
#[derive(IntoElement)]
pub struct Controls {
    path: PathBuf,
    duration: Duration,
    place: Place,
}

impl Controls {
    pub fn new(path: PathBuf, duration: Duration, place: Place) -> Self {
        Self { path, duration, place }
    }
}

impl RenderOnce for Controls {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { path, duration, place } = self;
        let theme = cx.global::<Ui>().theme.clone();
        let (playing, position) = state(&path, cx);
        let selector =
            move |name: &str| format!("{}-audio-{name}", if place == Place::Gallery { "gallery" } else { "preview" });
        let (label, icon) = if playing { ("Pause", Glyph::Pause) } else { ("Play", Glyph::Play) };
        let button = div()
            .id("audio-play")
            .debug_selector(move || selector("play"))
            .role(Role::Button)
            .aria_label(label)
            .flex_none()
            .size(px(28.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .hover(|s| s.bg(color(theme.role("surface"))))
            .active(|s| s.bg(color(theme.role("surface-raised"))))
            .child(glyph(icon, 16., "fg", &theme));
        let button =
            crate::chrome::with_action_tooltip(button, label, &PlayPausePreview, crate::keys::KeyScope::Window, cx)
                .on_click({
                    let path = path.clone();
                    move |_, window, cx| toggle(&path, duration, window, cx)
                });
        // Wide enough for the longest time, so the bar keeps its place.
        let width = px(if duration.as_secs() >= 3600 { 48. } else { 34. });
        let time = |time: Duration| {
            div()
                .flex_none()
                .w(width)
                .text_size(px(11.))
                .text_color(color(theme.role("fg-muted")))
                .child(clock_text(time))
        };
        let fraction = (position.as_secs_f32() / duration.as_secs_f32().max(f32::EPSILON)).clamp(0., 1.);
        let accent = color(theme.role("accent"));
        let step = |forward: bool| {
            let path = path.clone();
            move |_: Option<&_>, window: &mut Window, cx: &mut App| skip(&path, duration, forward, window, cx)
        };
        let bar = div()
            .id("audio-position")
            .debug_selector(move || selector("position"))
            .role(Role::Slider)
            .aria_label("Position")
            .aria_numeric_value(position.as_secs() as f64)
            .aria_min_numeric_value(0.)
            .aria_max_numeric_value(duration.as_secs() as f64)
            .aria_numeric_value_step(SKIP.as_secs() as f64)
            .aria_value(format!("{} of {}", clock_text(position), clock_text(duration)))
            .on_a11y_action(AccessibleAction::Increment, step(true))
            .on_a11y_action(AccessibleAction::Decrement, step(false))
            .flex_1()
            .min_w_0()
            .h(px(20.))
            .relative()
            .cursor_pointer()
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(8.))
                    .h(px(4.))
                    .rounded(px(2.))
                    .bg(color(theme.role("surface-raised")))
                    .child(div().h_full().w(relative(fraction)).rounded(px(2.)).bg(accent)),
            )
            .child(
                div()
                    .absolute()
                    .top(px(5.))
                    .left(relative(fraction))
                    .ml(px(-5.))
                    .size(px(10.))
                    .rounded_full()
                    .bg(accent),
            )
            .child(scrubbing(path.clone(), duration));
        div()
            .id("audio-player")
            .debug_selector(move || selector("player"))
            .role(Role::Group)
            .aria_label("Audio player")
            .flex_none()
            .h(px(HEIGHT))
            .w_full()
            .max_w(px(MAX_WIDTH))
            .mx_auto()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(button)
            .child(time(position).text_right())
            .child(bar)
            .child(time(duration))
    }
}

/// The bar's mouse: a press or drag moves the position, the release plays from there.
fn scrubbing(path: PathBuf, duration: Duration) -> impl IntoElement {
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
        move |bounds, hitbox, window, _| {
            let down = path.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && event.button == MouseButton::Left && hitbox.is_hovered(window) {
                    load(&down, duration, window, cx);
                    if let Some(now) = loaded_mut(&down, cx) {
                        now.scrub = Some(bounds);
                        now.position = time_at(event.position.x, bounds, duration);
                    }
                    cx.refresh_windows();
                }
            });
            let moved = path.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Capture {
                    return;
                }
                if event.pressed_button != Some(MouseButton::Left) {
                    // The release happened where GPUI could not see it.
                    release(&moved, window, cx);
                } else if let Some(now) = loaded_mut(&moved, cx)
                    && let Some(bar) = now.scrub
                {
                    now.position = time_at(event.position.x, bar, duration);
                    cx.refresh_windows();
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    release(&path, window, cx);
                }
            });
        },
    )
    .absolute()
    .inset_0()
}

fn release(path: &Path, window: &mut Window, cx: &mut App) {
    if loaded(cx).is_none_or(|now| now.scrub.is_none()) {
        return;
    }
    let Some(now) = loaded_mut(path, cx) else { return };
    now.scrub = None;
    let (duration, to) = (now.duration, now.position);
    seek(path, duration, to, window, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_like_a_player() {
        let text = |seconds| clock_text(Duration::from_secs(seconds));
        assert_eq!([text(7), text(205), text(3723)], ["0:07", "3:25", "1:02:03"]);
    }

    #[test]
    fn a_drag_past_the_bar_stays_in_the_file() {
        let bar = Bounds::new(gpui::point(px(100.), px(0.)), gpui::size(px(200.), px(20.)));
        let at = |x| time_at(px(x), bar, Duration::from_secs(60));
        assert_eq!([at(0.), at(200.), at(900.)], [0, 30, 60].map(Duration::from_secs));
    }
}
