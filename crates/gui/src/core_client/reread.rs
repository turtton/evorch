//! Reading the session again on the connection that is still alive.
//!
//! The core ends a subscription with `ResyncRequired` when its projection changes epoch,
//! the subscriber falls behind, or a cursor is too old; the client ends one itself when
//! the events that arrive while a snapshot is paged do not fit its buffer, and a page
//! query can answer `ResyncRequired` too. None of these is a lost core: the transport
//! stands, so the way on is a new `Subscribe` on the same connection, not a disconnect, a
//! live-core probe or a start (the crash budget is not touched).
//!
//! One [`Episode`] is the run of such re-reads from the first end until a session is
//! installed again. Each re-subscribe the send queue accepted is one line in `gui.log` (`stage="resync"`), carrying
//! ids and numbers only: no text, DTO or error message of the core.
use std::time::Duration;
use web_time::Instant;
use workbench_protocol::events::ResyncReason;

/// What the window says while the session is read again; the displayed cut stays as it
/// was until the new one is complete.
pub(crate) const RESYNCING: &str = "Resyncing with the core…";

/// Why a read of the session was given up for another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cause {
    /// The core ended the subscription with this reason.
    Core(ResyncReason),
    /// More events arrived during the snapshot than the buffer holds.
    BufferEvents,
    /// The buffered events were more bytes than the buffer holds.
    BufferBytes,
    /// A snapshot page query answered with the structured `ResyncRequired`.
    ReadSnapshot,
    /// A Stop was refused because the target it was shown changed.
    StopTargetChanged,
    /// The subscription ended without the core's resync notice, on a connection that stands.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Ended,
}

impl Cause {
    /// The id the log carries.
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Core(ResyncReason::CursorTooOld) => "core_cursor_too_old",
            Self::Core(ResyncReason::EpochChanged) => "core_epoch_changed",
            Self::Core(ResyncReason::SlowSubscriber) => "core_slow_subscriber",
            Self::BufferEvents => "buffer_events",
            Self::BufferBytes => "buffer_bytes",
            Self::ReadSnapshot => "read_snapshot",
            Self::StopTargetChanged => "stop_target_changed",
            Self::Ended => "subscription_ended",
        }
    }
}

/// What one read of the snapshot had taken when it ended. `events` and `bytes` count what
/// reached the buffer, including the event that did not fit when the buffer overflowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Read {
    /// Pages received: the one the subscribe returned and each `ReadSnapshot` reply.
    pub pages: u32,
    pub events: usize,
    pub bytes: usize,
}

/// Where the subscription ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum During {
    /// A running session: nothing of a snapshot had been read.
    Session,
    /// The snapshot was being paged.
    Snapshot,
}

impl During {
    fn id(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Snapshot => "snapshot",
        }
    }
}

/// The first re-read waits for nothing: a core that changed epoch has a cut for the new
/// one at once. Only when no stable cut comes, read after read, is there a growing pause,
/// so that a core that keeps invalidating is not asked in a tight loop.
const PACE_BASE: Duration = Duration::from_millis(200);
const PACE_MAX: Duration = Duration::from_secs(5);

fn pace(attempt: u32) -> Duration {
    match attempt {
        0 | 1 => Duration::ZERO,
        n => PACE_BASE
            .saturating_mul(1u32.checked_shl(n - 2).unwrap_or(u32::MAX))
            .min(PACE_MAX),
    }
}

/// What one open of the session has done so far, readable from outside while it runs and
/// after it is dropped: the actor cancels the open for a Reconnect or a Shutdown, and the
/// line of the re-read it was still has to say what it had taken.
#[derive(Default)]
pub(super) struct Progress(std::sync::Mutex<(bool, Read)>);

impl Progress {
    /// The send queue accepted the subscribe.
    pub(super) fn accept(&self) {
        self.lock().0 = true;
    }

    pub(super) fn set(&self, read: Read) {
        self.lock().1 = read;
    }

    fn state(&self) -> (bool, Read) {
        *self.lock()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (bool, Read)> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One re-subscribe the send queue accepted, and what it was started for.
#[derive(Clone, Copy)]
struct Attempt {
    cause: Cause,
    /// What the read that ended before it had taken.
    from: Read,
    number: u32,
    delay: Duration,
}

/// How an accepted re-subscribe ended.
enum Outcome {
    /// Another re-read follows: the read ended with this cause, at this stage.
    Ended(Cause, During),
    Installed(Instant),
    /// Failed in a way the episode does not follow up (the connection is retried as before).
    Failed,
    /// The connection was reconnected or stopped meanwhile.
    Left,
}

/// The run of re-reads from the first end until a session is installed (or the
/// connection is given up, which is not a completion).
///
/// The unit of a line is **a re-subscribe that the client's send queue accepted** (not
/// one that was merely meant: a pause cut short, a connection that was already closed,
/// or a request refused before it was queued write nothing). It is not a count of frames
/// the writer put on the wire: nothing the client offers says when that happened.
/// The line is written when the read of that subscribe ends: `reason` is what it was
/// started for, `attempt` its number in this episode, `pages`, `buffer_events` and
/// `buffer_bytes` what this read had taken (zero when nothing arrived), `from_*` what the
/// read before it had taken when it ended, and `outcome` how it ended.
#[derive(Default)]
pub(super) struct Episode {
    first: Option<Instant>,
    /// The end that a read follows, and the pause before it, until a subscribe is accepted.
    pending: Option<(Cause, Read, Duration)>,
    started: u32,
}

impl Episode {
    /// A read in a running session ended: another follows. Returns the pause before it.
    pub(super) fn session_ended(&mut self, now: Instant, cause: Cause) -> Duration {
        self.settle(
            now,
            Outcome::Ended(cause, During::Session),
            (false, Read::default()),
        )
    }

    /// A read of the snapshot ended, and another is to follow on this connection.
    pub(super) fn ended(
        &mut self,
        now: Instant,
        during: During,
        cause: Cause,
        progress: &Progress,
    ) -> Duration {
        self.settle(now, Outcome::Ended(cause, during), progress.state())
    }

    /// A session was installed. The line of the read that did it carries the time of the
    /// whole episode, from the first end.
    pub(super) fn installed(&mut self, now: Instant, progress: &Progress) {
        self.settle(now, Outcome::Installed(now), progress.state());
    }

    pub(super) fn failed(&mut self, progress: &Progress) {
        self.settle(Instant::now(), Outcome::Failed, progress.state());
    }

    pub(super) fn left(&mut self, progress: &Progress) {
        self.settle(Instant::now(), Outcome::Left, progress.state());
    }

    /// The connection is given up (lost, stopped, restarted): the episode never completes.
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether a re-read is under way: the screen still shows a cut that is being replaced.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) fn active(&self) -> bool {
        self.first.is_some()
    }

    fn settle(
        &mut self,
        now: Instant,
        outcome: Outcome,
        (accepted, read): (bool, Read),
    ) -> Duration {
        if let Outcome::Ended(..) = outcome {
            self.first.get_or_insert(now);
        }
        // Only a re-read has a line, and only once the send queue took its subscribe.
        let attempt = match self.pending {
            Some((cause, from, delay)) if accepted => {
                self.pending = None;
                self.started = self.started.saturating_add(1);
                Some(Attempt {
                    cause,
                    from,
                    number: self.started,
                    delay,
                })
            }
            _ => None,
        };
        if let Some(attempt) = attempt {
            self.write(attempt, &outcome, read);
        }
        match outcome {
            Outcome::Ended(cause, _) => {
                let delay = pace(self.started.saturating_add(1));
                self.pending = Some((cause, read, delay));
                delay
            }
            Outcome::Failed => {
                if let Some(attempt) = attempt {
                    self.pending = Some((attempt.cause, attempt.from, attempt.delay));
                }
                Duration::ZERO
            }
            Outcome::Installed(_) | Outcome::Left => {
                self.reset();
                Duration::ZERO
            }
        }
    }

    fn write(&self, attempt: Attempt, outcome: &Outcome, read: Read) {
        macro_rules! line {
            ($outcome:literal, $($extra:tt)*) => {
                tracing::info!(
                    stage = "resync",
                    event = "resubscribe_accepted",
                    outcome = $outcome,
                    reason = attempt.cause.id(),
                    attempt = attempt.number,
                    pages = read.pages,
                    buffer_events = read.events,
                    buffer_bytes = read.bytes,
                    from_pages = attempt.from.pages,
                    from_buffer_events = attempt.from.events,
                    from_buffer_bytes = attempt.from.bytes,
                    delay_ms = millis(attempt.delay),
                    $($extra)*
                )
            };
        }
        match *outcome {
            Outcome::Ended(cause, during) => line!(
                "ended",
                ended_by = cause.id(),
                ended_during = during.id(),
                "a re-subscribe the send queue accepted ended"
            ),
            Outcome::Installed(now) => line!(
                "installed",
                episode_ms = self
                    .first
                    .map_or(0, |first| millis(now.saturating_duration_since(first))),
                "a re-subscribe the send queue accepted installed the session"
            ),
            Outcome::Failed => line!("failed", "a re-subscribe the send queue accepted failed"),
            Outcome::Left => line!(
                "left",
                "a re-subscribe the send queue accepted was left with the connection"
            ),
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn captured(run: impl FnOnce()) -> Vec<String> {
        let log = Captured::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        String::from_utf8(log.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn the_first_re_read_is_immediate_and_a_run_of_failures_is_paced_up_to_a_bound() {
        let delays: Vec<_> = (1..=9).map(pace).collect();
        assert_eq!(
            delays,
            [
                Duration::ZERO,
                Duration::from_millis(200),
                Duration::from_millis(400),
                Duration::from_millis(800),
                Duration::from_millis(1600),
                Duration::from_millis(3200),
                PACE_MAX,
                PACE_MAX,
                PACE_MAX,
            ]
        );
        assert_eq!(pace(u32::MAX), PACE_MAX, "no shift overflow");
    }

    #[test]
    fn every_cause_has_its_own_id_and_the_core_ones_carry_the_reason() {
        let ids = [
            Cause::Core(ResyncReason::CursorTooOld),
            Cause::Core(ResyncReason::EpochChanged),
            Cause::Core(ResyncReason::SlowSubscriber),
            Cause::BufferEvents,
            Cause::BufferBytes,
            Cause::ReadSnapshot,
        ]
        .map(Cause::id);
        let mut distinct = ids.to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), ids.len());
        assert_eq!(ids[1], "core_epoch_changed");
    }

    fn progress(accepted: bool, pages: u32, events: usize, bytes: usize) -> Progress {
        let progress = Progress::default();
        if accepted {
            progress.accept();
        }
        progress.set(Read {
            pages,
            events,
            bytes,
        });
        progress
    }

    #[test]
    fn each_accepted_subscribe_is_one_line_with_its_own_read_and_the_install_carries_the_episode_time()
     {
        let start = Instant::now();
        let lines = captured(|| {
            let mut episode = Episode::default();
            // The original read ends: it was not a re-read, so there is no line.
            assert_eq!(
                episode.ended(
                    start,
                    During::Snapshot,
                    Cause::BufferEvents,
                    &progress(true, 3, 257, 1000),
                ),
                Duration::ZERO
            );
            assert!(episode.active());
            // The first re-read took 1 page and 2 events and ended by the core.
            assert_eq!(
                episode.ended(
                    start + Duration::from_millis(40),
                    During::Snapshot,
                    Cause::Core(ResyncReason::SlowSubscriber),
                    &progress(true, 1, 2, 90),
                ),
                Duration::from_millis(200)
            );
            episode.installed(
                start + Duration::from_millis(900),
                &progress(true, 7, 5, 400),
            );
            assert!(!episode.active());
            // Nothing after an install that followed no end.
            episode.installed(start + Duration::from_secs(5), &progress(true, 1, 0, 0));
        });
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(
            lines[0].contains("event=\"resubscribe_accepted\""),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains("outcome=\"ended\""));
        assert!(lines[0].contains("reason=\"buffer_events\""));
        assert!(lines[0].contains("ended_by=\"core_slow_subscriber\""));
        assert!(lines[0].contains("attempt=1"));
        assert!(lines[0].contains(" pages=1 buffer_events=2 buffer_bytes=90 "));
        assert!(lines[0].contains("from_pages=3 from_buffer_events=257 from_buffer_bytes=1000"));
        assert!(!lines[0].contains("episode_ms"), "{}", lines[0]);
        assert!(lines[1].contains("outcome=\"installed\""), "{}", lines[1]);
        assert!(lines[1].contains("reason=\"core_slow_subscriber\""));
        assert!(lines[1].contains("attempt=2"));
        assert!(lines[1].contains("delay_ms=200"));
        assert!(lines[1].contains(" pages=7 buffer_events=5 buffer_bytes=400 "));
        assert!(lines[1].contains("from_pages=1 from_buffer_events=2 from_buffer_bytes=90"));
        assert!(
            lines[1].contains("episode_ms=900"),
            "from the first end, not the last: {}",
            lines[1]
        );
    }

    #[test]
    fn a_subscribe_the_queue_did_not_accept_is_no_line_and_the_cause_waits_for_the_next() {
        let now = Instant::now();
        let lines = captured(|| {
            let mut episode = Episode::default();
            episode.session_ended(now, Cause::ReadSnapshot);
            // The next open was refused before it was queued (a closed connection).
            episode.failed(&progress(false, 0, 0, 0));
            episode.left(&progress(false, 0, 0, 0));
            assert!(!episode.active());
        });
        assert!(lines.is_empty(), "{lines:#?}");
    }

    #[test]
    fn an_accepted_subscribe_that_fails_or_is_left_is_a_line_with_what_it_had_taken() {
        let now = Instant::now();
        let lines = captured(|| {
            let mut episode = Episode::default();
            episode.session_ended(now, Cause::ReadSnapshot);
            // Accepted, answered with an error before any page.
            episode.failed(&progress(true, 0, 0, 0));
            // The same cause goes on to the next accepted one, which is cut short mid-way.
            episode.left(&progress(true, 2, 3, 120));
        });
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(lines[0].contains("outcome=\"failed\""), "{}", lines[0]);
        assert!(lines[0].contains("reason=\"read_snapshot\""));
        assert!(lines[0].contains("attempt=1"));
        assert!(lines[0].contains(" pages=0 buffer_events=0 buffer_bytes=0 "));
        assert!(lines[1].contains("outcome=\"left\""), "{}", lines[1]);
        assert!(lines[1].contains("attempt=2"));
        assert!(lines[1].contains(" pages=2 buffer_events=3 buffer_bytes=120 "));
        assert!(lines.iter().all(|line| !line.contains("episode_ms")));
    }
}
