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
//! installed again. Each re-read is one line in `gui.log` (`stage="resync"`), carrying
//! ids and numbers only: no text, DTO or error message of the core.
use std::time::{Duration, Instant};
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

/// One read of the session started by this episode: the subscription that was actually
/// sent after an end, and what it was started for.
#[derive(Clone, Copy)]
struct Attempt {
    cause: Cause,
    /// What the read that ended before it had taken.
    from: Read,
    number: u32,
    delay: Duration,
}

/// The run of re-reads from the first end until a session is installed (or the
/// connection is given up, which is not a completion).
///
/// One line is written for every subscription that was sent again, when its read ends:
/// `reason` is what it was started for, `attempt` its number in this episode, `pages`,
/// `buffer_events` and `buffer_bytes` what it read, `from_*` what the read before it had
/// taken when it ended, and `outcome` how it ended. A pause
/// that is cut short by a reconnect or a stop starts nothing and writes nothing.
#[derive(Default)]
pub(super) struct Episode {
    first: Option<Instant>,
    /// The end that a read follows, and the pause before it, until it is sent.
    pending: Option<(Cause, Read, Duration)>,
    current: Option<Attempt>,
    started: u32,
}

impl Episode {
    /// A read ended and another is to follow on this connection. Returns the pause
    /// before it. The read that ended is a line of its own when it was itself a re-read.
    pub(super) fn abandoned(
        &mut self,
        now: Instant,
        during: During,
        cause: Cause,
        read: Read,
    ) -> Duration {
        self.first.get_or_insert(now);
        if let Some(attempt) = self.current.take() {
            tracing::info!(
                stage = "resync",
                event = "reread",
                outcome = "ended",
                reason = attempt.cause.id(),
                attempt = attempt.number,
                pages = read.pages,
                buffer_events = read.events,
                buffer_bytes = read.bytes,
                delay_ms = millis(attempt.delay),
                from_pages = attempt.from.pages,
                from_buffer_events = attempt.from.events,
                from_buffer_bytes = attempt.from.bytes,
                ended_by = cause.id(),
                ended_during = during.id(),
                "a read of the session on the same connection ended"
            );
        }
        let delay = pace(self.started.saturating_add(1));
        self.pending = Some((cause, read, delay));
        delay
    }

    /// The subscription of the next read is being sent now.
    pub(super) fn started(&mut self) {
        // A read that ended in a way the episode does not follow up is not left open.
        self.failed();
        if let Some((cause, from, delay)) = self.pending.take() {
            self.started = self.started.saturating_add(1);
            self.current = Some(Attempt {
                cause,
                from,
                number: self.started,
                delay,
            });
        }
    }

    /// A session was installed. The line of the read that did it carries the time of the
    /// whole episode, from the first end. Reads that were never installed carry no time.
    pub(super) fn installed(&mut self, now: Instant, read: Read) {
        if let (Some(attempt), Some(first)) = (self.current.take(), self.first) {
            tracing::info!(
                stage = "resync",
                event = "reread",
                outcome = "installed",
                reason = attempt.cause.id(),
                attempt = attempt.number,
                pages = read.pages,
                buffer_events = read.events,
                buffer_bytes = read.bytes,
                delay_ms = millis(attempt.delay),
                from_pages = attempt.from.pages,
                from_buffer_events = attempt.from.events,
                from_buffer_bytes = attempt.from.bytes,
                episode_ms = millis(now.saturating_duration_since(first)),
                "the session was read again on the same connection"
            );
        }
        *self = Self::default();
    }

    /// The read failed in a way that is not another resync (the connection is retried
    /// as before). Its line has no read numbers; the episode goes on from the same cause.
    pub(super) fn failed(&mut self) {
        if let Some(attempt) = self.current.take() {
            tracing::info!(
                stage = "resync",
                event = "reread",
                outcome = "failed",
                reason = attempt.cause.id(),
                attempt = attempt.number,
                delay_ms = millis(attempt.delay),
                from_pages = attempt.from.pages,
                from_buffer_events = attempt.from.events,
                from_buffer_bytes = attempt.from.bytes,
                "a read of the session on the same connection failed"
            );
            self.pending = Some((attempt.cause, attempt.from, attempt.delay));
        }
    }

    /// The connection is given up (lost, stopped, restarted): the episode never completes.
    pub(super) fn left(&mut self) {
        if let Some(attempt) = self.current.take() {
            tracing::info!(
                stage = "resync",
                event = "reread",
                outcome = "left",
                reason = attempt.cause.id(),
                attempt = attempt.number,
                delay_ms = millis(attempt.delay),
                from_pages = attempt.from.pages,
                from_buffer_events = attempt.from.events,
                from_buffer_bytes = attempt.from.bytes,
                "a read of the session on the same connection was left"
            );
        }
        *self = Self::default();
    }

    /// Whether a re-read is under way: the screen still shows a cut that is being replaced.
    pub(super) fn active(&self) -> bool {
        self.first.is_some()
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

    #[test]
    fn each_sent_subscription_is_one_line_and_the_install_carries_the_time_from_the_first_end_once()
    {
        let start = Instant::now();
        let lines = captured(|| {
            let mut episode = Episode::default();
            let read = Read {
                pages: 3,
                events: 256,
                bytes: 1000,
            };
            // The original read ends: nothing was re-read yet, so there is no line.
            assert_eq!(
                episode.abandoned(start, During::Snapshot, Cause::BufferEvents, read),
                Duration::ZERO
            );
            episode.started();
            assert_eq!(
                episode.abandoned(
                    start + Duration::from_millis(40),
                    During::Snapshot,
                    Cause::Core(ResyncReason::SlowSubscriber),
                    read,
                ),
                Duration::from_millis(200)
            );
            episode.started();
            episode.installed(
                start + Duration::from_millis(900),
                Read {
                    pages: 7,
                    events: 2,
                    bytes: 90,
                },
            );
            // Nothing after an install that followed no end.
            episode.installed(start + Duration::from_secs(5), Read::default());
        });
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(lines[0].contains("outcome=\"ended\""), "{}", lines[0]);
        assert!(lines[0].contains("reason=\"buffer_events\""));
        assert!(lines[0].contains("ended_by=\"core_slow_subscriber\""));
        assert!(lines[0].contains("attempt=1"));
        assert!(lines[0].contains("pages=3"));
        assert!(lines[0].contains("buffer_events=256"));
        assert!(lines[0].contains("buffer_bytes=1000"));
        assert!(!lines[0].contains("episode_ms"), "{}", lines[0]);
        assert!(lines[1].contains("outcome=\"installed\""), "{}", lines[1]);
        assert!(lines[1].contains("reason=\"core_slow_subscriber\""));
        assert!(lines[1].contains("attempt=2"));
        assert!(lines[1].contains("delay_ms=200"));
        assert!(lines[1].contains("pages=7"));
        assert!(lines[1].contains("from_buffer_events=256"));
        assert!(
            lines[1].contains("episode_ms=900"),
            "from the first end, not the last: {}",
            lines[1]
        );
    }

    #[test]
    fn a_pause_that_is_cut_short_starts_no_read_and_writes_no_line() {
        let now = Instant::now();
        let lines = captured(|| {
            let mut episode = Episode::default();
            episode.abandoned(now, During::Session, Cause::ReadSnapshot, Read::default());
            assert!(episode.active());
            episode.left();
            assert!(!episode.active());
        });
        assert!(lines.is_empty(), "{lines:#?}");
    }

    #[test]
    fn a_read_that_is_left_or_fails_for_another_reason_is_a_line_without_a_completion_time() {
        let now = Instant::now();
        let lines = captured(|| {
            let mut episode = Episode::default();
            episode.abandoned(now, During::Session, Cause::ReadSnapshot, Read::default());
            episode.started();
            episode.failed();
            episode.started();
            episode.left();
            episode.installed(now + Duration::from_secs(3), Read::default());
        });
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(lines[0].contains("outcome=\"failed\""), "{}", lines[0]);
        assert!(lines[0].contains("reason=\"read_snapshot\""));
        assert!(lines[1].contains("outcome=\"left\""), "{}", lines[1]);
        assert!(lines[1].contains("attempt=2"));
        assert!(lines.iter().all(|line| !line.contains("episode_ms")));
    }
}
