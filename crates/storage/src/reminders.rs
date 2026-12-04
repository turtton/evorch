//! Durable scheduled reminders, distinct from the runtime's plan reminders.
//! Timestamps supplied here are UTC Unix nanoseconds, not local time.

use crate::lane_delivery::LaneDeliveryClaim;
pub use reminder_schedule::{
    Aggregate, End as ReminderEnd, Pattern as ReminderPattern, ResolvedZone,
    Schedule as ReminderSchedule, ScheduleError, ZoneOrigin,
};
use serde::{Deserialize, Serialize};

/// What a listing says in place of a row whose series data cannot be read.
pub const INVALID_REMINDER_DATA: &str = "Invalid reminder data";

pub const REMINDER_ACTIVE_LIMIT: u32 = 8;
/// Recurring series an agent has open on one thread, across runs. Each takes one of the
/// [`REMINDER_ACTIVE_LIMIT`] slots however many occurrences remain.
pub const REMINDER_AGENT_SERIES_LIMIT: u32 = 2;
pub const REMINDER_BODY_BYTES: usize = 2048;
const MINUTE_NS: i64 = 60_000_000_000;
pub const REMINDER_MIN_DELAY_NS: i64 = 5 * MINUTE_NS;
pub const REMINDER_DAY_NS: i64 = 24 * 60 * MINUTE_NS;
pub const REMINDER_MAX_DELAY_NS: i64 = 180 * REMINDER_DAY_NS;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum ReminderCreator {
    Human,
    Agent { run_id: String, role: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderTime {
    Absolute(i64),
    AfterNs(i64),
}

pub struct NewReminder {
    pub project_id: String,
    pub thread_id: String,
    pub creator: ReminderCreator,
    pub creation_key: String,
    pub time: ReminderTime,
    pub body: String,
}

/// A recurring reminder. `timezone` is what the registrant gave (None when omitted) and
/// `host_zone` the registering core's own IANA zone, used only when `timezone` is omitted
/// on a weekday rule; the zone that results is saved with the series.
pub struct NewReminderSeries {
    pub project_id: String,
    pub thread_id: String,
    pub creator: ReminderCreator,
    pub creation_key: String,
    pub body: String,
    pub pattern: ReminderPattern,
    pub timezone: Option<String>,
    pub host_zone: Option<String>,
    pub end: ReminderEnd,
}

macro_rules! sql_enum {
    ($name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant),+ }
        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $value),+ }
            }
        }
        impl rusqlite::types::FromSql for $name {
            fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
                match value.as_str()? {
                    $($value => Ok(Self::$variant),)+
                    _ => Err(rusqlite::types::FromSqlError::InvalidType),
                }
            }
        }
    };
}

sql_enum!(ReminderState {
    Scheduled => "scheduled", Pending => "pending", Delivered => "delivered",
    Cancelled => "cancelled", Failed => "failed",
});
impl ReminderState {
    pub const fn is_undelivered(self) -> bool {
        matches!(self, Self::Scheduled | Self::Pending)
    }
}

/// What a person re-registers from: the registration's first row, which keeps the
/// original text, registrant and rule, and whether anything of it is still undelivered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReminderTemplate {
    pub first: Reminder,
    pub active: bool,
}

sql_enum!(ReminderDelay {
    StartupOverdue => "startup_overdue", Archived => "archived", Stopped => "stopped",
    TurnBoundary => "turn_boundary", Retry => "retry",
});
sql_enum!(ReminderWake {
    Running => "running", Restored => "restored",
});
sql_enum!(ReminderFailure {
    ProjectChanged => "project_changed", IneligibleRootRole => "ineligible_root_role",
    InvalidRecurrence => "invalid_recurrence",
});

/// The series a delivery row belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum ReminderSeries {
    Valid(SeriesRow),
    /// The series columns of this row cannot be read, or its first row is missing, belongs to
    /// another thread or project, or holds a rule that does not decode. Nothing else about
    /// the series is trusted.
    Invalid {
        series_id: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SeriesRow {
    /// The first row's id: what a registration, a listing and a cancel call the series.
    pub series_id: String,
    /// Number of the first occurrence this row stands for.
    pub index: u32,
    pub schedule: ReminderSchedule,
    /// The last occurrence this row consumed and its scheduled time (delivered rows).
    pub covered_end_index: Option<u32>,
    pub covered_last_due_ns: Option<i64>,
}

/// Id of the delivery row that starts at occurrence `index` of a series; the first row
/// (index 1) keeps the registration id.
pub fn series_row_id(series_id: &str, index: u32) -> String {
    if index == 1 {
        series_id.to_owned()
    } else {
        format!("{series_id}-{index}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Reminder {
    pub id: String,
    pub project_id: String,
    pub thread_id: String,
    pub created_at_ns: i64,
    pub due_at_ns: i64,
    pub body: String,
    pub creator: ReminderCreator,
    pub state: ReminderState,
    pub fired_at_ns: Option<i64>,
    pub delivered_at_ns: Option<i64>,
    pub receiver_run_id: Option<String>,
    pub wake_kind: Option<ReminderWake>,
    pub delay_reason: Option<ReminderDelay>,
    pub failure_code: Option<ReminderFailure>,
    pub revision: u64,
    pub series: Option<ReminderSeries>,
}

impl Reminder {
    /// What a registration, a listing and a cancel call this reminder: the series id for a
    /// readable recurring one, otherwise its own id. `id` is the delivery row. A row whose
    /// series data does not read gets its own id only: the series id it stores cannot be
    /// trusted to name a series of this thread, so it is never offered for cancelling.
    pub fn management_id(&self) -> &str {
        match &self.series {
            Some(ReminderSeries::Valid(row)) => &row.series_id,
            _ => &self.id,
        }
    }

    /// For an undelivered row of a readable series, what a delivery at `now_ns` consumes.
    pub fn series_aggregate(&self, now_ns: i64) -> Option<Result<Aggregate, ScheduleError>> {
        match &self.series {
            Some(ReminderSeries::Valid(row)) => {
                Some(row.schedule.aggregate(row.index, self.due_at_ns, now_ns))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReminderNoticeRef {
    pub notification_id: String,
    pub destination_thread_id: String,
    pub reminder_id: String,
}

pub type ReminderClaim = LaneDeliveryClaim<ReminderNoticeRef>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReminderCounts {
    pub active: u32,
    pub next_ns: Option<i64>,
    pub failed: u32,
    pub history: bool,
    pub stopped: bool,
}

pub struct ReminderChange {
    pub thread_id: String,
    pub id: String,
    pub revision: u64,
}

impl ReminderChange {
    pub fn event(self) -> event_bus::Event {
        event_bus::Event::new(event_bus::EventKind::ReminderChanged {
            thread_id: self.thread_id,
            reminder_id: self.id,
            revision: self.revision,
        })
    }
}

/// Capture before reading the effective sidebar state. Together with the host's
/// sidebar lease this fences lane close/membership changes until the writer runs.
pub struct ReminderArchiveFence {
    pub(crate) ledger: crate::thread_ledger_fence::ThreadLedgerObservation,
    pub(crate) close: crate::thread_ledger_fence::CloseCleanupObservation,
    pub(crate) current_binding: Option<Box<dyn Fn() -> bool + Send>>,
}

impl ReminderArchiveFence {
    pub fn is_current(&self) -> bool {
        self.ledger.is_current()
            && self.close.is_current()
            && self
                .current_binding
                .as_ref()
                .is_none_or(|current| current())
    }

    /// Add the host's current-binding observation to the writer-side fence.
    pub fn with_binding(mut self, is_current: impl Fn() -> bool + Send + 'static) -> Self {
        self.current_binding = Some(Box::new(is_current));
        self
    }
}

impl crate::Database {
    pub fn has_undelivered_reminder(&self, thread: &str) -> Result<bool, crate::StorageError> {
        crate::repo::reminders::has_undelivered(&self.conn, thread)
    }

    pub fn reminder_counts(
        &self,
        thread_ids: &[String],
    ) -> Result<std::collections::BTreeMap<String, ReminderCounts>, crate::StorageError> {
        crate::repo::reminders::counts(&self.conn, thread_ids)
    }

    /// [`Database::reminder_counts`] without the threads whose aggregate does not decode.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails.
    pub fn reminder_counts_lenient(
        &self,
        thread_ids: &[String],
    ) -> Result<
        crate::lenient::Lenient<std::collections::BTreeMap<String, ReminderCounts>>,
        crate::StorageError,
    > {
        crate::repo::reminders::counts_lenient(&self.conn, thread_ids)
    }

    pub fn reminder_delivery(
        &self,
        prompt_id: &str,
    ) -> Result<Option<Reminder>, crate::StorageError> {
        crate::repo::reminders::for_delivery_receipt(&self.conn, prompt_id)
    }

    /// The registration `id` names in `project`/`thread`, for re-registering; `None` when
    /// there is none there. A series whose data does not read is `ReminderRejected`
    /// (`invalid_recurrence`).
    ///
    /// # Errors
    /// Returns an error if SQLite access fails or the series data is unreadable.
    pub fn reminder_template(
        &self,
        project: &str,
        thread: &str,
        id: &str,
    ) -> Result<Option<ReminderTemplate>, crate::StorageError> {
        crate::repo::reminders::template(&self.conn, project, thread, id)
    }

    pub fn reminder_page(
        &self,
        project: &str,
        thread: &str,
        active: bool,
        after: Option<(i64, &str)>,
        limit: u32,
    ) -> Result<Vec<Reminder>, crate::StorageError> {
        crate::repo::reminders::page(&self.conn, project, thread, active, after, limit)
    }
}
