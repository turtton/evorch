//! SDK-only extraction of the tool-specific correspondences of a completed batch
//! (1B-b2 H-1b). For a closed list of calls (`delegate`, `run_output`, `wait`, `send`,
//! `send_message`, `inbox`, `ask_user`) it reads the call's own arguments and the first
//! text part of its stored result, checks the correspondences the list names at the
//! positions it names, and hands the identifiers that a later turn needs to the renderer
//! of [`super::sdk_result_section`] as typed [`CallValues`]. It writes no text: how a
//! value is shown, escaped and budgeted is the renderer's alone.
//!
//! Inputs are the canonical record only. `args` is the call's recorded input read the way
//! the runtime read it (`meta::drop_ignored_arguments`, run IDs through `parse_run_id`)
//! on a copy; the record itself and the renderer's `対象=` keep the model's own notation.
//! The payload is the first text part of the result, whole: a second part (the notice
//! that follows redaction) is never joined to it and never searched for another object.
//! Nothing here is collected at run time or stored: no confirmed value is taken from an
//! issuing side, so a mismatch that the record itself cannot reveal (a consistent
//! replacement of a child, a reply target or a question ID by another plausible value)
//! is outside what this module guarantees.
//!
//! Scope is what the list names. A call outside it, a call whose result is an error and a
//! result the host cut before storing it (its first text part ends with an artifact
//! token) get no values and are no error; the generic row of the renderer covers them.
//! A complete payload of a listed call that contradicts its arguments or itself is an
//! error, never a downgrade to a generic row.
//!
//! Not wired into routing yet: no product path calls it, so the items are only exercised
//! by the unit tests until the projection is connected.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::HashSet;

use providers::{Message, ToolResultContent};
use serde_json::{Map, Value};

use super::sdk_result_section::{
    CallValues, FieldValue, ResultSectionError, TypedValues, match_batch,
};
use crate::RunId;
use crate::meta::{drop_ignored_arguments, parse_run_id, wait_contract};

/// Which candidate name spaces have their own `send` route in this core.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReplyRoutes {
    pub(crate) discord: bool,
    pub(crate) github: bool,
}

#[cfg(test)]
pub(crate) const BOTH_ROUTES: ReplyRoutes = ReplyRoutes {
    discord: true,
    github: true,
};

/// A call of the batch the extractor does not accept, or a batch that does not pair up.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum CorrespondenceError {
    #[error(transparent)]
    Batch(#[from] ResultSectionError),
    #[error("{tool} call {call_id:?} does not match its result: {detail}")]
    Mismatch {
        call_id: String,
        tool: String,
        detail: String,
    },
}

type Fields = Vec<(String, FieldValue)>;

/// The typed values of every call of `messages[assistant_index]`'s batch that the closed
/// list covers; a call without an entry has none. `messages` is the run's canonical
/// history. The first call that contradicts its arguments or its own payload fails the
/// whole batch: nothing partial is returned.
pub(crate) fn correspondence_values(
    messages: &[Message],
    assistant_index: usize,
    routes: ReplyRoutes,
) -> Result<TypedValues, CorrespondenceError> {
    let matched = match_batch(messages, assistant_index)?;
    let mut values = TypedValues::new();
    for found in &matched {
        let extracted = call_values_routed(
            found.call.name,
            found.call.input,
            found.is_error,
            found.content,
            routes,
        )
        .map_err(|detail| CorrespondenceError::Mismatch {
            call_id: found.call.id.to_string(),
            tool: found.call.name.to_string(),
            detail,
        })?;
        if let Some(call_values) = extracted {
            values.insert(found.call.id.to_string(), call_values);
        }
    }
    Ok(values)
}

/// [`call_values_routed`] for a core whose candidate routes are on.
#[cfg(test)]
pub(crate) fn call_values(
    name: &str,
    input: &Value,
    is_error: bool,
    content: &[ToolResultContent],
) -> Result<Option<CallValues>, String> {
    call_values_routed(name, input, is_error, content, BOTH_ROUTES)
}

/// The typed values of one call, `None` when the call has none to give (see the module
/// documentation), or the detail of the first contradiction. `routes` is whether a `send`
/// into a candidate name space is that candidate route's (its answer is `recorded` or
/// `recorded_instruction`, never a
/// message ID); off, it is an ordinary `send`, which answers a message ID as it always did.
pub(crate) fn call_values_routed(
    name: &str,
    input: &Value,
    is_error: bool,
    content: &[ToolResultContent],
    routes: ReplyRoutes,
) -> Result<Option<CallValues>, String> {
    if is_error || !LISTED_TOOLS.contains(&name) {
        return Ok(None);
    }
    let payload = content
        .iter()
        .find_map(|part| match part {
            ToolResultContent::Text { text } => Some(text.as_str()),
            ToolResultContent::Image { .. } | ToolResultContent::Video { .. } => None,
        })
        .ok_or("the result has no text part")?;
    if cut_before_storing(payload) {
        return Ok(None);
    }
    let fields = match name {
        "delegate" => delegate(input, payload)?,
        "run_output" => run_output(input, payload)?,
        "wait" => wait(input, payload)?,
        "send" => send(input, payload, routes)?,
        "send_message" => send_message(input, payload)?,
        "inbox" => inbox(payload)?,
        "ask_user" => ask_user(input, payload)?,
        _ => return Ok(None),
    };
    Ok((!fields.is_empty()).then_some(CallValues { fields }))
}

/// Whether the output layer cut this body before it was stored: its text ends with the
/// token `tools::output::artifact_result` writes (a saved artifact, or the failure form
/// when saving failed). The token is checked as a whole, not by its first characters, so a
/// lookalike or empty one is no cut and the payload is checked as a complete one. A whole
/// payload (compact JSON, a bare ID) has no raw line break, so it cannot be mistaken for
/// a cut body.
fn cut_before_storing(payload: &str) -> bool {
    tools::output::artifact_reference(payload).is_some_and(issued_artifact_token)
        || unavailable_artifact_notice(payload)
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// `[Output artifact: <path>; captured <n> of <m> bytes; <status>; redacted spans: <k>. Use
/// read with offset/limit or grep. Temporary logs can expire.]`, each part present. The
/// fixed tail is read from the right: a path may itself contain `; captured `, and the
/// status is one of the two the output layer writes.
fn issued_artifact_token(token: &str) -> bool {
    const STATUSES: [&str; 2] = [
        "; complete",
        "; prefix only: capture limit reached; preview is the end of the captured prefix",
    ];
    let Some(body) = token.strip_prefix("[Output artifact: ").and_then(|body| {
        body.strip_suffix(". Use read with offset/limit or grep. Temporary logs can expire.]")
    }) else {
        return false;
    };
    let Some((rest, spans)) = body.rsplit_once("; redacted spans: ") else {
        return false;
    };
    let Some(rest) = STATUSES.iter().find_map(|status| rest.strip_suffix(status)) else {
        return false;
    };
    let Some((path, counts)) = rest.rsplit_once("; captured ") else {
        return false;
    };
    let counted = counts
        .strip_suffix(" bytes")
        .and_then(|counts| counts.split_once(" of "))
        .is_some_and(|(captured, original)| digits(captured) && digits(original));
    !blank(path) && counted && digits(spans)
}

/// `\n[Output truncated; <n> bytes produced. Artifact unavailable: <error>]`: the cut body
/// the output layer returns as a success when it could not save the artifact.
fn unavailable_artifact_notice(payload: &str) -> bool {
    const MARKER: &str = "\n[Output truncated; ";
    let Some(index) = payload.rfind(MARKER) else {
        return false;
    };
    payload[index + MARKER.len()..]
        .strip_suffix(']')
        .and_then(|rest| rest.split_once(" bytes produced. Artifact unavailable: "))
        .is_some_and(|(produced, error)| digits(produced) && !blank(error))
}

const LISTED_TOOLS: &[&str] = &[
    "delegate",
    "run_output",
    "wait",
    "send",
    "send_message",
    "inbox",
    "ask_user",
];

/// Statuses under which a run snapshot is a finished child (`waiting::terminal` and a
/// completed turn); only these carry a completed child's reference in a delegate result.
const COMPLETED_STATUSES: &[&str] = &[
    "completed",
    "cancelled",
    "failed",
    "stopped",
    "turn_completed",
];

fn normalized(name: &str, input: &Value) -> Result<Map<String, Value>, String> {
    let mut args = input.clone();
    drop_ignored_arguments(name, &mut args)?;
    match args {
        Value::Object(args) => Ok(args),
        _ => Err("the arguments are not an object".into()),
    }
}

// ---------------------------------------------------------------------------------------
// Reading positions
// ---------------------------------------------------------------------------------------

fn parse_json(payload: &str) -> Result<Value, String> {
    serde_json::from_str(payload).map_err(|error| format!("the payload is not JSON: {error}"))
}

fn parse_object(payload: &str) -> Result<Map<String, Value>, String> {
    match parse_json(payload)? {
        Value::Object(object) => Ok(object),
        _ => Err("the payload is not a JSON object".into()),
    }
}

fn run_id_of(text: &str) -> Result<RunId, String> {
    parse_run_id(text)
}

fn text(value: &str) -> FieldValue {
    FieldValue::Text(value.to_string())
}

fn field(name: &str, value: FieldValue) -> (String, FieldValue) {
    (name.to_string(), value)
}

fn group(fields: Fields) -> FieldValue {
    FieldValue::Group(fields)
}

/// Nothing but whitespace: not a value anyone could use as an ID or a reference. A value
/// that is accepted is kept exactly as written, never trimmed.
fn blank(value: &str) -> bool {
    value.trim().is_empty()
}

/// A non-blank string at `key`.
fn id_at<'a>(object: &'a Map<String, Value>, key: &str, at: &str) -> Result<&'a str, String> {
    match object.get(key) {
        Some(Value::String(value)) if !blank(value) => Ok(value),
        _ => Err(format!("{at}.{key} is missing, empty or not a string")),
    }
}

/// A `reply_to` the host accepts: a reply must name what it answers; any other kind keeps
/// whatever non-empty text was sent (the producer drops an empty one), blank text included.
fn names_a_target(kind: &str, reply_to: &str) -> bool {
    if kind == "reply" {
        !blank(reply_to)
    } else {
        !reply_to.is_empty()
    }
}

/// Any string at `key`, or nothing when the key is absent or `null`.
fn optional_text_at<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    at: &str,
) -> Result<Option<&'a str>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(format!("{at}.{key} is not a string")),
    }
}

/// A count at `key`. `null` reads as absent only where the producer can write it (an
/// event's generation); a snapshot's own fields are skipped when empty, never `null`.
fn count_at(
    object: &Map<String, Value>,
    key: &str,
    at: &str,
    null_is_absent: bool,
) -> Result<Option<u64>, String> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::Null) if null_is_absent => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("{at}.{key} is not a count")),
    }
}

fn array_at<'a>(object: &'a Map<String, Value>, key: &str) -> Result<&'a [Value], String> {
    match object.get(key) {
        None => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err(format!("{key} is not an array")),
    }
}

fn object_at<'a>(value: &'a Value, at: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{at} is not an object"))
}

/// An array of non-empty strings without repeats; an absent key is the empty list.
fn id_list_at<'a>(object: &'a Map<String, Value>, key: &str) -> Result<Vec<&'a str>, String> {
    let mut ids = Vec::new();
    for (index, item) in array_at(object, key)?.iter().enumerate() {
        match item {
            Value::String(id) if !blank(id) => ids.push(id.as_str()),
            _ => return Err(format!("{key}[{index}] is empty or not a string")),
        }
    }
    no_repeat(&ids, key)?;
    Ok(ids)
}

fn no_repeat(ids: &[&str], what: &str) -> Result<(), String> {
    let mut seen = HashSet::new();
    match ids.iter().find(|id| !seen.insert(**id)) {
        Some(id) => Err(format!("{what} names {id:?} twice")),
        None => Ok(()),
    }
}

/// The two lists hold the same IDs (each already free of repeats), in any order.
fn same_ids(left: &[&str], right: &[&str]) -> bool {
    left.len() == right.len() && left.iter().all(|id| right.contains(id))
}

/// A snapshot of a run, whatever else its object holds: the run, and its completed-output
/// facts when it has them.
struct Snapshot {
    run_text: String,
    run: RunId,
    turn_generation: Option<u64>,
    output_ref: Option<String>,
    output_bytes: Option<u64>,
    /// The snapshot's own status names a run that has not finished (still running, waiting,
    /// saved and not restored).
    unfinished: bool,
}

impl Snapshot {
    fn read(object: &Map<String, Value>, at: &str) -> Result<Self, String> {
        let run_text = id_at(object, "run_id", at)?.to_string();
        let run = run_id_of(&run_text).map_err(|error| format!("{at}.run_id: {error}"))?;
        let output_ref = match object.get("output_ref") {
            None => None,
            Some(Value::String(reference)) if !blank(reference) => Some(reference.clone()),
            Some(_) => return Err(format!("{at}.output_ref is empty or not a string")),
        };
        let output_bytes = count_at(object, "output_bytes", at, false)?;
        if output_ref.is_some() != output_bytes.is_some() {
            return Err(format!(
                "{at} has only one of output_ref and output_bytes, which the producer writes together"
            ));
        }
        Ok(Self {
            run_text,
            run,
            turn_generation: count_at(object, "turn_generation", at, false)?,
            output_ref,
            output_bytes,
            unfinished: object
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| !COMPLETED_STATUSES.contains(&status)),
        })
    }

    /// The run's fields in the order the rows show them.
    fn push_fields(&self, fields: &mut Fields) {
        fields.push(field("run_id", text(&self.run_text)));
        self.push_completed_fields(fields);
    }

    fn push_completed_fields(&self, fields: &mut Fields) {
        if let Some(generation) = self.turn_generation {
            fields.push(field("turn_generation", FieldValue::Number(generation)));
        }
        if let Some(reference) = &self.output_ref {
            fields.push(field("output_ref", text(reference)));
        }
        if let Some(bytes) = self.output_bytes {
            fields.push(field("output_bytes", FieldValue::Number(bytes)));
        }
    }
}

// ---------------------------------------------------------------------------------------
// delegate, run_output
// ---------------------------------------------------------------------------------------

fn delegate(input: &Value, payload: &str) -> Result<Fields, String> {
    let args = normalized("delegate", input)?;
    // The call's target is a required object with a role; the child it started is not
    // checked against it.
    match args.get("target") {
        Some(Value::Object(target))
            if matches!(target.get("role"), Some(Value::String(role)) if !blank(role))
                && matches!(target.get("category"), None | Some(Value::String(_))) => {}
        _ => return Err("args.target is missing or has no role".into()),
    }
    let background = match args.get("background") {
        None => false,
        Some(Value::Bool(background)) => *background,
        Some(_) => return Err("args.background is not a boolean".into()),
    };
    if background {
        // The whole text is the new child's run ID; it is not an object to search.
        run_id_of(payload).map_err(|error| format!("a background result: {error}"))?;
        return Ok(vec![field("run_id", text(payload))]);
    }
    let result = parse_object(payload)?;
    let snapshot = Snapshot::read(&result, "result")?;
    let completed = match result.get("status") {
        None => false,
        Some(Value::String(status)) => COMPLETED_STATUSES.contains(&status.as_str()),
        Some(_) => return Err("result.status is not a string".into()),
    };
    let mut fields = vec![field("run_id", text(&snapshot.run_text))];
    if completed {
        snapshot.push_completed_fields(&mut fields);
    } else if snapshot.output_ref.is_some() || snapshot.turn_generation.is_some() {
        return Err("an unfinished child's snapshot carries a completed output or turn".into());
    }
    // The wait fields copied up on an interruption read like a wait's. A delegate
    // delivers no messages, so `messages` and message events are not looked at.
    let events = events_of(&result)?;
    fields.extend(question_fields(&result, &events)?);
    fields.extend(shell_fields(&result, &events)?);
    Ok(fields)
}

fn run_output(input: &Value, payload: &str) -> Result<Fields, String> {
    let args = normalized("run_output", input)?;
    let asked = match args.get("run_id") {
        Some(Value::String(run)) => {
            run_id_of(run).map_err(|error| format!("args.run_id: {error}"))?
        }
        _ => return Err("args.run_id is missing or not a string".into()),
    };
    let result = parse_object(payload)?;
    let snapshot = Snapshot::read(&result, "result")?;
    if snapshot.run != asked {
        return Err(format!(
            "args.run_id names {asked} but result.run_id is {}",
            snapshot.run
        ));
    }
    let mut fields = Fields::new();
    snapshot.push_fields(&mut fields);
    Ok(fields)
}

// ---------------------------------------------------------------------------------------
// wait
// ---------------------------------------------------------------------------------------

fn wait(input: &Value, payload: &str) -> Result<Fields, String> {
    // The contract parser normalizes a copy of the recorded input like the live wait.
    let (targets, _, _) = wait_contract(input)?;
    let result = parse_object(payload)?;
    let events = events_of(&result)?;
    let mut fields = Fields::new();
    if let Some(completions) = completion_fields(&result, &events, &targets)? {
        fields.push(field("completions", completions));
    }
    fields.extend(question_fields(&result, &events)?);
    fields.extend(shell_fields(&result, &events)?);
    fields.extend(message_fields(&result, &events)?);
    Ok(fields)
}

type Event<'a> = (&'a str, &'a Map<String, Value>);

fn events_of(result: &Map<String, Value>) -> Result<Vec<Event<'_>>, String> {
    array_at(result, "events")?
        .iter()
        .enumerate()
        .map(|(index, event)| {
            let at = format!("events[{index}]");
            let event = object_at(event, &at)?;
            match event.get("kind") {
                Some(Value::String(kind)) => Ok((kind.as_str(), event)),
                _ => Err(format!("{at}.kind is missing or not a string")),
            }
        })
        .collect()
}

/// IDs under `key` of the events of one kind, in event order, without repeats.
fn event_ids<'a>(events: &[Event<'a>], kind: &str, key: &str) -> Result<Vec<&'a str>, String> {
    let mut ids = Vec::new();
    for (event_kind, event) in events {
        if *event_kind == kind {
            ids.push(id_at(event, key, &format!("a {kind} event"))?);
        }
    }
    no_repeat(&ids, &format!("the {kind} events"))?;
    Ok(ids)
}

/// Completed runs: each completion event and each `completed_run_ids` entry must have its
/// snapshot in `runs[]`, and an event and its snapshot must agree on the turn they name.
fn completion_fields(
    result: &Map<String, Value>,
    events: &[Event<'_>],
    targets: &[RunId],
) -> Result<Option<FieldValue>, String> {
    let mut rows: Vec<Snapshot> = Vec::new();
    for (index, row) in array_at(result, "runs")?.iter().enumerate() {
        let at = format!("runs[{index}]");
        let snapshot = Snapshot::read(object_at(row, &at)?, &at)?;
        if rows.iter().any(|seen| seen.run == snapshot.run) {
            return Err(format!("runs[] shows {} twice", snapshot.run));
        }
        rows.push(snapshot);
    }
    let row_of = |run: RunId| rows.iter().find(|row| row.run == run);

    let mut completed = Vec::new();
    for (index, item) in array_at(result, "completed_run_ids")?.iter().enumerate() {
        let run = item
            .as_str()
            .ok_or_else(|| format!("completed_run_ids[{index}] is not a string"))
            .and_then(|run| {
                run_id_of(run).map_err(|error| format!("completed_run_ids[{index}]: {error}"))
            })?;
        let Some(row) = row_of(run) else {
            return Err(format!("completed_run_ids lists {run}, which runs[] lacks"));
        };
        // The producer builds this list from the snapshots themselves, so a row whose own
        // status says it is unfinished cannot be in it.
        if row.unfinished {
            return Err(format!(
                "completed_run_ids lists {run}, whose snapshot says it is unfinished"
            ));
        }
        if completed.contains(&run) {
            return Err(format!("completed_run_ids lists {run} twice"));
        }
        completed.push(run);
    }

    // (run, kind, event generation)
    let mut noticed: Vec<(RunId, &str, Option<u64>)> = Vec::new();
    for (kind, event) in events {
        if !matches!(
            *kind,
            "run_completed" | "turn_completed" | "parent_terminated"
        ) {
            continue;
        }
        let at = format!("a {kind} event");
        let run = run_id_of(id_at(event, "run_id", &at)?)
            .map_err(|error| format!("{at}.run_id: {error}"))?;
        if noticed.iter().any(|(seen, _, _)| *seen == run) {
            return Err(format!("the completion events name {run} twice"));
        }
        let row =
            row_of(run).ok_or_else(|| format!("a {kind} event names {run}, which runs[] lacks"))?;
        let generation = count_at(event, "generation", &at, true)?;
        if *kind != "parent_terminated" && !targets.is_empty() && !targets.contains(&run) {
            return Err(format!("a {kind} event names {run}, which is not a target"));
        }
        if *kind == "turn_completed"
            && let (Some(event_turn), Some(row_turn)) = (generation, row.turn_generation)
            && event_turn != row_turn
        {
            return Err(format!(
                "the turn_completed event of {run} says generation {event_turn} but its snapshot says {row_turn}"
            ));
        }
        noticed.push((run, kind, generation));
    }

    let entries: Vec<FieldValue> = rows
        .iter()
        .filter_map(|row| {
            let notice = noticed.iter().find(|(run, _, _)| *run == row.run);
            if notice.is_none() && !completed.contains(&row.run) {
                return None;
            }
            let mut fields = vec![field("run_id", text(&row.run_text))];
            if let Some((_, kind, generation)) = notice {
                fields.push(field("event", text(kind)));
                if let Some(generation) = generation {
                    fields.push(field("generation", FieldValue::Number(*generation)));
                }
            }
            row.push_completed_fields(&mut fields);
            Some(group(fields))
        })
        .collect();
    Ok((!entries.is_empty()).then_some(FieldValue::List(entries)))
}

/// Questions asked by targets and answers ready for the caller, each notified once as an
/// event and once in the lists beside it.
fn question_fields(result: &Map<String, Value>, events: &[Event<'_>]) -> Result<Fields, String> {
    let asked_events = event_ids(events, "question", "question_id")?;
    let asked = id_list_at(result, "attention_question_ids")?;
    if !same_ids(&asked_events, &asked) {
        return Err(format!(
            "the question events {asked_events:?} and attention_question_ids {asked:?} differ"
        ));
    }
    let answered_events = event_ids(events, "answer_ready", "question_id")?;
    let answered = id_list_at(result, "question_ids")?;
    if !same_ids(&answered_events, &answered) {
        return Err(format!(
            "the answer_ready events {answered_events:?} and question_ids {answered:?} differ"
        ));
    }
    let ready = match result.get("answer_ready") {
        None => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return Err("answer_ready is present but not true".into()),
    };
    if ready == answered.is_empty() {
        return Err("answer_ready and question_ids do not agree".into());
    }
    let list = |ids: &[&str]| FieldValue::List(ids.iter().map(|id| text(id)).collect());
    let mut fields = Fields::new();
    if !asked.is_empty() {
        fields.push(field("asked_question_ids", list(&asked)));
    }
    if !answered.is_empty() {
        fields.push(field("answered_question_ids", list(&answered)));
    }
    Ok(fields)
}

type ShellPair<'a> = (&'a str, Option<&'a str>);

/// Finished shell jobs: the same jobs, in the same order, as events and as `shell_jobs[]`,
/// each with the call that started it (or none) on both sides.
fn shell_fields(result: &Map<String, Value>, events: &[Event<'_>]) -> Result<Fields, String> {
    let mut notified: Vec<ShellPair<'_>> = Vec::new();
    for (kind, event) in events {
        if *kind == "shell" {
            notified.push((
                id_at(event, "job_id", "a shell event")?,
                optional_text_at(event, "call_id", "a shell event")?,
            ));
        }
    }
    let mut listed: Vec<ShellPair<'_>> = Vec::new();
    for (index, job) in array_at(result, "shell_jobs")?.iter().enumerate() {
        let at = format!("shell_jobs[{index}]");
        let job = object_at(job, &at)?;
        listed.push((
            id_at(job, "job_id", &at)?,
            optional_text_at(job, "call_id", &at)?,
        ));
    }
    if notified != listed {
        return Err(format!(
            "the shell events {notified:?} and shell_jobs {listed:?} differ"
        ));
    }
    let jobs: Vec<&str> = listed.iter().map(|(job, _)| *job).collect();
    no_repeat(&jobs, "the shell jobs")?;
    if listed.is_empty() {
        return Ok(Fields::new());
    }
    let entries = listed
        .iter()
        .map(|(job, call)| {
            let mut fields = vec![field("job_id", text(job))];
            if let Some(call) = call {
                fields.push(field("call_id", text(call)));
            }
            group(fields)
        })
        .collect();
    Ok(vec![field("shell_jobs", FieldValue::List(entries))])
}

/// Messages a wait delivered: each `messages[i]` is the one message its event names, from
/// the sender the event names.
fn message_fields(result: &Map<String, Value>, events: &[Event<'_>]) -> Result<Fields, String> {
    let mut notified = Vec::new();
    for (kind, event) in events {
        if *kind == "message" {
            notified.push((
                id_at(event, "message_id", "a message event")?,
                id_at(event, "run_id", "a message event")?,
            ));
        }
    }
    let mut envelopes = Vec::new();
    for (index, message) in array_at(result, "messages")?.iter().enumerate() {
        envelopes.push(Envelope::read(message, &format!("messages[{index}]"))?);
    }
    no_repeat(
        &envelopes
            .iter()
            .map(|envelope| envelope.message_id)
            .collect::<Vec<_>>(),
        "messages",
    )?;
    let pairs: Vec<(&str, &str)> = envelopes
        .iter()
        .map(|envelope| (envelope.message_id, envelope.sender_run_id))
        .collect();
    if notified != pairs {
        return Err(format!(
            "the message events (message_id, sender) {notified:?} and messages {pairs:?} differ"
        ));
    }
    if envelopes.is_empty() {
        return Ok(Fields::new());
    }
    Ok(vec![field("messages", envelope_list(&envelopes))])
}

// ---------------------------------------------------------------------------------------
// send, send_message, inbox
// ---------------------------------------------------------------------------------------

/// The envelope of one delivered message (`AgentMessage` as serialized).
struct Envelope<'a> {
    message_id: &'a str,
    kind: &'a str,
    sender_run_id: &'a str,
    recipient_run_id: &'a str,
    reply_to: Option<&'a str>,
}

impl<'a> Envelope<'a> {
    fn read(value: &'a Value, at: &str) -> Result<Self, String> {
        let object = object_at(value, at)?;
        let kind = match id_at(object, "kind", at)? {
            kind @ ("send" | "reply" | "steering") => kind,
            other => return Err(format!("{at}.kind {other:?} is not a message kind")),
        };
        // A reply must name what it answers. A `reply_to` of any other kind is not a
        // correlation the host reads: it is kept as written, even when it is blank.
        let reply_to = match object.get("reply_to") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if names_a_target(kind, value) => Some(value.as_str()),
            _ => return Err(format!("{at}.reply_to is empty or not a string")),
        };
        let envelope = Self {
            message_id: id_at(object, "message_id", at)?,
            kind,
            sender_run_id: id_at(object, "sender_run_id", at)?,
            recipient_run_id: id_at(object, "recipient_run_id", at)?,
            reply_to,
        };
        // Only the direction the producer guarantees: a reply names what it answers. Any
        // other kind may carry a `reply_to` as well, and keeps it.
        if envelope.kind == "reply" && envelope.reply_to.is_none() {
            return Err(format!("{at} is a reply without a reply_to"));
        }
        Ok(envelope)
    }

    fn value(&self) -> FieldValue {
        let mut fields = vec![
            field("message_id", text(self.message_id)),
            field("kind", text(self.kind)),
            field("sender_run_id", text(self.sender_run_id)),
            field("recipient_run_id", text(self.recipient_run_id)),
        ];
        if let Some(reply_to) = self.reply_to {
            fields.push(field("reply_to", text(reply_to)));
        }
        group(fields)
    }
}

fn envelope_list(envelopes: &[Envelope<'_>]) -> FieldValue {
    FieldValue::List(envelopes.iter().map(Envelope::value).collect())
}

/// A returned message ID: the whole first text part, in the form the allocator writes
/// (`msg-12`), never JSON or a line of prose.
fn message_id_of(payload: &str) -> Result<&str, String> {
    if payload.strip_prefix("msg-").is_some_and(digits) {
        Ok(payload)
    } else {
        Err("the returned message ID is not msg-<number>".into())
    }
}

fn recipient_of(args: &Map<String, Value>) -> Result<RunId, String> {
    match args.get("run_id") {
        Some(Value::String(run)) => run_id_of(run).map_err(|error| format!("args.run_id: {error}")),
        _ => Err("args.run_id is missing or not a string".into()),
    }
}

fn sent_fields(message_id: &str, recipient: RunId, kind: &str, reply_to: Option<&str>) -> Fields {
    let mut fields = vec![
        field("message_id", text(message_id)),
        field("recipient_run_id", text(&recipient.to_string())),
        field("kind", text(kind)),
    ];
    if let Some(reply_to) = reply_to {
        fields.push(field("reply_to", text(reply_to)));
    }
    fields
}

/// A reply into the candidate name space is not a message: its whole answer is `recorded`, for a
/// reply that names one of the three words and nothing more. A message ID for it, or `recorded`
/// for an ordinary message, is a pair the host never makes.
fn candidate_reply(
    args: &Map<String, Value>,
    recipient: RunId,
    reply_to: &str,
    payload: &str,
) -> Result<Fields, String> {
    let words = ["accepted", "declined", "completed"];
    let closed = args.len() == 4
        && args.get("kind").and_then(Value::as_str) == Some("reply")
        && args
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|word| words.contains(&word));
    if !closed {
        return Err("a reply to a candidate does not name one of its three words alone".into());
    }
    if payload != "recorded" {
        return Err("a reply to a candidate was not answered recorded".into());
    }
    Ok(vec![
        field("status", text("recorded")),
        field("recipient_run_id", text(&recipient.to_string())),
        field("kind", text("reply")),
        field("reply_to", text(reply_to)),
    ])
}

/// A reply about a GitHub candidate is not a message either. One of the three words was answered
/// `recorded` and any other text with something in it `recorded_instruction`. No length is judged:
/// the saved argument may be redacted, so it says nothing about what was typed.
fn github_candidate_reply(
    args: &Map<String, Value>,
    recipient: RunId,
    reply_to: &str,
    payload: &str,
) -> Result<Fields, String> {
    let message = args
        .get("message")
        .and_then(Value::as_str)
        .filter(|_| args.len() == 4 && args.get("kind").and_then(Value::as_str) == Some("reply"));
    let expected = match message {
        Some("accepted" | "declined" | "completed") => "recorded",
        Some(text) if !text.trim().is_empty() => "recorded_instruction",
        _ => return Err("a reply to a GitHub candidate does not have its four keys".into()),
    };
    if payload != expected {
        return Err(format!(
            "a reply to a GitHub candidate was not answered {expected}"
        ));
    }
    Ok(vec![
        field("status", text(expected)),
        field("recipient_run_id", text(&recipient.to_string())),
        field("kind", text("reply")),
        field("reply_to", text(reply_to)),
    ])
}

fn send(input: &Value, payload: &str, routes: ReplyRoutes) -> Result<Fields, String> {
    let args = normalized("send", input)?;
    let recipient = recipient_of(&args)?;
    if routes.discord
        && let Some(Value::String(reply_to)) = args.get("reply_to")
        && config::CandidateId::in_namespace(reply_to)
    {
        return candidate_reply(&args, recipient, reply_to, payload);
    }
    if routes.github
        && let Some(Value::String(reply_to)) = args.get("reply_to")
        && reply_to.starts_with(storage::github_candidate::GITHUB_CANDIDATE_PREFIX)
    {
        return github_candidate_reply(&args, recipient, reply_to, payload);
    }
    let kind = match args.get("kind") {
        None => "send",
        Some(Value::String(kind)) if matches!(kind.as_str(), "send" | "reply" | "steering") => kind,
        _ => return Err("args.kind is not send, reply or steering".into()),
    };
    let reply_to = match args.get("reply_to") {
        None => None,
        Some(Value::String(reply_to)) if names_a_target(kind, reply_to) => Some(reply_to.as_str()),
        Some(_) => return Err("args.reply_to is empty or not a string".into()),
    };
    if kind == "reply" && reply_to.is_none() {
        return Err("a reply was sent without args.reply_to".into());
    }
    Ok(sent_fields(
        message_id_of(payload)?,
        recipient,
        kind,
        reply_to,
    ))
}

fn send_message(input: &Value, payload: &str) -> Result<Fields, String> {
    let args = normalized("send_message", input)?;
    let recipient = recipient_of(&args)?;
    Ok(sent_fields(
        message_id_of(payload)?,
        recipient,
        "send",
        None,
    ))
}

fn inbox(payload: &str) -> Result<Fields, String> {
    let Value::Array(items) = parse_json(payload)? else {
        return Err("the payload is not a JSON array".into());
    };
    let mut envelopes = Vec::new();
    for (index, item) in items.iter().enumerate() {
        envelopes.push(Envelope::read(item, &format!("result[{index}]"))?);
    }
    no_repeat(
        &envelopes
            .iter()
            .map(|envelope| envelope.message_id)
            .collect::<Vec<_>>(),
        "the inbox",
    )?;
    Ok(vec![field("messages", envelope_list(&envelopes))])
}

// ---------------------------------------------------------------------------------------
// ask_user
// ---------------------------------------------------------------------------------------

fn ask_user(input: &Value, payload: &str) -> Result<Fields, String> {
    let args = normalized("ask_user", input)?;
    let asked = match args.get("questions") {
        Some(Value::Array(asked)) => asked,
        _ => return Err("args.questions is missing or not an array".into()),
    };
    let result = parse_object(payload)?;
    if result.get("status").and_then(Value::as_str) == Some("question_capacity_blocked") {
        // Nothing was created: there is no ID to keep, and none to supply.
        if result.contains_key("questions") {
            return Err("a capacity-blocked result lists questions".into());
        }
        return Ok(vec![field("status", text("question_capacity_blocked"))]);
    }
    let created = match result.get("questions") {
        Some(Value::Array(created)) => created,
        _ => return Err("result.questions is missing or not an array".into()),
    };
    if created.len() != asked.len() {
        return Err(format!(
            "{} questions were asked but the result created {}",
            asked.len(),
            created.len()
        ));
    }
    let mut ids = Vec::new();
    let mut entries = Vec::new();
    for (index, (question, outcome)) in asked.iter().zip(created).enumerate() {
        let question = object_at(question, &format!("args.questions[{index}]"))?;
        let expected = match question.get("blocking") {
            None => true,
            Some(Value::Bool(blocking)) => *blocking,
            Some(_) => return Err(format!("args.questions[{index}].blocking is not a boolean")),
        };
        let at = format!("result.questions[{index}]");
        let outcome = object_at(outcome, &at)?;
        let id = id_at(outcome, "question_id", &at)?;
        match outcome.get("blocking") {
            Some(Value::Bool(blocking)) if *blocking == expected => {}
            _ => {
                return Err(format!(
                    "{at}.blocking is missing or differs from the asked {expected}"
                ));
            }
        }
        ids.push(id);
        entries.push(group(vec![
            field("question_id", text(id)),
            field("blocking", FieldValue::Flag(expected)),
        ]));
    }
    no_repeat(&ids, "the created questions")?;
    Ok(vec![field("questions", FieldValue::List(entries))])
}

#[cfg(test)]
mod tests;
