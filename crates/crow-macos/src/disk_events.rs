//! Every change on the boot disk since a past event id, without gaps.
//!
//! One FSEvents stream asked for both the history and what happens now loses events:
//! while `fseventsd` reads hours of history it drops the live ones (`UserDropped` on
//! `/`), and a burst of writes does the same later on. The history on disk still has
//! them. So the live stream starts at "now", a second stream replays the history up
//! to there, and dropped live events are replayed the same way.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dispatch2::{DispatchQueue, DispatchRetained, DispatchTime};

use crate::fsevents::{Event, EventFlags, FsEvents, current_event_id, watch};

/// Dropped events come in bursts: one replay after this long covers them all.
const REPLAY_DELAY: Duration = Duration::from_secs(3);

/// Changed folders, and the event id a later watch can start from without missing any
/// change that no batch up to this one has delivered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    pub events: Vec<Event>,
    pub resume: u64,
}

/// How far the history has been delivered.
#[derive(Debug)]
struct Progress {
    /// The newest id of the last live batch and of the one before. Ids can be slightly
    /// out of order, so only the latter is certain to have nothing missing before it.
    last: u64,
    before: u64,
    /// The running replay: from and up to this id.
    replay: Option<(u64, u64)>,
    /// Where the next replay has to start.
    lost: Option<u64>,
}

impl Progress {
    fn new(now: u64, since: u64) -> Self {
        Self { last: now, before: now, replay: None, lost: (since < now).then_some(since) }
    }

    fn resume(&self) -> u64 {
        let replay = self.replay.map(|(from, _)| from);
        [replay, self.lost].into_iter().flatten().fold(self.before, u64::min)
    }

    /// The changes in a live batch, and whether some were dropped.
    fn live(&mut self, mut events: Vec<Event>) -> (Vec<Event>, bool) {
        let count = events.len();
        events.retain(|event| !recoverable(event.flags));
        let dropped = events.len() < count;
        if dropped {
            self.lost = Some(self.lost.map_or(self.before, |lost| lost.min(self.before)));
        }
        events.retain(|event| !event.flags.history_done());
        if let Some(newest) = events.iter().map(|event| event.id).max() {
            self.before = self.last;
            self.last = self.last.max(newest);
        }
        (events, dropped)
    }

    /// Start the next replay if one is needed and none is running: `(from, up to)`.
    fn start_replay(&mut self, now: u64) -> Option<(u64, u64)> {
        if self.replay.is_some() {
            return None;
        }
        self.replay = Some((self.lost.take()?, now));
        self.replay
    }

    /// The changes in a replayed batch, and whether it was the last.
    fn replayed(&mut self, mut events: Vec<Event>) -> (Vec<Event>, bool) {
        let Some((_, until)) = self.replay else { return (Vec::new(), false) };
        let done = events.iter().any(|event| event.flags.history_done());
        // Later ones, dropped or not, are the live stream's.
        events.retain(|event| !event.flags.history_done() && event.id <= until);
        if done {
            self.replay = None;
        }
        (events, done)
    }
}

/// Dropped between `fseventsd` and this process: the history has the events.
fn recoverable(flags: EventFlags) -> bool {
    flags.contains(EventFlags::USER_DROPPED)
        && !flags.contains(EventFlags::KERNEL_DROPPED)
        && !flags.contains(EventFlags::IDS_WRAPPED)
}

struct Streams {
    progress: Progress,
    live: Option<FsEvents>,
    replay: Option<FsEvents>,
    closed: bool,
}

struct Shared {
    streams: Mutex<Streams>,
    /// Streams are started and stopped here, never from their own callbacks.
    control: DispatchRetained<DispatchQueue>,
    latency: Duration,
    on_batch: Box<dyn Fn(Batch) + Send + Sync>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Streams> {
        self.streams.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `handle` picks the changes out of a stream's events and says whether a replay is
    /// due. The batch goes out under the lock: `resume` must not overtake the events.
    fn deliver(&self, handle: impl FnOnce(&mut Progress) -> (Vec<Event>, bool)) -> bool {
        let mut streams = self.lock();
        if streams.closed {
            return false;
        }
        let (events, due) = handle(&mut streams.progress);
        let resume = streams.progress.resume();
        if !events.is_empty() || due {
            (self.on_batch)(Batch { events, resume });
        }
        due
    }

    fn replay_lost(self: &Arc<Self>) {
        let ended = {
            let mut streams = self.lock();
            if streams.closed || streams.progress.replay.is_some() {
                return;
            }
            streams.replay.take()
        };
        drop(ended);
        let Some((since, until)) = self.lock().progress.start_replay(current_event_id()) else { return };
        tracing::debug!(target: "crow::sizes", "replaying events {since} to {until}");
        let shared = Arc::downgrade(self);
        let stream = watch(since, self.latency, move |events| {
            let Some(shared) = shared.upgrade() else { return };
            if shared.deliver(|progress| progress.replayed(events)) {
                // Ends this stream, and starts the next if the live one lost more.
                let next = shared.clone();
                shared.control.exec_async(move || next.replay_lost());
            }
        });
        if stream.is_none() {
            // No history to be had: say that anything may have changed.
            let lost = EventFlags(EventFlags::MUST_SCAN_SUBDIRS.0 | EventFlags::KERNEL_DROPPED.0);
            self.deliver(|progress| {
                progress.replay = None;
                (vec![Event { path: "/".into(), flags: lost, id: until }], true)
            });
        }
        let mut streams = self.lock();
        if !streams.closed {
            streams.replay = stream;
        }
    }
}

/// A running watch; dropping it stops delivery.
pub struct DiskEvents {
    shared: Arc<Shared>,
}

impl Drop for DiskEvents {
    fn drop(&mut self) {
        let (live, replay) = {
            let mut streams = self.shared.lock();
            streams.closed = true;
            (streams.live.take(), streams.replay.take())
        };
        // Not under the lock: stopping can wait for a callback that wants it.
        drop((live, replay));
    }
}

/// Deliver what changed on the boot disk after `since` (0: from now on), then
/// everything that changes, in batches `latency` apart. Batches can repeat a change
/// and mix old with new ones. `None` when FSEvents cannot start.
pub fn watch_disk(
    since: u64,
    latency: Duration,
    on_batch: impl Fn(Batch) + Send + Sync + 'static,
) -> Option<DiskEvents> {
    let now = current_event_id();
    let since = if since == 0 { now } else { since };
    let shared = Arc::new(Shared {
        streams: Mutex::new(Streams { progress: Progress::new(now, since), live: None, replay: None, closed: false }),
        control: DispatchQueue::new("crow.fsevents.control", None),
        latency,
        on_batch: Box::new(on_batch),
    });
    let events = DiskEvents { shared: shared.clone() };
    let weak = Arc::downgrade(&shared);
    let live = watch(now, latency, move |events| {
        let Some(shared) = weak.upgrade() else { return };
        if shared.deliver(|progress| progress.live(events))
            && let Ok(at) = DispatchTime::try_from(REPLAY_DELAY)
        {
            tracing::debug!(target: "crow::sizes", "live events dropped");
            let next = shared.clone();
            shared.control.after(at, move || next.replay_lost()).ok();
        }
    })?;
    shared.lock().live = Some(live);
    let first = shared.clone();
    shared.control.exec_async(move || first.replay_lost());
    Some(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::mpsc::channel;
    use std::time::Instant;

    fn event(id: u64, flags: u32) -> Event {
        Event { path: PathBuf::from("/a"), flags: EventFlags(flags), id }
    }

    fn dropped(id: u64) -> Event {
        event(id, EventFlags::MUST_SCAN_SUBDIRS.0 | EventFlags::USER_DROPPED.0)
    }

    fn done() -> Event {
        event(0, EventFlags::HISTORY_DONE.0)
    }

    #[test]
    fn resuming_waits_for_the_replay() {
        let mut progress = Progress::new(100, 40);
        assert_eq!(progress.start_replay(100), Some((40, 100)));
        progress.live(vec![event(101, 0), event(105, 0)]);
        assert_eq!(progress.resume(), 40, "quitting now must replay from the start again");
        let (events, finished) = progress.replayed(vec![event(60, 0), event(104, 0), dropped(103)]);
        assert_eq!((events, finished), (vec![event(60, 0)], false), "live ones are the other stream's");
        assert_eq!(progress.replayed(vec![event(99, 0), done()]), (vec![event(99, 0)], true));
        progress.live(vec![event(108, 0)]);
        assert_eq!(progress.resume(), 105, "the batch before the last");
        assert_eq!(progress.start_replay(110), None, "nothing was lost");
    }

    #[test]
    fn dropped_live_events_are_replayed_from_before_the_drop() {
        let mut progress = Progress::new(100, 100);
        assert_eq!(progress.start_replay(100), None);
        progress.live(vec![event(110, 0)]);
        progress.live(vec![event(120, 0)]);
        assert_eq!(progress.live(vec![event(131, 0), dropped(130)]), (vec![event(131, 0)], true));
        progress.live(vec![event(140, 0)]);
        assert_eq!(progress.resume(), 110);
        assert_eq!(progress.start_replay(150), Some((110, 150)));
        // More is lost while that runs: another replay follows.
        progress.live(vec![event(160, 0), dropped(155)]);
        assert_eq!(progress.start_replay(170), None, "one at a time");
        assert!(progress.replayed(vec![done()]).1);
        assert_eq!(progress.start_replay(170), Some((131, 170)));
    }

    #[test]
    fn what_the_history_lost_is_passed_on() {
        let mut progress = Progress::new(100, 40);
        progress.start_replay(100);
        assert_eq!(progress.replayed(vec![dropped(70)]).0, [dropped(70)]);
        let kernel = event(120, EventFlags::KERNEL_DROPPED.0 | EventFlags::USER_DROPPED.0);
        assert_eq!(progress.live(vec![kernel.clone()]), (vec![kernel], false));
    }

    #[test]
    fn past_and_live_changes_both_arrive_and_resume_moves_on() {
        let dir = tempfile::Builder::new().prefix("crow-macos-disk-events-").tempdir().expect("temp dir");
        let root = dir.path().canonicalize().expect("canonical");
        let (past, live) = (root.join("past"), root.join("live"));
        std::fs::create_dir(&past).unwrap();
        std::fs::create_dir(&live).unwrap();
        let since = current_event_id();
        std::fs::write(past.join("file"), b"x").unwrap();
        let (tx, rx) = channel();
        let _watch = watch_disk(since, Duration::from_millis(50), move |batch| {
            tx.send(batch).ok();
        })
        .expect("start");
        std::fs::write(live.join("file"), b"x").unwrap();
        let (mut saw_past, mut saw_live, mut moved_on) = (false, false, false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(saw_past && saw_live && moved_on) {
            let batch = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("a batch in time");
            saw_past |= batch.events.iter().any(|event| event.path == past);
            saw_live |= batch.events.iter().any(|event| event.path == live);
            moved_on |= batch.resume > since;
        }
    }
}
