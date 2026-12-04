//! Pure rules for recurring scheduled reminders.
//!
//! Two rule kinds exist: a fixed interval (`every 3h`) and a set of weekdays at a
//! wall-clock time in an IANA zone (`Mon-Fri 09:00`, or the cron subset
//! `0 9 * * 1-5`, which is normalized and never stored as cron). Nothing here reads the
//! clock, the host's zone or any storage: the caller passes the current time (UTC Unix
//! nanoseconds) and the zone names.
//!
//! A [`Schedule`] enumerates numbered occurrences. Occurrence 1 is the first one at
//! registration; every later occurrence follows from the previous *scheduled* time, so a
//! late delivery never shifts the cadence.

mod pattern;
mod schedule;
mod zone;

pub use pattern::{ParseError, Pattern, Weekdays};
pub use schedule::{Aggregate, End, Occurrence, Plan, Schedule, ScheduleError};
pub use zone::{ResolvedZone, ZoneOrigin};

const MINUTE_NS: i64 = 60_000_000_000;
const DAY_NS: i64 = 24 * 60 * MINUTE_NS;

/// A fixed interval is never shorter than this.
pub const MIN_INTERVAL_MINUTES: u32 = 60;
/// A series has at most this many scheduled occurrences (delivered or not).
pub const MAX_OCCURRENCES: u32 = 30;
/// The first occurrence is at least this far from the registration time.
pub const MIN_LEAD_NS: i64 = 5 * MINUTE_NS;
/// The last occurrence is at most this far from the registration time.
pub const MAX_SPAN_NS: i64 = 180 * DAY_NS;
