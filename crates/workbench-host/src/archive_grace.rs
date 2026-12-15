//! The grace between an archive and the deletion of the archived thread's
//! temporary files: its scratch directory and its attachments
//! (`[storage.thread_retention] archived_temp_file_delete_after_days`).
//!
//! The archive itself is never delayed. Every place that would delete those
//! files because of an archive asks [`archive_cleanup_due`] first, with the
//! archive time it already established from the canonical source:
//!
//! - an ordinary family archive: the family's saved `archived_at` (Unix
//!   seconds, see [`ArchiveGrace::family_due`]);
//! - an archive by a lane close only: the time the closed-lane sweep decided the archive
//!   (`CloseProjection.archive_at_ns`: `lanes.close_archived_at_ns`, or the
//!   `lane_closes.archive_at_ns` of a close recorded before v118), in nanoseconds
//!   (see [`ArchiveGrace::close_due`]).
//!
//! Nothing records a deadline: an archive still in its grace is found again by
//! the existing archive cleanup scan and the cold start sweep, which compare
//! the saved time with the clock each time they look.
use std::sync::Arc;

use workspace_state::ResolvedState;

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const NANOS_PER_DAY: i128 = 86_400 * NANOS_PER_SECOND;

/// Whether the temporary files of an archive made at `archived_at_ns` may be
/// deleted at `now_ns`, `after_days` 24-hour days later.
///
/// Call it only once a valid archive reason was established. `None` stands for
/// a resolved archived family that has no time (an archive older than the
/// time), which counts as due; an unknown or unreadable reason must never be
/// turned into `None`. `0` days skips only the wait. The sum is taken in
/// `i128`, so no `after_days` can wrap or saturate into an early deletion.
#[must_use]
pub fn archive_cleanup_due(archived_at_ns: Option<i128>, now_ns: i64, after_days: u32) -> bool {
    if after_days == 0 {
        return true;
    }
    let Some(archived_at_ns) = archived_at_ns else {
        return true;
    };
    i128::from(now_ns) >= archived_at_ns + i128::from(after_days) * NANOS_PER_DAY
}

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The configured grace and the clock it is compared with.
#[derive(Clone)]
pub struct ArchiveGrace {
    after_days: u32,
    clock: Clock,
}

impl std::fmt::Debug for ArchiveGrace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveGrace")
            .field("after_days", &self.after_days)
            .finish_non_exhaustive()
    }
}

impl ArchiveGrace {
    /// `after_days` over the system clock.
    #[must_use]
    pub fn new(after_days: u32) -> Self {
        Self {
            after_days,
            clock: Arc::new(system_now_ns),
        }
    }

    /// The grace configured in `config` (read once at core start, like the
    /// other retention settings).
    #[must_use]
    pub fn from_config(config: &config::Config) -> Self {
        Self::new(
            config
                .storage
                .thread_retention
                .archived_temp_file_delete_after_days,
        )
    }

    /// No grace: the temporary files go at the first lawful chance, as before
    /// the setting existed.
    #[must_use]
    pub fn immediate() -> Self {
        Self::new(0)
    }

    /// The same grace over an injected clock (Unix nanoseconds).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_clock(mut self, clock: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    #[must_use]
    pub fn after_days(&self) -> u32 {
        self.after_days
    }

    /// The current time of this grace's clock, Unix nanoseconds.
    #[must_use]
    pub fn now_ns(&self) -> i64 {
        (self.clock)()
    }

    /// Whether a family archive's temporary files may go at `now_ns`. Only a
    /// resolved, archived family can be due; anything else keeps the files.
    #[must_use]
    pub fn family_due(&self, state: &ResolvedState, now_ns: i64) -> bool {
        state.is_resolved()
            && state.archived
            && archive_cleanup_due(
                state
                    .archived_at
                    .map(|seconds| i128::from(seconds) * NANOS_PER_SECOND),
                now_ns,
                self.after_days,
            )
    }

    /// Whether a matched current close archive at `archived_at_ns` (the oldest
    /// matched reason, never rounded) may lose its temporary files at `now_ns`.
    #[must_use]
    pub fn close_due(&self, archived_at_ns: i64, now_ns: i64) -> bool {
        archive_cleanup_due(Some(i128::from(archived_at_ns)), now_ns, self.after_days)
    }
}

fn system_now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use workspace_state::{FamilyUnresolved, ThreadId};

    const DAY: i64 = 86_400 * 1_000_000_000;

    // Given: an archive at a fixed instant / When: the grace is compared around its end
    // Then: one nanosecond before is kept, the exact end and later are due
    #[test]
    fn the_grace_ends_exactly_after_the_configured_days() {
        let at = 1_000 * DAY + 123;
        assert!(!archive_cleanup_due(Some(at.into()), at + DAY - 1, 1));
        assert!(archive_cleanup_due(Some(at.into()), at + DAY, 1));
        assert!(archive_cleanup_due(Some(at.into()), at + DAY + 1, 1));
        assert!(!archive_cleanup_due(Some(at.into()), at + 3 * DAY - 1, 3));
        assert!(!archive_cleanup_due(Some(at.into()), at, 1));
    }

    // Given: no grace / When: compared at, before or long before the archive
    // Then: always due, without waiting for any time
    #[test]
    fn zero_days_never_waits() {
        let at = 1_000 * DAY;
        for now in [at, at - DAY, i64::MIN, 0] {
            assert!(archive_cleanup_due(Some(at.into()), now, 0));
        }
    }

    // Given: an archive time later than the clock / When: compared with a positive grace
    // Then: kept (the grace counts from the saved time, not from the comparison)
    #[test]
    fn a_future_archive_time_keeps_the_files() {
        let now = 1_000 * DAY;
        assert!(!archive_cleanup_due(Some((now + 1).into()), now, 1));
    }

    // Given: the largest grace and the largest archive time / When: compared at the end of time
    // Then: no overflow makes it due early
    #[test]
    fn huge_grace_never_wraps_into_an_early_deletion() {
        assert!(!archive_cleanup_due(
            Some(i64::MAX.into()),
            i64::MAX,
            u32::MAX
        ));
        assert!(!archive_cleanup_due(Some(0), i64::MAX, u32::MAX));
        assert!(!archive_cleanup_due(
            Some(i128::from(i64::MAX) * 1_000_000_000),
            i64::MAX,
            1
        ));
    }

    // Given: an archived family without a time (an older archive) / When: compared
    // Then: due at once, whatever the grace
    #[test]
    fn an_archive_without_a_time_is_due() {
        assert!(archive_cleanup_due(None, 0, u32::MAX));
    }

    fn state(archived: bool, at: Option<i64>, resolved: bool) -> ResolvedState {
        ResolvedState {
            family: if resolved {
                Ok(ThreadId::new("root"))
            } else {
                Err(FamilyUnresolved::Cycle {
                    thread: ThreadId::new("root"),
                })
            },
            archived,
            archived_at: at,
            archive_revision: 1,
            pinned: false,
            pin_revision: 0,
        }
    }

    // Given: family states / When: their grace is checked
    // Then: seconds are compared in nanoseconds; only a resolved archived family can be due
    #[test]
    fn family_grace_uses_the_saved_seconds_and_needs_a_resolved_archive() {
        let grace = ArchiveGrace::new(1);
        let at_s = 1_000 * 86_400;
        let at_ns = at_s * 1_000_000_000;
        assert!(!grace.family_due(&state(true, Some(at_s), true), at_ns + DAY - 1));
        assert!(grace.family_due(&state(true, Some(at_s), true), at_ns + DAY));
        assert!(grace.family_due(&state(true, None, true), 0));
        assert!(!grace.family_due(&state(false, None, true), i64::MAX));
        assert!(!grace.family_due(&state(true, None, false), i64::MAX));
        assert!(!ArchiveGrace::immediate().family_due(&state(false, None, true), 0));
        assert!(ArchiveGrace::immediate().family_due(&state(true, Some(at_s), true), 0));
    }

    // Given: a close archive with a nanosecond fraction / When: compared around the end
    // Then: the fraction is kept, not rounded to seconds
    #[test]
    fn close_grace_keeps_nanoseconds() {
        let grace = ArchiveGrace::new(1);
        let at = 1_000 * DAY + 999_999_999;
        assert!(!grace.close_due(at, at + DAY - 1));
        assert!(grace.close_due(at, at + DAY));
    }

    #[test]
    fn the_injected_clock_is_the_one_read() {
        let grace = ArchiveGrace::new(1).with_clock(|| 42);
        assert_eq!(grace.now_ns(), 42);
        assert_eq!(grace.after_days(), 1);
    }
}
