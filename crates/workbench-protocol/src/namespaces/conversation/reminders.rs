//! Wire types for the human scheduled-reminder surface.
use crate::{
    ids::{ProjectId, ReminderId, RunId, ThreadId, validate_id},
    queries::PageRequest,
    validation::{ValidationError, check_bytes},
    views::Page,
    wire::{Revision, UnixMillis},
};
use serde::{Deserialize, Serialize};

pub const MAX_REMINDER_BODY_BYTES: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleReminder {
    pub project: ProjectId,
    pub thread: ThreadId,
    pub client_operation_id: String,
    pub due_at: UnixMillis,
    pub body: String,
}

impl ScheduleReminder {
    pub fn validate(&self) -> Result<(), ValidationError> {
        validate_id("client_operation_id", &self.client_operation_id)?;
        check_bytes("body", &self.body, MAX_REMINDER_BODY_BYTES, false)?;
        if self.body.trim().is_empty() {
            return Err(ValidationError::OutOfRange {
                field: "body",
                reason: "must contain non-whitespace text",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelReminder {
    pub project: ProjectId,
    pub thread: ThreadId,
    pub id: ReminderId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderListStatus {
    Active,
    History,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListReminders {
    pub project: ProjectId,
    pub thread: ThreadId,
    pub status: ReminderListStatus,
    pub page: PageRequest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderState {
    Scheduled,
    Pending,
    Delivered,
    Cancelled,
    Failed,
}

impl ReminderState {
    pub const fn is_undelivered(self) -> bool {
        matches!(self, Self::Scheduled | Self::Pending)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReminderCreator {
    Human,
    Agent { run: RunId, role: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderHold {
    Archived,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderDelayReason {
    StartupOverdue,
    Archived,
    Stopped,
    TurnBoundary,
    Retry,
    LateDelivery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderFailure {
    ProjectChanged,
    IneligibleRootRole,
    InvalidRecurrence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderWake {
    Running,
    Restored,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReminderDeliveryView {
    pub id: ReminderId,
    pub creator: ReminderCreator,
    pub due_at: UnixMillis,
    pub delivered_at: UnixMillis,
    pub late_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_reason: Option<ReminderDelayReason>,
    pub receiver_run: RunId,
    pub wake: ReminderWake,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReminderView {
    pub id: ReminderId,
    pub body: String,
    pub creator: ReminderCreator,
    pub due_at: UnixMillis,
    pub state: ReminderState,
    pub revision: Revision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<ReminderHold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<ReminderFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<ReminderDeliveryView>,
}

impl ReminderView {
    pub(crate) fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("body", &self.body, MAX_REMINDER_BODY_BYTES, true)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadReminderSummary {
    pub active_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_due_at: Option<UnixMillis>,
    pub held_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<ReminderHold>,
    pub failed_count: u32,
    pub has_history: bool,
    pub can_schedule: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReminderPage {
    pub summary: ThreadReminderSummary,
    pub reminders: Page<ReminderView>,
}
