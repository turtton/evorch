use crate::pattern::Pattern;
use crate::zone::{ResolvedZone, ZoneOrigin};
use crate::{MAX_OCCURRENCES, MAX_SPAN_NS, MIN_INTERVAL_MINUTES, MIN_LEAD_NS, MINUTE_NS};
use chrono::{DateTime, Datelike, Days, LocalResult, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

/// How a series ends: after a number of scheduled occurrences, or after an instant
/// (UTC Unix nanoseconds, inclusive).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum End {
    Count(u32),
    UntilNs(i64),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScheduleError {
    #[error("no occurrence falls inside the requested range")]
    NoOccurrence,
    #[error("a series has at most {MAX_OCCURRENCES} scheduled occurrences")]
    TooManyOccurrences,
    #[error("the last occurrence must be within 180 days of registration")]
    BeyondHorizon,
    #[error("`{0}` is not an IANA time zone name, e.g. `Asia/Tokyo`")]
    InvalidZone(String),
    #[error("a time zone only applies to weekday rules, not to `every N` intervals")]
    ZoneNotApplicable,
    #[error("the time is out of range")]
    Overflow,
    #[error("the saved schedule is invalid: {0}")]
    Invalid(&'static str),
}

impl ScheduleError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoOccurrence => "schedule_no_occurrence",
            Self::TooManyOccurrences => "schedule_too_many_occurrences",
            Self::BeyondHorizon => "schedule_beyond_horizon",
            Self::InvalidZone(_) => "invalid_zone",
            Self::ZoneNotApplicable => "zone_not_applicable",
            Self::Overflow => "schedule_overflow",
            Self::Invalid(_) => "invalid_schedule",
        }
    }
}

/// The validated outcome of registering a series.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub first_due_ns: i64,
    /// Total scheduled occurrences, 1 to [`MAX_OCCURRENCES`].
    pub occurrences: u32,
    pub last_due_ns: i64,
}

/// One numbered scheduled time of a series; the first is number 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Occurrence {
    pub index: u32,
    pub due_ns: i64,
}

/// What one delivery consumes: the occurrences from the one it started at through
/// `end_index`, and the occurrence that follows, if the series goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aggregate {
    pub end_index: u32,
    pub last_due_ns: i64,
    pub next: Option<Occurrence>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    pattern: String,
    zone: Option<String>,
    zone_origin: Option<ZoneOrigin>,
    end: End,
}

/// A pattern with its resolved zone and its end: everything needed to enumerate
/// occurrences. Saved as JSON holding the normalized pattern text, never as cron.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    pattern: Pattern,
    zone: Option<ResolvedZone>,
    end: End,
}

/// How far ahead a weekday rule is searched; a rule always matches within a year.
const SEARCH_DAYS: u64 = 400;

impl Schedule {
    /// # Errors
    /// [`ScheduleError::Invalid`] when a weekday rule has no zone, an interval has one, an
    /// interval is below the minimum, or a weekday set is empty.
    pub fn new(
        pattern: Pattern,
        zone: Option<ResolvedZone>,
        end: End,
    ) -> Result<Self, ScheduleError> {
        match (&pattern, zone.is_some()) {
            (Pattern::Interval { minutes }, false) if *minutes >= MIN_INTERVAL_MINUTES => {}
            (Pattern::Interval { .. }, false) => {
                return Err(ScheduleError::Invalid("interval below the minimum"));
            }
            (Pattern::Interval { .. }, true) => {
                return Err(ScheduleError::Invalid("an interval has no zone"));
            }
            (Pattern::Weekly { days, hour, minute }, true)
                if !days.is_empty() && *hour < 24 && *minute < 60 => {}
            (Pattern::Weekly { .. }, true) => {
                return Err(ScheduleError::Invalid("invalid weekday rule"));
            }
            (Pattern::Weekly { .. }, false) => {
                return Err(ScheduleError::Invalid("a weekday rule needs a zone"));
            }
        }
        Ok(Self { pattern, zone, end })
    }

    /// [`ResolvedZone::resolve`] then [`Schedule::new`].
    ///
    /// # Errors
    /// Any [`ScheduleError`] of the two.
    pub fn resolve(
        pattern: Pattern,
        explicit_zone: Option<&str>,
        host_zone: Option<&str>,
        end: End,
    ) -> Result<Self, ScheduleError> {
        let zone = ResolvedZone::resolve(&pattern, explicit_zone, host_zone)?;
        Self::new(pattern, zone, end)
    }

    pub const fn pattern(&self) -> &Pattern {
        &self.pattern
    }

    pub const fn zone(&self) -> Option<&ResolvedZone> {
        self.zone.as_ref()
    }

    pub const fn end(&self) -> End {
        self.end
    }

    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// # Errors
    /// [`ScheduleError::Invalid`] for text that is not a schedule written by [`Self::encode`].
    pub fn decode(text: &str) -> Result<Self, ScheduleError> {
        let saved: Saved =
            serde_json::from_str(text).map_err(|_| ScheduleError::Invalid("unreadable"))?;
        let pattern = Pattern::parse(&saved.pattern)
            .map_err(|_| ScheduleError::Invalid("unreadable pattern"))?;
        let zone = match (saved.zone, saved.zone_origin) {
            (Some(name), Some(origin)) => Some(ResolvedZone::from_saved(&name, origin)?),
            (None, None) => None,
            _ => return Err(ScheduleError::Invalid("zone and its origin go together")),
        };
        Self::new(pattern, zone, saved.end)
    }

    /// Validate a new series against its limits and find its first occurrence.
    ///
    /// The first occurrence is `now` plus the interval, or the first weekday time at least
    /// five minutes ahead. Nothing is cut short: zero occurrences, more than
    /// [`MAX_OCCURRENCES`], or a last one beyond the 180-day span is an error.
    ///
    /// # Errors
    /// [`ScheduleError::NoOccurrence`], [`ScheduleError::TooManyOccurrences`],
    /// [`ScheduleError::BeyondHorizon`] or [`ScheduleError::Overflow`].
    pub fn plan(&self, now_ns: i64) -> Result<Plan, ScheduleError> {
        match self.end {
            End::Count(0) => return Err(ScheduleError::NoOccurrence),
            End::Count(n) if n > MAX_OCCURRENCES => return Err(ScheduleError::TooManyOccurrences),
            _ => {}
        }
        let mut next = self.first_due(now_ns)?;
        let (mut index, mut first, mut last) = (0u32, 0i64, 0i64);
        while let Some(due) = next {
            match self.end {
                End::Count(n) if index >= n => break,
                End::UntilNs(until) if due > until => break,
                _ => {}
            }
            if index >= MAX_OCCURRENCES {
                return Err(ScheduleError::TooManyOccurrences);
            }
            if due.checked_sub(now_ns).ok_or(ScheduleError::Overflow)? > MAX_SPAN_NS {
                return Err(ScheduleError::BeyondHorizon);
            }
            index += 1;
            if index == 1 {
                first = due;
            }
            last = due;
            next = self.next_due(due)?;
        }
        if index == 0 {
            return Err(ScheduleError::NoOccurrence);
        }
        Ok(Plan {
            first_due_ns: first,
            occurrences: index,
            last_due_ns: last,
        })
    }

    /// What one delivery at `now_ns` consumes, starting from occurrence `start_index` due
    /// at `start_due_ns`. That occurrence is always included, even if `now_ns` is earlier
    /// (a clock that moved back); later ones are included while their time is `<= now_ns`
    /// and the end allows. The position never moves backwards.
    ///
    /// # Errors
    /// [`ScheduleError::Invalid`] if the start is not an occurrence the end allows, or
    /// [`ScheduleError::Overflow`].
    pub fn aggregate(
        &self,
        start_index: u32,
        start_due_ns: i64,
        now_ns: i64,
    ) -> Result<Aggregate, ScheduleError> {
        if !self.allows(start_index, start_due_ns) {
            return Err(ScheduleError::Invalid("occurrence outside the schedule"));
        }
        let (mut end_index, mut last) = (start_index, start_due_ns);
        loop {
            match self.next_due(last)? {
                Some(due) if due <= now_ns && self.allows(end_index + 1, due) => {
                    end_index += 1;
                    last = due;
                }
                following => {
                    let next = following
                        .filter(|due| self.allows(end_index + 1, *due))
                        .map(|due_ns| Occurrence {
                            index: end_index + 1,
                            due_ns,
                        });
                    return Ok(Aggregate {
                        end_index,
                        last_due_ns: last,
                        next,
                    });
                }
            }
        }
    }

    fn allows(&self, index: u32, due_ns: i64) -> bool {
        (1..=MAX_OCCURRENCES).contains(&index)
            && match self.end {
                End::Count(n) => index <= n,
                End::UntilNs(until) => due_ns <= until,
            }
    }

    fn first_due(&self, now_ns: i64) -> Result<Option<i64>, ScheduleError> {
        match self.pattern {
            Pattern::Interval { minutes } => interval_after(now_ns, minutes).map(Some),
            Pattern::Weekly { .. } => self.weekly_at_or_after(
                now_ns
                    .checked_add(MIN_LEAD_NS)
                    .ok_or(ScheduleError::Overflow)?,
            ),
        }
    }

    fn next_due(&self, previous_ns: i64) -> Result<Option<i64>, ScheduleError> {
        match self.pattern {
            Pattern::Interval { minutes } => interval_after(previous_ns, minutes).map(Some),
            Pattern::Weekly { .. } => {
                self.weekly_at_or_after(previous_ns.checked_add(1).ok_or(ScheduleError::Overflow)?)
            }
        }
    }

    /// The earliest weekday occurrence at or after the instant. A local time that does not
    /// exist (a spring DST gap) is skipped; one that exists twice (autumn) counts once, at
    /// its earlier instant.
    fn weekly_at_or_after(&self, threshold_ns: i64) -> Result<Option<i64>, ScheduleError> {
        let (Pattern::Weekly { days, hour, minute }, Some(zone)) = (&self.pattern, &self.zone)
        else {
            return Err(ScheduleError::Invalid("a weekday rule needs a zone"));
        };
        let time = NaiveTime::from_hms_opt(u32::from(*hour), u32::from(*minute), 0)
            .ok_or(ScheduleError::Invalid("invalid time"))?;
        let local = from_ns(threshold_ns)?.with_timezone(&zone.tz).date_naive();
        // One day back covers a zone offset that puts the local date after the UTC one.
        let start = local
            .checked_sub_days(Days::new(1))
            .ok_or(ScheduleError::Overflow)?;
        for offset in 0..=SEARCH_DAYS {
            let Some(date) = start.checked_add_days(Days::new(offset)) else {
                return Ok(None);
            };
            if !days.contains(date.weekday()) {
                continue;
            }
            let at = match zone.tz.from_local_datetime(&date.and_time(time)) {
                LocalResult::None => continue,
                LocalResult::Single(at) | LocalResult::Ambiguous(at, _) => at,
            };
            let ns = at.timestamp_nanos_opt().ok_or(ScheduleError::Overflow)?;
            if ns >= threshold_ns {
                return Ok(Some(ns));
            }
        }
        Ok(None)
    }
}

fn interval_after(from_ns: i64, minutes: u32) -> Result<i64, ScheduleError> {
    i64::from(minutes)
        .checked_mul(MINUTE_NS)
        .and_then(|step| from_ns.checked_add(step))
        .ok_or(ScheduleError::Overflow)
}

fn from_ns(ns: i64) -> Result<DateTime<Utc>, ScheduleError> {
    let nanos = u32::try_from(ns.rem_euclid(1_000_000_000)).map_err(|_| ScheduleError::Overflow)?;
    DateTime::from_timestamp(ns.div_euclid(1_000_000_000), nanos).ok_or(ScheduleError::Overflow)
}

impl Serialize for Schedule {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Saved {
            pattern: self.pattern.to_string(),
            zone: self.zone.map(|z| z.name().to_owned()),
            zone_origin: self.zone.map(|z| z.origin),
            end: self.end,
        }
        .serialize(serializer)
    }
}
