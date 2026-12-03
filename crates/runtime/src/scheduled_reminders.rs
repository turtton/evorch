//! Agent tools for the durable scheduled reminders: `schedule_reminder`,
//! `list_reminders` and `cancel_reminder`.
//!
//! Not the plan reminders of `conversation_plan`. A scheduled reminder belongs to the
//! caller's own thread; the writer (`storage::reminders`) owns every rule on limits,
//! idempotency, secrets and cancellation, and the delivery worker owns firing. Nothing
//! here wakes a run, and a reminder an agent writes is a note, never new authority.
//!
//! The model-facing schema carries no thread, project, creator, role, run or permission.
//! The thread comes from the runtime's trusted binding of the calling root, and every
//! call re-checks through the host that this run is still the thread's current General
//! Orchestrator root, under the same retention admission and sidebar lease a human
//! registration takes. The clock is never part of a schema or a description: `now` is
//! reported only in a result.

use crate::agent_loop::LoopState;
use crate::lane_delivery::{LaneDeliveryHost, ReminderThread};
use crate::meta::DispatchResult;
use crate::{AgentRuntime, Role, RunId};
use chrono::{DateTime, SecondsFormat, Utc};
use providers::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use storage::{
    StorageError,
    reminders::{
        NewReminder, REMINDER_ACTIVE_LIMIT, REMINDER_BODY_BYTES, REMINDER_DAY_NS, Reminder,
        ReminderChange, ReminderCreator, ReminderTime,
    },
};

pub(crate) const SCHEDULE: &str = "schedule_reminder";
pub(crate) const LIST: &str = "list_reminders";
pub(crate) const CANCEL: &str = "cancel_reminder";

/// Bytes of a reminder body that `list_reminders` returns for each entry.
const PREVIEW_BYTES: usize = 256;
const MINUTE_NS: i64 = 60_000_000_000;
const HOUR_NS: i64 = 60 * MINUTE_NS;

pub(crate) fn spec(name: &str) -> ToolSpec {
    let (description, properties, required) = match name {
        SCHEDULE => (
            "Leave a note for yourself in this conversation thread: when it falls due, the thread's current root agent receives it as a scheduled agent reminder. It is your own note, not a user instruction or a permission; when it arrives, resume work only within the original task scope and under the authority then in effect. Give exactly one of `after` (a delay such as 5m, 24h or 7d: a positive integer without sign or leading zero, then m, h or d; 1d is 24 hours) or `due_at` (an absolute RFC 3339 time with an offset, for example 2030-01-02T03:04:05+09:00). The time must be between 5 minutes and 180 days from now. The body must not be blank and may be at most 2,048 bytes of UTF-8; never put secrets in it. A thread may hold at most 8 undelivered reminders and a reminder you register counts against a limit of 8 per rolling 24 hours that cancelling does not refund. Delivery happens only while evorch is running, so a due reminder can arrive late, and it is never recurring. Returns {id, state, now, due_at} with UTC RFC 3339 times; errors from this tool also report `now`.",
            json!({
                "body": {"type": "string", "description": "What to remember: a short, self-contained note. At most 2,048 bytes; no secrets."},
                "after": {"type": "string", "description": "Delay from now: a positive integer without sign or leading zero, then m (minutes), h (hours) or d (days; 1d = 24 hours). Matches ^[1-9][0-9]*(m|h|d)$. Give this or due_at, not both."},
                "due_at": {"type": "string", "description": "Absolute due time as RFC 3339 with an explicit offset or Z. Give this or after, not both."},
            }),
            vec!["body"],
        ),
        LIST => (
            "List the undelivered reminders (scheduled or waiting to be delivered) of this conversation thread, at most 8: id, due time, source (agent or user), hold reason if any and a bounded preview of the body. Delivered, cancelled and failed reminders are not listed. Takes no arguments.",
            json!({}),
            vec![],
        ),
        CANCEL => (
            "Cancel an undelivered reminder in this thread that an agent registered. A reminder the user registered, one in another thread, and one already delivered cannot be cancelled with this tool. Returns {id, state}.",
            json!({"reminder_id": {"type": "string", "description": "The id from schedule_reminder or list_reminders."}}),
            vec!["reminder_id"],
        ),
        _ => unreachable!("unknown reminder tool {name}"),
    };
    ToolSpec {
        description_overridden: false,
        codex_nullable_closed_v1: false,
        name: name.into(),
        description: description.into(),
        input_schema: json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false}),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleArgs {
    body: String,
    after: Option<String>,
    due_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelArgs {
    reminder_id: String,
}

/// A refusal the model sees. `now` is set for `schedule_reminder` only.
#[derive(Debug)]
struct Refusal {
    code: &'static str,
    message: String,
}

fn refuse(code: &'static str, message: impl Into<String>) -> Refusal {
    Refusal {
        code,
        message: message.into(),
    }
}

fn iso(ns: i64) -> String {
    DateTime::<Utc>::from_timestamp_nanos(ns).to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

/// Everything an operation holds for the caller's thread. Dropping it releases the
/// sidebar lease and the retention admission; neither is held across an `await`.
struct Authority {
    thread: String,
    observed: ReminderThread,
    host: Arc<dyn LaneDeliveryHost>,
    _admission: Box<dyn storage::MutationAdmission>,
}

fn authorize(
    state: &LoopState,
    runtime: &AgentRuntime,
    registering: bool,
) -> Result<Authority, Refusal> {
    let denied = || {
        refuse(
            "not_authorized",
            "Only the conversation's current root Orchestrator can manage its reminders.",
        )
    };
    if state.task.parent.is_some()
        || state.run_config().purpose != crate::RunPurpose::General
        || state.run_role() != Role::Orchestrator
    {
        return Err(denied());
    }
    let run: RunId = state.caller_run_id();
    runtime.validate_run_mutation(run).map_err(|_| denied())?;
    let thread = runtime.goal_thread(run).ok_or_else(denied)?;
    let host = runtime.lane_monitor_host().ok_or_else(|| {
        refuse(
            "unavailable",
            "Reminders are unavailable until the host is ready.",
        )
    })?;
    let admission = runtime.retention_reminder_admission(&thread);
    let observed = host.reminder_thread(&thread, true).map_err(|nack| {
        use storage::lane_delivery::LaneDeliveryNack;
        match nack {
            LaneDeliveryNack::BindingConflict => {
                refuse("busy", "The conversation state changed; try again.")
            }
            LaneDeliveryNack::UnknownThread => denied(),
            _ => refuse("storage_failure", "Reminder storage is unavailable."),
        }
    })?;
    // The thread's *current* root, never the run that happened to register earlier.
    if observed.owner.root_run_id != run.to_string()
        || !matches!(
            runtime.reminder_general_root(&thread, &observed.owner),
            Ok(true)
        )
    {
        return Err(denied());
    }
    if registering && observed.archived {
        return Err(refuse(
            "archived",
            "This conversation is archived; it cannot take a new reminder.",
        ));
    }
    Ok(Authority {
        thread,
        observed,
        host,
        _admission: admission,
    })
}

fn storage_refusal(error: &StorageError) -> Refusal {
    match error {
        // The text of a secret match is deliberately not reflected.
        StorageError::SecretDetected { .. } => refuse(
            "secret_detected",
            "The reminder body appears to contain a secret; nothing was saved.",
        ),
        StorageError::ReminderRejected(code) => match *code {
            "deadline_range" => refuse(
                "deadline_range",
                "A reminder must be due between 5 minutes and 180 days from now.",
            ),
            "invalid_body" => refuse(
                "invalid_body",
                format!(
                    "The body must not be blank and at most {REMINDER_BODY_BYTES} bytes of UTF-8."
                ),
            ),
            "active_limit" => refuse(
                "active_limit",
                format!(
                    "This thread already has {REMINDER_ACTIVE_LIMIT} undelivered reminders; cancel one or wait for delivery."
                ),
            ),
            "agent_daily_limit" => refuse(
                "agent_daily_limit",
                format!(
                    "At most {REMINDER_ACTIVE_LIMIT} reminders can be registered by an agent in 24 hours."
                ),
            ),
            "operation_conflict" => refuse(
                "operation_conflict",
                "This tool call already registered a different reminder.",
            ),
            "already_delivered" => refuse(
                "already_delivered",
                "The reminder was already delivered and cannot be cancelled.",
            ),
            "already_failed" => refuse("already_failed", "The reminder already failed."),
            "archived" => refuse("busy", "The conversation state changed; try again."),
            "unknown_reminder" | "unknown_thread" => refuse(
                "unknown_reminder",
                "No such reminder that an agent may cancel in this thread.",
            ),
            _ => refuse("storage_failure", "Reminder storage rejected the request."),
        },
        StorageError::StaleMutation => refuse("busy", "The conversation state changed; try again."),
        StorageError::Tombstoned { .. } => refuse(
            "unknown_reminder",
            "No such reminder that an agent may cancel in this thread.",
        ),
        _ => refuse("storage_failure", "Reminder storage is unavailable."),
    }
}

/// `^[1-9][0-9]*(m|h|d)$` to nanoseconds; an overflow is a range error.
fn parse_after(text: &str) -> Result<i64, Refusal> {
    let invalid = || {
        refuse(
            "invalid_after",
            "`after` must match ^[1-9][0-9]*(m|h|d)$, for example 30m, 24h or 7d.",
        )
    };
    if !text.is_ascii() {
        return Err(invalid());
    }
    let (digits, unit) = text.split_at(text.len().checked_sub(1).ok_or_else(invalid)?);
    let unit_ns = match unit {
        "m" => MINUTE_NS,
        "h" => HOUR_NS,
        "d" => REMINDER_DAY_NS,
        _ => return Err(invalid()),
    };
    if !digits.bytes().all(|b| b.is_ascii_digit()) || digits.is_empty() || digits.starts_with('0') {
        return Err(invalid());
    }
    let count: i64 = digits
        .parse()
        .map_err(|_| refuse("deadline_range", range_message()))?;
    count
        .checked_mul(unit_ns)
        .ok_or_else(|| refuse("deadline_range", range_message()))
}

fn range_message() -> &'static str {
    "A reminder must be due between 5 minutes and 180 days from now."
}

/// An RFC 3339 time with a mandatory offset, as UTC Unix nanoseconds.
fn parse_due_at(text: &str) -> Result<i64, Refusal> {
    let invalid = || {
        refuse(
            "invalid_due_at",
            "`due_at` must be RFC 3339 with an offset, for example 2030-01-02T03:04:05+09:00.",
        )
    };
    // RFC 3339 allows a lowercase `t`; chrono also accepts a space, which it does not.
    if text.len() > 64 || !text.is_ascii() || !matches!(text.as_bytes().get(10), Some(b'T' | b't'))
    {
        return Err(invalid());
    }
    DateTime::parse_from_rfc3339(text)
        .map_err(|_| invalid())?
        .with_timezone(&Utc)
        .timestamp_nanos_opt()
        .ok_or_else(|| refuse("deadline_range", range_message()))
}

fn changed(runtime: &AgentRuntime, reminder: &Reminder) {
    runtime.shared.bus.emit(
        ReminderChange {
            thread_id: reminder.thread_id.clone(),
            id: reminder.id.clone(),
            revision: reminder.revision,
        }
        .event(),
    );
}

fn creation_key(run: RunId, call: &str) -> String {
    let key = format!("{run}:{call}");
    if key.len() <= 256 {
        return key;
    }
    use sha2::{Digest, Sha256};
    format!("{run}:sha256:{:x}", Sha256::digest(call.as_bytes()))
}

fn schedule(
    state: &LoopState,
    runtime: &AgentRuntime,
    input: Value,
    now: i64,
) -> Result<Value, Refusal> {
    let args: ScheduleArgs =
        crate::meta::parse(input).map_err(|message| refuse("invalid_arguments", message))?;
    let time = match (args.after.as_deref(), args.due_at.as_deref()) {
        (Some(after), None) => ReminderTime::AfterNs(parse_after(after)?),
        (None, Some(due_at)) => ReminderTime::Absolute(parse_due_at(due_at)?),
        _ => {
            return Err(refuse(
                "invalid_arguments",
                "Give exactly one of `after` and `due_at`.",
            ));
        }
    };
    let call = state.meta_call_id.as_deref().ok_or_else(|| {
        refuse(
            "unavailable",
            "The tool call has no identity, so it cannot be registered safely.",
        )
    })?;
    let authority = authorize(state, runtime, true)?;
    let store = runtime
        .delivery_store()
        .map_err(|_| refuse("storage_failure", "Reminder storage is unavailable."))?;
    let role = state.run_role().name().to_owned();
    let result = store.handle.create_reminder(
        NewReminder {
            project_id: authority.observed.project_id.clone(),
            thread_id: authority.thread.clone(),
            creator: ReminderCreator::Agent {
                run_id: state.caller_run_id().to_string(),
                role,
            },
            creation_key: creation_key(state.caller_run_id(), call),
            time,
            body: args.body,
        },
        now,
        authority.observed.fence,
    );
    drop(authority.observed.lease);
    let reminder = result.map_err(|error| storage_refusal(&error))?;
    changed(runtime, &reminder);
    Ok(json!({
        "id": reminder.id,
        "state": reminder.state.as_str(),
        "now": iso(now),
        "due_at": iso(reminder.due_at_ns),
    }))
}

fn preview(body: &str) -> (String, bool) {
    if body.len() <= PREVIEW_BYTES {
        return (body.to_owned(), false);
    }
    let mut end = PREVIEW_BYTES;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    (body[..end].to_owned(), true)
}

fn list(state: &LoopState, runtime: &AgentRuntime) -> Result<Value, Refusal> {
    let authority = authorize(state, runtime, false)?;
    let thread = authority.thread.clone();
    let project = authority.observed.project_id.clone();
    let rows = runtime
        .with_storage_reader(|db| {
            db.reminder_page(&project, &thread, true, None, REMINDER_ACTIVE_LIMIT)
        })
        .map_err(|error| storage_refusal(&error))?
        .ok_or_else(|| refuse("storage_failure", "Reminder storage is unavailable."))?;
    let now = authority.host.now_ns();
    drop(authority.observed.lease);
    let reminders: Vec<Value> = rows
        .iter()
        .map(|r| {
            let (body_preview, truncated) = preview(&r.body);
            json!({
                "id": r.id,
                "state": r.state.as_str(),
                "due_at": iso(r.due_at_ns),
                "source": match r.creator {
                    ReminderCreator::Human => "user",
                    ReminderCreator::Agent { .. } => "agent",
                },
                "hold_reason": r.delay_reason.map(|reason| reason.as_str()),
                "body_preview": body_preview,
                "body_truncated": truncated,
            })
        })
        .collect();
    Ok(json!({"now": iso(now), "reminders": reminders}))
}

fn cancel(state: &LoopState, runtime: &AgentRuntime, input: Value) -> Result<Value, Refusal> {
    let args: CancelArgs =
        crate::meta::parse(input).map_err(|message| refuse("invalid_arguments", message))?;
    let authority = authorize(state, runtime, false)?;
    let store = runtime
        .delivery_store()
        .map_err(|_| refuse("storage_failure", "Reminder storage is unavailable."))?;
    // `human = false`: the writer refuses a user's reminder and another thread's id
    // before it updates anything, with one answer for both.
    let result = store.handle.cancel_reminder(
        authority.observed.project_id.clone(),
        authority.thread.clone(),
        args.reminder_id,
        false,
    );
    drop(authority.observed.lease);
    let reminder = result.map_err(|error| storage_refusal(&error))?;
    changed(runtime, &reminder);
    Ok(json!({"id": reminder.id, "state": reminder.state.as_str()}))
}

fn failure(refusal: Refusal, now: Option<i64>) -> DispatchResult {
    let mut body = json!({"code": refusal.code, "message": refusal.message});
    if let Some(now) = now {
        body["now"] = json!(iso(now));
    }
    crate::meta::error(body.to_string())
}

pub(crate) fn dispatch(
    state: &LoopState,
    runtime: &AgentRuntime,
    name: &str,
    input: Value,
) -> DispatchResult {
    match name {
        SCHEDULE => {
            let now = runtime
                .lane_monitor_host()
                .map_or_else(crate::run_store::review_time_ns, |host| host.now_ns());
            match schedule(state, runtime, input, now) {
                Ok(value) => crate::meta::structured_success(value.to_string()),
                Err(refusal) => failure(refusal, Some(now)),
            }
        }
        LIST => match crate::meta::parse::<crate::meta::EmptyArgs>(input)
            .map_err(|message| refuse("invalid_arguments", message))
            .and_then(|_| list(state, runtime))
        {
            Ok(value) => crate::meta::structured_success(value.to_string()),
            Err(refusal) => failure(refusal, None),
        },
        CANCEL => match cancel(state, runtime, input) {
            Ok(value) => crate::meta::structured_success(value.to_string()),
            Err(refusal) => failure(refusal, None),
        },
        _ => crate::meta::error(format!("unknown reminder operation: {name}")),
    }
}

#[cfg(test)]
mod tests;
