//! Wire types for the human scheduled-reminder surface.
use crate::{
    ids::{ProjectId, ReminderId, RunId, ThreadId, validate_id},
    queries::PageRequest,
    validation::{ValidationError, check_bytes, check_line},
    views::Page,
    wire::{Revision, UnixMillis},
};
use serde::{Deserialize, Serialize};

pub const MAX_REMINDER_BODY_BYTES: usize = 2048;
/// A recurring rule is a short phrase such as `Mon-Fri 09:00` or `0 9 * * 1-5`.
pub const MAX_REMINDER_RULE_BYTES: usize = 128;
pub const MAX_REMINDER_ZONE_BYTES: usize = 64;

/// How a recurring reminder ends; exactly one is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReminderEnd {
    /// Scheduled occurrences, the first included.
    Count { count: u32 },
    /// The last allowed instant; an occurrence exactly at it counts.
    Until { until: UnixMillis },
}

/// When a reminder is due: once, or on a rule the core normalizes and checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReminderTiming {
    Once {
        due_at: UnixMillis,
    },
    /// `rule` is `every 3h`, weekdays plus `HH:MM` such as `Mon-Fri 09:00`, or cron
    /// `minute hour * * weekdays`. Without `timezone`, a weekday rule uses the core host's
    /// own zone (UTC, said so, when that is unknown).
    Repeat {
        rule: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        end: ReminderEnd,
    },
}

/// Where a series' zone came from; `UtcFallback` means the core host's own zone could not
/// be read, which a person must be told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderZoneOrigin {
    Explicit,
    Host,
    UtcFallback,
}

/// The zone a weekday rule gets when it names none, with where it comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReminderDefaultZone {
    pub name: String,
    pub origin: ReminderZoneOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleReminder {
    pub project: ProjectId,
    pub thread: ThreadId,
    pub client_operation_id: String,
    pub timing: ReminderTiming,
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
        if let ReminderTiming::Repeat { rule, timezone, .. } = &self.timing {
            check_line("rule", rule, MAX_REMINDER_RULE_BYTES, false)?;
            if let Some(zone) = timezone {
                check_line("timezone", zone, MAX_REMINDER_ZONE_BYTES, false)?;
            }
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
    /// The delivery row, which keys this delivery's receipt and history entry.
    pub id: ReminderId,
    /// What registered it, and what cancels or re-registers it: the series for a recurring
    /// reminder, otherwise the same as `id`.
    pub management_id: ReminderId,
    pub creator: ReminderCreator,
    /// The scheduled time of the first occurrence this delivery covers.
    pub due_at: UnixMillis,
    pub delivered_at: UnixMillis,
    pub late_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_reason: Option<ReminderDelayReason>,
    pub receiver_run: RunId,
    pub wake: ReminderWake,
    /// The occurrences of a recurring reminder this one delivery consumed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrences: Option<ReminderOccurrences>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReminderOccurrences {
    pub first_index: u32,
    pub last_index: u32,
    pub covered_count: u32,
    pub last_due_at: UnixMillis,
}

/// What a listed row says about its recurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReminderRepeatView {
    Valid {
        /// The normalized rule, such as `every 3h` or `Mon-Fri 09:00`.
        rule: String,
        /// The zone a weekday rule was registered in; absent for `every N`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zone_origin: Option<ReminderZoneOrigin>,
        end: ReminderEnd,
        /// The number of the first occurrence this row stands for.
        occurrence: u32,
    },
    /// The saved recurrence cannot be read. Nothing of it is shown, and it cannot be
    /// copied or re-registered.
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReminderView {
    pub id: ReminderId,
    /// What cancels or re-registers this row: the series id for a recurring reminder.
    pub management_id: ReminderId,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<ReminderRepeatView>,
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
    /// What a weekday rule is read in when a registration names no zone: the core host's
    /// own, so a form shows the right one even when the list is empty.
    pub default_zone: ReminderDefaultZone,
    pub reminders: Page<ReminderView>,
}

/// Read one registration to re-register it. Nothing is cancelled or registered by asking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetReminderTemplate {
    pub project: ProjectId,
    pub thread: ThreadId,
    /// The management id: the reminder's own id, or the series id.
    pub id: ReminderId,
}

/// What a form starts from to register a reminder again. It exists only for a registration
/// of this project and thread; after a project change the old text and rule are not given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReminderTemplate {
    pub id: ReminderId,
    /// Whether anything of it is still undelivered, so that registering it again would
    /// first have to cancel the original.
    pub active: bool,
    /// The registrant of the original; registering it again is always `Human`.
    pub creator: ReminderCreator,
    /// The text, masked as in a listing.
    pub body: String,
    /// The original timing. A weekday rule carries the zone it was registered in, and an
    /// old `until` or `due_at` may be in the past: a form asks for a current one.
    pub timing: ReminderTiming,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone_origin: Option<ReminderZoneOrigin>,
}

impl ReminderTemplate {
    pub(crate) fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("body", &self.body, MAX_REMINDER_BODY_BYTES, true)
    }
}

/// How many upcoming times a preview lists.
pub const MAX_REMINDER_PREVIEW_UPCOMING: usize = 3;
/// A correction message is a sentence naming an example, not a log.
pub const MAX_REMINDER_PREVIEW_MESSAGE_BYTES: usize = 512;

/// Read what registering a recurring reminder now would register, without registering it.
/// The core applies the rules a registration applies; the thread is only the scope of the
/// question, and nothing is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewReminderSchedule {
    pub project: ProjectId,
    pub thread: ThreadId,
    pub rule: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    pub end: ReminderEnd,
}

impl PreviewReminderSchedule {
    pub(crate) fn validate(&self) -> Result<(), ValidationError> {
        check_line("rule", &self.rule, MAX_REMINDER_RULE_BYTES, false)?;
        if let Some(zone) = &self.timezone {
            check_line("timezone", zone, MAX_REMINDER_ZONE_BYTES, false)?;
        }
        Ok(())
    }
}

/// What a registration made at `now` would be, or why the core would refuse it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReminderSchedulePreview {
    Valid {
        /// The normalized rule, such as `Mon-Fri 09:00`.
        rule: String,
        /// The zone a weekday rule would be registered in; absent for `every N`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zone_origin: Option<ReminderZoneOrigin>,
        /// Scheduled occurrences in total.
        occurrences: u32,
        /// The first occurrences, at most [`MAX_REMINDER_PREVIEW_UPCOMING`].
        upcoming: Vec<UnixMillis>,
        /// The last occurrence.
        last: UnixMillis,
        /// The core's time the preview was made at.
        now: UnixMillis,
    },
    /// A message that says what to correct and gives a working example.
    Invalid { code: String, message: String },
}

impl ReminderSchedulePreview {
    pub(crate) fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::Valid {
                rule,
                timezone,
                upcoming,
                ..
            } => {
                check_line("rule", rule, MAX_REMINDER_RULE_BYTES, false)?;
                if let Some(zone) = timezone {
                    check_line("timezone", zone, MAX_REMINDER_ZONE_BYTES, false)?;
                }
                crate::validation::check_count(
                    "upcoming",
                    upcoming.len(),
                    MAX_REMINDER_PREVIEW_UPCOMING,
                )
            }
            Self::Invalid { code, message } => {
                check_line("code", code, 64, false)?;
                check_bytes(
                    "message",
                    message,
                    MAX_REMINDER_PREVIEW_MESSAGE_BYTES,
                    false,
                )
            }
        }
    }
}
