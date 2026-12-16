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
//! root (an Orchestrator, or a conversation Worker), under the same retention admission and sidebar lease a human
//! registration takes. The clock is never part of a schema or a description: `now` is
//! reported only in a result.

use crate::agent_loop::LoopState;
use crate::lane_delivery::{LaneDeliveryHost, ReminderThread};
use crate::meta::DispatchResult;
use crate::{AgentRuntime, RunId};
use chrono::{DateTime, SecondsFormat, Utc};
use providers::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use storage::{
    StorageError,
    reminders::{
        INVALID_REMINDER_DATA, NewReminder, NewReminderSeries, REMINDER_ACTIVE_LIMIT,
        REMINDER_AGENT_SERIES_LIMIT, REMINDER_BODY_BYTES, REMINDER_DAY_NS, Reminder,
        ReminderChange, ReminderCreator, ReminderEnd, ReminderPattern, ReminderSeries,
        ReminderTime, SeriesRow, ZoneOrigin,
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
            "Leave a note for yourself in this conversation thread: when it falls due, the thread's current root agent receives it as a scheduled agent reminder. It is your own note, not a user instruction or a permission; when it arrives, resume work only within the original task scope and under the authority then in effect. Give exactly one of `after` (a delay such as 5m, 24h or 7d: a positive integer without sign or leading zero, then m, h or d; 1d is 24 hours), `due_at` (an absolute RFC 3339 time with an offset, for example 2030-01-02T03:04:05+09:00) or `repeat` (a recurring rule). A one-time reminder must be due between 5 minutes and 180 days from now. `repeat` is one of: `every 3h`, `every 90m` or `every 2d` (a fixed interval of at least 1 hour, counted from the previous scheduled time; the first occurrence is one interval from now); weekdays plus a 24-hour time such as `Mon 09:00`, `Mon,Wed 09:00`, `Mon-Fri 09:00` or `daily 09:00`; or the cron form `minute hour * * weekdays` with one fixed minute and hour, such as `0 9 * * 1-5` (the same rule as `Mon-Fri 09:00`; it is normalized, never kept as cron). Other cron forms (`*/N`, day-of-month, month, a seconds field, `@daily`) are refused. A weekday rule is read in `timezone`, an IANA zone name, which applies only to weekday rules. Without it the host's own time zone at registration is used, or UTC when that cannot be read, and the result says which. A recurring reminder needs exactly one of `count` (1 to 30 scheduled occurrences, the first included) or `until` (RFC 3339 with an offset; an occurrence exactly at it counts). It has at most 30 scheduled occurrences and the last must be within 180 days from now; anything beyond that is refused, not cut short. The first weekday occurrence is at least 5 minutes from now. A weekday time that does not exist on some day (a daylight-saving gap) is skipped without using up a count. Occurrences that pass while evorch is not running are delivered together as one reminder, and all of them count. The body must not be blank and may be at most 2,048 bytes of UTF-8; never put secrets in it. A thread may hold at most 8 undelivered reminders, where a recurring reminder is one however many occurrences remain, and at most 2 recurring reminders registered by an agent at a time. A reminder you register counts against a limit of 8 per rolling 24 hours that cancelling does not refund; the later occurrences of a recurring reminder are not new registrations. Delivery happens only while evorch is running, so a due reminder can arrive late. Returns {id, state, now, due_at} with UTC RFC 3339 times; for a recurring reminder due_at is its first occurrence and the result adds `repeat` {rule, timezone, zone_origin, end}. Errors from this tool also report `now`.",
            json!({
                "body": {"type": "string", "description": "What to remember: a short, self-contained note. At most 2,048 bytes; no secrets."},
                "after": {"type": "string", "description": "Delay from now: a positive integer without sign or leading zero, then m (minutes), h (hours) or d (days; 1d = 24 hours). Matches ^[1-9][0-9]*(m|h|d)$. Give exactly one of after, due_at and repeat."},
                "due_at": {"type": "string", "description": "Absolute due time as RFC 3339 with an explicit offset or Z. Give exactly one of after, due_at and repeat."},
                "repeat": {"type": "string", "maxLength": 128, "description": "A recurring rule: `every 3h`, `every 90m`, `every 2d`; weekdays plus HH:MM such as `Mon-Fri 09:00` or `daily 09:00`; or cron `minute hour * * weekdays` such as `0 9 * * 1-5`. Needs exactly one of count and until. Give exactly one of after, due_at and repeat."},
                "timezone": {"type": "string", "maxLength": 64, "description": "IANA zone name for a weekday rule. Only with repeat, and not for `every N` rules. Defaults to the host's own zone."},
                "count": {"type": "integer", "minimum": 1, "maximum": 30, "description": "Scheduled occurrences, first included. Only with repeat; give this or until."},
                "until": {"type": "string", "description": "Last allowed time as RFC 3339 with an explicit offset or Z; an occurrence exactly at it counts. Only with repeat; give this or count."},
            }),
            vec!["body"],
        ),
        LIST => (
            "List the undelivered reminders (scheduled or waiting to be delivered) of this conversation thread, at most 8: id, due time, source (agent or user), hold reason if any and a bounded preview of the body. A recurring reminder is one entry whose id names the whole series; its due time is the next occurrence, `occurrence` is that occurrence's number and `repeat` gives {rule, timezone, zone_origin, end}. An entry whose stored data cannot be read has invalid=true and the preview `Invalid reminder data`. Delivered, cancelled and failed reminders are not listed. Takes no arguments.",
            json!({}),
            vec![],
        ),
        CANCEL => (
            "Cancel an undelivered reminder in this thread that an agent registered. For a recurring reminder the id cancels the whole series, including the occurrence waiting to be delivered; occurrences already delivered stay delivered. A reminder the user registered, one in another thread, and one already delivered cannot be cancelled with this tool. Returns {id, state}.",
            json!({"reminder_id": {"type": "string", "description": "The id from schedule_reminder or list_reminders (a recurring reminder's id cancels the whole series)."}}),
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
    repeat: Option<String>,
    timezone: Option<String>,
    count: Option<u64>,
    until: Option<String>,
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
            "Only the conversation's current root agent can manage its reminders.",
        )
    };
    if !crate::policy::reminder_root_shape(
        state.run_role().name(),
        state.run_config(),
        state.task.parent.is_none(),
    ) {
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
    // Check ownership, not recovery eligibility: this call's pre-dispatch
    // intent can itself make the saved snapshot ineligible for recovery.
    if observed.owner.root_run_id != run.to_string()
        || runtime
            .check_reminder_root_identity(&thread, &observed.owner)
            .is_err()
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
            "agent_series_limit" => refuse(
                "agent_series_limit",
                format!(
                    "This thread already has {REMINDER_AGENT_SERIES_LIMIT} recurring reminders registered by an agent; cancel one or wait for it to finish."
                ),
            ),
            "schedule_no_occurrence" => refuse(
                "no_occurrence",
                "No occurrence falls inside the requested range; check `count`, `until` and the rule.",
            ),
            "schedule_too_many_occurrences" => refuse(
                "too_many_occurrences",
                "A recurring reminder has at most 30 scheduled occurrences.",
            ),
            "schedule_beyond_horizon" => refuse(
                "beyond_horizon",
                "The last occurrence must be within 180 days from now; lower `count` or `until`.",
            ),
            "invalid_zone" => refuse(
                "invalid_zone",
                "`timezone` must be an IANA zone name, for example Europe/Paris.",
            ),
            "zone_not_applicable" => refuse(
                "zone_not_applicable",
                "`timezone` only applies to weekday rules, not to `every N` intervals.",
            ),
            "schedule_overflow" => refuse("deadline_range", range_message()),
            "invalid_schedule" => refuse(
                "invalid_repeat",
                "The recurring rule is not valid; see the `repeat` examples.",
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
    parse_instant(
        text,
        "invalid_due_at",
        "`due_at` must be RFC 3339 with an offset, for example 2030-01-02T03:04:05+09:00.",
    )
}

fn parse_until(text: &str) -> Result<i64, Refusal> {
    parse_instant(
        text,
        "invalid_until",
        "`until` must be RFC 3339 with an offset, for example 2030-01-02T03:04:05+09:00.",
    )
}

fn parse_instant(text: &str, code: &'static str, message: &'static str) -> Result<i64, Refusal> {
    let invalid = || refuse(code, message);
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
    let timing = timing(&args)?;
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
    let creator = ReminderCreator::Agent {
        run_id: state.caller_run_id().to_string(),
        role,
    };
    let creation_key = creation_key(state.caller_run_id(), call);
    let result = match timing {
        Timing::Once(time) => store.handle.create_reminder(
            NewReminder {
                project_id: authority.observed.project_id.clone(),
                thread_id: authority.thread.clone(),
                creator,
                creation_key,
                time,
                body: args.body,
            },
            now,
            authority.observed.fence,
        ),
        Timing::Repeat {
            pattern,
            timezone,
            end,
        } => store.handle.create_reminder_series(
            NewReminderSeries {
                project_id: authority.observed.project_id.clone(),
                thread_id: authority.thread.clone(),
                creator,
                creation_key,
                body: args.body,
                pattern,
                timezone,
                host_zone: authority.host.host_zone(),
                end,
            },
            now,
            authority.observed.fence,
        ),
    };
    drop(authority.observed.lease);
    let reminder = result.map_err(|error| storage_refusal(&error))?;
    changed(runtime, &reminder);
    let mut value = json!({
        "id": reminder.management_id(),
        "state": reminder.state.as_str(),
        "now": iso(now),
        "due_at": iso(reminder.due_at_ns),
    });
    if let Some(ReminderSeries::Valid(series)) = &reminder.series {
        value["repeat"] = repeat_json(series);
        if series
            .schedule
            .zone()
            .is_some_and(|zone| zone.origin == ZoneOrigin::UtcFallback)
        {
            value["warning"] = json!(
                "The host's time zone could not be read, so UTC was used for this weekday rule. Pass `timezone` to choose a zone."
            );
        }
    }
    Ok(value)
}

enum Timing {
    Once(ReminderTime),
    Repeat {
        pattern: ReminderPattern,
        timezone: Option<String>,
        end: ReminderEnd,
    },
}

/// The one way the call says when: exactly one of `after`, `due_at` and `repeat`, with
/// `timezone`, `count` and `until` only for `repeat` (and exactly one of the last two).
fn timing(args: &ScheduleArgs) -> Result<Timing, Refusal> {
    let given = [&args.after, &args.due_at, &args.repeat]
        .iter()
        .filter(|field| field.is_some())
        .count();
    if given != 1 {
        return Err(refuse(
            "invalid_arguments",
            "Give exactly one of `after`, `due_at` and `repeat`.",
        ));
    }
    let Some(repeat) = args.repeat.as_deref() else {
        if args.timezone.is_some() || args.count.is_some() || args.until.is_some() {
            return Err(refuse(
                "invalid_arguments",
                "`timezone`, `count` and `until` only go with `repeat`.",
            ));
        }
        return match (args.after.as_deref(), args.due_at.as_deref()) {
            (Some(after), _) => Ok(Timing::Once(ReminderTime::AfterNs(parse_after(after)?))),
            (_, Some(due_at)) => Ok(Timing::Once(ReminderTime::Absolute(parse_due_at(due_at)?))),
            _ => unreachable!("one of the three was given"),
        };
    };
    let pattern = if repeat.len() > 128 {
        Err(refuse(
            "invalid_repeat",
            "`repeat` is at most 128 bytes, for example `every 3h`, `Mon-Fri 09:00` or `0 9 * * 1-5`.",
        ))
    } else {
        ReminderPattern::parse(repeat).map_err(|error| refuse("invalid_repeat", error.to_string()))
    }?;
    let end = match (args.count, args.until.as_deref()) {
        (Some(count), None) => ReminderEnd::Count(u32::try_from(count).unwrap_or(u32::MAX)),
        (None, Some(until)) => ReminderEnd::UntilNs(parse_until(until)?),
        _ => {
            return Err(refuse(
                "invalid_arguments",
                "A recurring reminder needs exactly one of `count` and `until`.",
            ));
        }
    };
    if args.timezone.as_ref().is_some_and(|zone| zone.len() > 64) {
        return Err(refuse(
            "invalid_zone",
            "`timezone` must be an IANA zone name, for example Europe/Paris.",
        ));
    }
    Ok(Timing::Repeat {
        pattern,
        timezone: args.timezone.clone(),
        end,
    })
}

/// What a recurring reminder is, as the model reads it: the normalized rule, the zone it
/// was resolved to and where that came from, and how it ends.
fn repeat_json(series: &SeriesRow) -> Value {
    let zone = series.schedule.zone();
    json!({
        "rule": series.schedule.pattern().to_string(),
        "timezone": zone.map(|zone| zone.name()),
        "zone_origin": zone.map(|zone| zone.origin.as_str()),
        "end": match series.schedule.end() {
            ReminderEnd::Count(count) => json!({"count": count}),
            ReminderEnd::UntilNs(until) => json!({"until": iso(until)}),
        },
    })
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
            let source = match r.creator {
                ReminderCreator::Human => "user",
                ReminderCreator::Agent { .. } => "agent",
            };
            let hold_reason = r.delay_reason.map(|reason| reason.as_str());
            if matches!(r.series, Some(ReminderSeries::Invalid { .. })) {
                // Nothing else of a row whose series data does not read is trusted or shown.
                return json!({
                    "id": r.management_id(),
                    "state": r.state.as_str(),
                    "due_at": iso(r.due_at_ns),
                    "source": source,
                    "hold_reason": hold_reason,
                    "invalid": true,
                    "body_preview": INVALID_REMINDER_DATA,
                    "body_truncated": false,
                });
            }
            let (body_preview, truncated) = preview(&r.body);
            let mut entry = json!({
                "id": r.management_id(),
                "state": r.state.as_str(),
                "due_at": iso(r.due_at_ns),
                "source": source,
                "hold_reason": hold_reason,
                "body_preview": body_preview,
                "body_truncated": truncated,
            });
            if let Some(ReminderSeries::Valid(series)) = &r.series {
                entry["occurrence"] = json!(series.index);
                entry["repeat"] = repeat_json(series);
            }
            entry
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
    Ok(json!({"id": reminder.management_id(), "state": reminder.state.as_str()}))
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
