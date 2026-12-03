//! Durable scheduled reminders, distinct from the runtime's plan reminders.
//! Timestamps supplied here are UTC Unix nanoseconds, not local time.

use crate::lane_delivery::LaneDeliveryClaim;
use serde::{Deserialize, Serialize};

pub const REMINDER_ACTIVE_LIMIT: u32 = 8;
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
sql_enum!(ReminderDelay {
    StartupOverdue => "startup_overdue", Archived => "archived", Stopped => "stopped",
    TurnBoundary => "turn_boundary", Retry => "retry",
});
sql_enum!(ReminderWake {
    Running => "running", Restored => "restored",
});
sql_enum!(ReminderFailure {
    ProjectChanged => "project_changed", IneligibleRootRole => "ineligible_root_role",
});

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
