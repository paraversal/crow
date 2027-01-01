//! Playing one audio file for the preview, through `AVAudioPlayer`.
//!
//! Opening a file reads the disk and starting the output device can take a while, so a
//! thread of its own owns the player. The main thread only sends it commands and reads
//! the last status. The thread sleeps while nothing plays, and no file stays open then.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use objc2::AllocAnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2_avf_audio::AVAudioPlayer;

/// How often the thread looks at a playing file.
const POLL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioStatus {
    #[default]
    Stopped,
    /// Playing, this far into the file.
    Playing(Duration),
    /// Played to the end.
    Ended,
    /// The file could not be opened or played.
    Failed,
}

enum Command {
    Play { path: PathBuf, from: Duration },
    Stop,
}

/// The last command's number and how it is going. A status for an older command is dropped.
#[derive(Default)]
struct Shared {
    command: u64,
    status: AudioStatus,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { command: 0, status: AudioStatus::Stopped });
static SENDER: OnceLock<Option<Sender<(u64, Command)>>> = OnceLock::new();

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long the audio file at `path` plays, or `None` when macOS cannot decode it.
/// Reads the file: call it off the main thread.
pub fn audio_duration(path: &Path) -> Option<Duration> {
    autoreleasepool(|_| {
        let player = open(path)?;
        // SAFETY: a plain getter on a player this thread owns.
        let seconds = unsafe { player.duration() };
        Duration::try_from_secs_f64(seconds).ok().filter(|duration| !duration.is_zero())
    })
}

/// Play the file at `path` from `from` on, in place of whatever plays now. Returns at once.
pub fn play_audio(path: &Path, from: Duration) {
    send(Command::Play { path: path.to_path_buf(), from }, AudioStatus::Playing(from));
}

/// Stop, and close the file. Returns at once.
pub fn stop_audio() {
    send(Command::Stop, AudioStatus::Stopped);
}

/// How the last `play_audio` or `stop_audio` is going. Touches neither disk nor device.
pub fn audio_status() -> AudioStatus {
    shared().status
}

fn send(command: Command, status: AudioStatus) {
    let sender = SENDER.get_or_init(|| {
        let (sender, receiver) = channel();
        let thread = std::thread::Builder::new().name("crow-audio".into()).spawn(move || run(&receiver));
        thread.ok().map(|_| sender)
    });
    // The lock is held over the send, so commands arrive in the order of their numbers.
    let mut shared = shared();
    shared.command += 1;
    let sent = sender.as_ref().is_some_and(|sender| sender.send((shared.command, command)).is_ok());
    shared.status = if sent { status } else { AudioStatus::Failed };
}

fn report(command: u64, status: AudioStatus) {
    let mut shared = shared();
    if shared.command == command {
        shared.status = status;
    }
}

fn run(receiver: &Receiver<(u64, Command)>) {
    let mut playing: Option<(u64, Retained<AVAudioPlayer>)> = None;
    loop {
        let next = match &playing {
            Some(_) => receiver.recv_timeout(POLL),
            None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        autoreleasepool(|_| match next {
            Ok(next) => {
                if let Some((_, player)) = playing.take() {
                    // SAFETY: this thread owns the player.
                    unsafe { player.stop() };
                }
                // Of several waiting commands only the last one counts.
                let (command, next) = receiver.try_iter().last().unwrap_or(next);
                if let Command::Play { path, from } = next {
                    playing = start(&path, from).map(|player| (command, player));
                    if playing.is_none() {
                        report(command, AudioStatus::Failed);
                    }
                }
            }
            Err(_) => {
                let Some((command, player)) = &playing else { return };
                // SAFETY: getters on a player this thread owns.
                let (running, at) = unsafe { (player.isPlaying(), player.currentTime()) };
                if running {
                    report(*command, AudioStatus::Playing(Duration::try_from_secs_f64(at).unwrap_or_default()));
                } else {
                    report(*command, AudioStatus::Ended);
                    playing = None;
                }
            }
        });
    }
}

fn start(path: &Path, from: Duration) -> Option<Retained<AVAudioPlayer>> {
    let player = open(path)?;
    // SAFETY: this thread owns the player.
    let started = unsafe {
        player.setCurrentTime(from.as_secs_f64());
        player.play()
    };
    started.then_some(player)
}

fn open(path: &Path) -> Option<Retained<AVAudioPlayer>> {
    if !crate::valid_path(path) {
        return None;
    }
    // SAFETY: a valid file URL; a file that is missing or not audio comes back as an error.
    unsafe { AVAudioPlayer::initWithContentsOfURL_error(AVAudioPlayer::alloc(), &crate::ns_url(path)) }.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `seconds` of silence as a 16-bit mono WAV file.
    fn silence(seconds: u32) -> Vec<u8> {
        let (rate, size) = (8_000u32, 16_000 * seconds);
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + size).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend([1, 0, 1, 0]);
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * 2).to_le_bytes());
        wav.extend([2, 0, 16, 0]);
        wav.extend(b"data");
        wav.extend(size.to_le_bytes());
        wav.resize(wav.len() + size as usize, 0);
        wav
    }

    #[test]
    fn the_duration_is_read_and_a_broken_file_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let (good, bad) = (dir.path().join("good.wav"), dir.path().join("bad.mp3"));
        std::fs::write(&good, silence(3)).unwrap();
        std::fs::write(&bad, "not audio").unwrap();
        assert_eq!(audio_duration(&good), Some(Duration::from_secs(3)));
        assert_eq!(audio_duration(&bad), None);
        assert_eq!(audio_duration(&dir.path().join("missing.wav")), None);
    }
}
