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

/// The run of re-reads from the first end until a session is installed (or the
/// connection is given up, which is not a completion).
#[derive(Default)]
pub(super) struct Episode {
    first: Option<Instant>,
    attempts: u32,
}

impl Episode {
    /// A read ended and another follows on this connection. Returns the pause before it.
    pub(super) fn abandoned(
        &mut self,
        now: Instant,
        during: During,
        cause: Cause,
        read: Read,
    ) -> Duration {
        self.first.get_or_insert(now);
        self.attempts = self.attempts.saturating_add(1);
        let delay = pace(self.attempts);
        tracing::info!(
            stage = "resync",
            event = "retry",
            reason = cause.id(),
            during = during.id(),
            attempt = self.attempts,
            pages = read.pages,
            buffer_events = read.events,
            buffer_bytes = read.bytes,
            delay_ms = millis(delay),
            "reading the session again on the same connection"
        );
        delay
    }

    /// A session was installed. After at least one re-read, one line says how long the
    /// whole episode took, from the first end. Reads that were never installed are not a
    /// completion and carry no time.
    pub(super) fn installed(&mut self, now: Instant, read: Read) {
        if let Some(first) = self.first.take() {
            tracing::info!(
                stage = "resync",
                event = "installed",
                attempts = self.attempts,
                pages = read.pages,
                buffer_events = read.events,
                buffer_bytes = read.bytes,
                episode_ms = millis(now.saturating_duration_since(first)),
                "the session was read again on the same connection"
            );
        }
        self.attempts = 0;
    }

    /// The connection is given up (lost, stopped, restarted): the episode never completes.
    pub(super) fn left(&mut self) {
        self.first = None;
        self.attempts = 0;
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
    fn each_re_read_is_one_line_and_the_install_carries_the_time_from_the_first_end_once() {
        let start = Instant::now();
        let lines = captured(|| {
            let mut episode = Episode::default();
            let read = Read {
                pages: 3,
                events: 256,
                bytes: 1000,
            };
            assert_eq!(
                episode.abandoned(start, During::Snapshot, Cause::BufferEvents, read),
                Duration::ZERO
            );
            assert_eq!(
                episode.abandoned(
                    start + Duration::from_millis(40),
                    During::Snapshot,
                    Cause::Core(ResyncReason::SlowSubscriber),
                    Read::default(),
                ),
                Duration::from_millis(200)
            );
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
        assert_eq!(lines.len(), 3, "{lines:#?}");
        assert!(lines[0].contains("event=\"retry\""), "{}", lines[0]);
        assert!(lines[0].contains("reason=\"buffer_events\""));
        assert!(lines[0].contains("attempt=1"));
        assert!(lines[0].contains("pages=3"));
        assert!(lines[0].contains("buffer_events=256"));
        assert!(lines[0].contains("buffer_bytes=1000"));
        assert!(lines[1].contains("reason=\"core_slow_subscriber\""));
        assert!(lines[1].contains("attempt=2"));
        assert!(lines[1].contains("delay_ms=200"));
        assert!(lines[2].contains("event=\"installed\""), "{}", lines[2]);
        assert!(lines[2].contains("attempts=2"));
        assert!(
            lines[2].contains("episode_ms=900"),
            "from the first end, not the last: {}",
            lines[2]
        );
        assert!(lines[2].contains("pages=7"));
        assert!(
            !lines
                .iter()
                .any(|line| line[..].contains("episode_ms") && line.contains("retry")),
            "an attempt that was not installed has no completion time"
        );
    }

    #[test]
    fn leaving_the_connection_ends_the_episode_without_a_completion() {
        let now = Instant::now();
        let lines = captured(|| {
            let mut episode = Episode::default();
            episode.abandoned(now, During::Session, Cause::ReadSnapshot, Read::default());
            episode.left();
            episode.installed(now + Duration::from_secs(3), Read::default());
        });
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(lines[0].contains("during=\"session\""));
        assert!(lines[0].contains("reason=\"read_snapshot\""));
    }
}
