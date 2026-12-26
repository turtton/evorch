//! What each committed event contributes to a transcript, as pure functions of the event.
//! Tool rows join their completion with the start that carried the input; every other
//! row comes from one event. Shared by the live scanner and the events-only index.
use event_bus::{
    AgentRunPhase, CompactionEvent, CompactionReason, EventKind, LifecycleEvent, MessageEvent,
    PresentedInput, PresentedInputKind, ProviderEvent, ProviderFailureKind, ToolEvent,
};
use serde_json::Value;

use super::Role;
use crate::body_ref::ESCAPE;

/// Longest one-line input summary kept per tool row. The protocol bounds what a client
/// receives; this only keeps the stored row small.
pub const SUMMARY_BYTES: usize = 16 * 1024;

type Parts = Vec<(String, bool)>;

/// Match the nanosecond precision and range of stored event headers.
pub fn wall_clock_ns(at: std::time::SystemTime) -> i64 {
    match at.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_nanos()).unwrap_or(i64::MAX),
    }
}

/// Shared by indexed history, live history and live activity; backwards clocks are unknown.
pub fn duration_ms(start_ns: i64, end_ns: i64) -> Option<u64> {
    let nanos = i128::from(end_ns) - i128::from(start_ns);
    (nanos >= 0).then_some((nanos / 1_000_000) as u64)
}

/// The arguments of one tool call as shown in a transcript.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolInput {
    /// One line naming what the call acts on, when its arguments have an obvious subject.
    pub summary: Option<String>,
    /// The arguments as text; long strings stay references.
    pub parts: Parts,
}

/// Tool facts a `ToolCompleted` row carries, plus the input of its start when one was seen.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolRow {
    pub tool_name: String,
    pub call_id: String,
    pub parent_call_id: Option<String>,
    pub is_error: bool,
    /// Wall-clock difference between the matching start and completion, when nonnegative.
    pub duration_ms: Option<u64>,
    /// `None` when no start event with arguments precedes the completion.
    pub input: Option<ToolInput>,
    pub detail: Option<Parts>,
}

/// What started a compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionOrigin {
    Automatic,
    Manual,
    Agent,
    ModelSwitch,
    /// `delay_minutes` is the configured delay the compaction fired with.
    Idle {
        delay_minutes: u32,
    },
}

/// What a compaction row shows of a successful compaction, strings as the event carried
/// them: the sizes around it, the range it replaced and the checkpoint that keeps that range.
/// The summary is the row's text, not part of this.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CompactionRow {
    pub origin: CompactionOrigin,
    pub operation_id: String,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub context_window_tokens: u64,
    /// The threshold as a whole percent of the window.
    pub threshold_percent: u32,
    pub range_start: u64,
    pub range_end: u64,
    pub checkpoint_id: String,
}

/// Public caps of a presentation's text fields in bytes; the protocol bounds a view by the
/// same values.
pub const PRESENTATION_TITLE_BYTES: usize = 1024;
pub const PRESENTATION_CAPTION_BYTES: usize = 4096;
pub const PRESENTATION_MEDIA_TYPE_BYTES: usize = 128;
/// An artifact id (`artifact-` and 32 hex digits) and a SHA-256 digest in hex.
const ARTIFACT_IDENTITY_BYTES: usize = 41 + 64;
/// Field names, quotes, braces and separators of one view, with room to spare.
const VIEW_STRUCTURE_BYTES: usize = 256;

/// A bound on the JSON bytes of the public view of `row` that holds however long a token
/// expands, however secret masking rewrites the text and however JSON escapes it. Text is cut
/// to its cap after masking, and escaping at most doubles what a view may contain, so the
/// bound depends on the number of artifacts only and needs no body.
pub fn presentation_public_bound(row: &PresentationRow) -> usize {
    let escaped = |cap: usize| 2 * cap;
    let heading = escaped(PRESENTATION_TITLE_BYTES) + escaped(PRESENTATION_CAPTION_BYTES);
    let each = ARTIFACT_IDENTITY_BYTES
        + escaped(PRESENTATION_TITLE_BYTES)
        + escaped(PRESENTATION_CAPTION_BYTES)
        + escaped(PRESENTATION_MEDIA_TYPE_BYTES)
        + VIEW_STRUCTURE_BYTES;
    VIEW_STRUCTURE_BYTES + heading + row.artifacts.len().saturating_mul(each)
}

/// A string of a presentation row and whether it is a body token to resolve. Only a string
/// that starts with the escape character of a tokenized event is one; the rest is text.
pub type PresentationText = (String, bool);

/// One artifact of a presentation row, with the text fields the card shows. The stored path
/// and anything not shown are left out, so no row ever carries them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PresentedRow {
    pub artifact_id: String,
    pub digest: String,
    pub title: PresentationText,
    pub caption: Option<PresentationText>,
    pub media_type: PresentationText,
}

/// What an `ArtifactsPresented` event adds to a transcript, strings still as stored.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PresentationRow {
    pub title: Option<PresentationText>,
    pub caption: Option<PresentationText>,
    pub artifacts: Vec<PresentedRow>,
}

/// One transcript row before it receives its position.
#[derive(Debug)]
pub struct Committed<'a> {
    pub run: &'a str,
    pub role: Role,
    pub parts: Parts,
    pub tool: Option<ToolRow>,
    pub presentation: Option<PresentationRow>,
    pub context_len: Option<u64>,
    pub compaction: Option<CompactionRow>,
    /// Present exactly on [`Role::AgentInput`] rows.
    pub agent_input: Option<PresentedInput>,
}

/// Longest one-line summary derived from a delegated prompt.
const PROMPT_SUMMARY_BYTES: usize = 200;

/// The run of an initial prompt that only the database can classify: one with no parent.
pub fn parentless_prompt_run(kind: &EventKind) -> Option<&str> {
    match kind {
        EventKind::Lifecycle(LifecycleEvent::TaskPromptPublished {
            run_id,
            parent_run_id: None,
            ..
        }) => Some(run_id),
        _ => None,
    }
}

/// Turns the `User` row of an initial prompt no user typed into an `AgentInput` row. Every
/// row path applies this one rule after [`committed`]; other events pass through unchanged.
/// A prompt with a parent is the parent's task; `resolved` answers for a parent-less one
/// (see [`parentless_prompt_run`]) and `None` keeps it the user's.
pub fn classify_initial_prompt<'a>(
    mut row: Committed<'a>,
    kind: &EventKind,
    tokenized: bool,
    resolved: Option<PresentedInput>,
) -> Committed<'a> {
    let EventKind::Lifecycle(LifecycleEvent::TaskPromptPublished { parent_run_id, .. }) = kind
    else {
        return row;
    };
    let source = match parent_run_id {
        Some(parent) => Some(PresentedInput {
            kind: PresentedInputKind::TaskPrompt,
            topic: None,
            summary: row
                .parts
                .first()
                .and_then(|(text, _)| prompt_summary(text, tokenized)),
            sender_run_id: Some(parent.clone()),
            sender_thread_id: None,
            lane_id: None,
            item_id: None,
            truncated_from_bytes: None,
        }),
        None => resolved,
    };
    if let Some(source) = source {
        row.role = Role::AgentInput;
        row.agent_input = Some(source);
    }
    row
}

/// The first line of an inline prompt, unless it looks like a header or JSON.
fn prompt_summary(text: &str, tokenized: bool) -> Option<String> {
    if is_token(text, tokenized) {
        return None;
    }
    let mut line = first_line(text).filter(|line| !line.starts_with(['[', '{']))?;
    line.truncate(line.floor_char_boundary(PROMPT_SUMMARY_BYTES));
    Some(line)
}

fn is_token(value: &str, tokenized: bool) -> bool {
    tokenized && value.starts_with(ESCAPE)
}

/// The metadata of a presented input. It is short text the writer built, so a value the store
/// had to keep as a body is left out instead of being read back here.
fn presented_source(source: &PresentedInput, tokenized: bool) -> PresentedInput {
    let inline = |value: &Option<String>| {
        value
            .as_ref()
            .filter(|value| !is_token(value, tokenized))
            .cloned()
    };
    PresentedInput {
        kind: source.kind,
        topic: inline(&source.topic),
        summary: inline(&source.summary),
        sender_run_id: inline(&source.sender_run_id),
        sender_thread_id: inline(&source.sender_thread_id),
        lane_id: inline(&source.lane_id),
        item_id: inline(&source.item_id),
        truncated_from_bytes: source.truncated_from_bytes,
    }
}

/// A `ToolStarted` of a run: `(run, call_id, input)`; the input is absent for old events.
pub fn tool_start(kind: &EventKind, tokenized: bool) -> Option<(&str, &str, Option<ToolInput>)> {
    let EventKind::Tool(ToolEvent::ToolStarted {
        tool_name,
        call_id,
        input,
        run_id: Some(run),
        ..
    }) = kind
    else {
        return None;
    };
    Some((
        run,
        call_id,
        input
            .as_ref()
            .map(|input| tool_input(tool_name, input, tokenized)),
    ))
}

/// The row `kind` adds to its run's transcript, if it adds one. `start` is the input of
/// the matching `ToolStarted` and only matters to `ToolCompleted`.
pub fn committed(
    kind: &EventKind,
    tokenized: bool,
    start: Option<ToolInput>,
) -> Option<Committed<'_>> {
    let text = |run, role, text: &str| {
        Some(Committed {
            run,
            role,
            parts: vec![(text.to_owned(), tokenized)],
            tool: None,
            presentation: None,
            context_len: None,
            compaction: None,
            agent_input: None,
        })
    };
    match kind {
        EventKind::Message(MessageEvent::InputPresented {
            run_id,
            source,
            text: body,
        }) => Some(Committed {
            run: run_id,
            role: Role::AgentInput,
            parts: vec![(body.clone(), tokenized)],
            tool: None,
            presentation: None,
            context_len: None,
            compaction: None,
            agent_input: Some(presented_source(source, tokenized)),
        }),
        EventKind::Message(
            MessageEvent::MessageCompleted { run_id, text: body }
            | MessageEvent::FinalResultPublished { run_id, text: body },
        ) => text(run_id, Role::Assistant, body),
        EventKind::Message(MessageEvent::ReasoningCompleted { run_id, text: body }) => {
            text(run_id, Role::Reasoning, body)
        }
        EventKind::Lifecycle(LifecycleEvent::TaskPromptPublished {
            run_id,
            prompt,
            user_text,
            ..
        }) => text(run_id, Role::User, user_text.as_deref().unwrap_or(prompt)),
        EventKind::Lifecycle(LifecycleEvent::TurnCompleted {
            run_id,
            context_len,
        }) => Some(Committed {
            run: run_id,
            role: Role::TurnBoundary,
            parts: vec![],
            tool: None,
            presentation: None,
            context_len: Some(*context_len),
            compaction: None,
            agent_input: None,
        }),
        EventKind::Tool(ToolEvent::ToolCompleted {
            tool_name,
            call_id,
            is_error,
            output,
            detail,
            run_id: Some(run),
            parent_call_id,
        }) => Some(Committed {
            run,
            role: Role::Tool,
            parts: output
                .as_ref()
                .map(|output| vec![(output.clone(), tokenized)])
                .unwrap_or_default(),
            tool: Some(ToolRow {
                tool_name: tool_name.clone(),
                call_id: call_id.clone(),
                parent_call_id: parent_call_id.clone(),
                is_error: *is_error,
                duration_ms: None,
                input: start,
                detail: detail
                    .as_ref()
                    .map(|detail| super::normalize(render(detail, tokenized))),
            }),
            presentation: None,
            context_len: None,
            compaction: None,
            agent_input: None,
        }),
        EventKind::Tool(ToolEvent::ArtifactsPresented {
            run_id,
            presentation,
        }) => Some(Committed {
            run: run_id,
            role: Role::Artifacts,
            parts: vec![],
            tool: None,
            presentation: Some(presentation_row(presentation, tokenized)),
            context_len: None,
            compaction: None,
            agent_input: None,
        }),
        EventKind::Compaction(CompactionEvent::Compacted {
            operation_id,
            run_id,
            reason,
            threshold,
            context_window_tokens,
            estimated_tokens_before,
            estimated_tokens_after,
            compacted_range_start,
            compacted_range_end,
            checkpoint_id,
            summary,
            ..
        }) => Some(Committed {
            run: run_id,
            role: Role::Compaction,
            parts: vec![(summary.clone(), tokenized)],
            tool: None,
            presentation: None,
            context_len: None,
            compaction: Some(CompactionRow {
                origin: match reason {
                    CompactionReason::Automatic => CompactionOrigin::Automatic,
                    CompactionReason::Manual => CompactionOrigin::Manual,
                    CompactionReason::Agent => CompactionOrigin::Agent,
                    CompactionReason::ModelSwitch => CompactionOrigin::ModelSwitch,
                    CompactionReason::Idle { delay_minutes, .. } => CompactionOrigin::Idle {
                        delay_minutes: *delay_minutes,
                    },
                },
                operation_id: operation_id.clone(),
                tokens_before: *estimated_tokens_before,
                tokens_after: *estimated_tokens_after,
                context_window_tokens: *context_window_tokens,
                // A float outside 0..=1 (or NaN) is a malformed event, not a failed row.
                threshold_percent: (threshold * 100.0).round().clamp(0.0, 100.0) as u32,
                range_start: *compacted_range_start as u64,
                range_end: *compacted_range_end as u64,
                checkpoint_id: checkpoint_id.clone(),
            }),
            agent_input: None,
        }),
        _ => notice(kind, tokenized),
    }
}

/// The fields of a presentation that a card shows. No body is read: a token stays a token.
fn presentation_row(
    presentation: &event_bus::ArtifactPresentation,
    tokenized: bool,
) -> PresentationRow {
    let text = |value: &str| -> PresentationText { (value.to_owned(), is_token(value, tokenized)) };
    PresentationRow {
        title: presentation.title.as_deref().map(text),
        caption: presentation.caption.as_deref().map(text),
        artifacts: presentation
            .artifacts
            .iter()
            .map(|artifact| PresentedRow {
                artifact_id: artifact.artifact_id.clone(),
                digest: artifact.sha256.clone(),
                title: text(&artifact.title),
                caption: artifact.caption.as_deref().map(text),
                media_type: text(&artifact.media_type),
            })
            .collect(),
    }
}

pub fn tool_input(tool_name: &str, input: &Value, tokenized: bool) -> ToolInput {
    let parts = match input {
        // The source of a script is the argument worth reading verbatim, whatever else the call sets.
        Value::Object(map)
            if tool_name == "run_js" && map.get("code").is_some_and(Value::is_string) =>
        {
            let code = map["code"].as_str().unwrap_or_default();
            vec![(code.to_owned(), tokenized)]
        }
        _ => render(input, tokenized),
    };
    ToolInput {
        summary: summarize(tool_name, input, tokenized),
        parts: super::normalize(parts),
    }
}

fn token_bytes(value: &str, tokenized: bool) -> Option<u64> {
    tokenized
        .then(|| crate::BodyRef::from_token(value))
        .flatten()
        .map(|reference| reference.byte_len)
}

/// JSON-shaped display parts, with string contents shown verbatim even when nested.
/// A deferred body contains the original string, not its JSON encoding. Inline strings
/// must use that same representation so tokenization cannot change the displayed input.
/// No body is read to build a row.
fn json_parts(value: &Value, tokenized: bool) -> Parts {
    fn walk(value: &Value, tokenized: bool, text: &mut String, parts: &mut Parts) {
        match value {
            Value::String(s) => {
                text.push('"');
                parts.push((std::mem::take(text), false));
                parts.push((s.clone(), token_bytes(s, tokenized).is_some()));
                text.push('"');
            }
            Value::Array(items) => {
                text.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        text.push(',');
                    }
                    walk(item, tokenized, text, parts);
                }
                text.push(']');
            }
            Value::Object(map) => {
                text.push('{');
                for (index, (key, item)) in map.iter().enumerate() {
                    if index > 0 {
                        text.push(',');
                    }
                    text.push_str(&Value::String(key.clone()).to_string());
                    text.push(':');
                    walk(item, tokenized, text, parts);
                }
                text.push('}');
            }
            other => text.push_str(&other.to_string()),
        }
    }
    let mut parts = Vec::new();
    let mut text = String::new();
    walk(value, tokenized, &mut text, &mut parts);
    parts.push((text, false));
    parts
}

/// An object becomes one `key: value` line per entry with strings shown raw, anything else
/// compact JSON. A long string stays a deferred part so no body is read to build a row.
fn render(value: &Value, tokenized: bool) -> Parts {
    let one = |value: &Value| match value {
        Value::String(s) => vec![(s.clone(), token_bytes(s, tokenized).is_some())],
        other => json_parts(other, tokenized),
    };
    let Value::Object(map) = value else {
        return one(value);
    };
    let mut parts = Vec::with_capacity(map.len() * 3);
    for (index, (key, value)) in map.iter().enumerate() {
        parts.push((
            if index == 0 { "" } else { "\n" }.to_owned() + key + ": ",
            false,
        ));
        parts.extend(one(value));
    }
    parts
}

const FILE_KEYS: [&str; 6] = [
    "path",
    "file_path",
    "filePath",
    "file",
    "filename",
    "target",
];
const SUBJECT_KEYS: [&str; 10] = [
    "command",
    "url",
    "query",
    "pattern",
    "name",
    "objective",
    "code",
    "prompt",
    "description",
    "text",
];

fn first_line(value: &str) -> Option<String> {
    let line = value.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut end = line.len().min(SUMMARY_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    Some(
        line[..end]
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect(),
    )
}

fn summarize(tool_name: &str, input: &Value, tokenized: bool) -> Option<String> {
    let map = input.as_object()?;
    let string = |key: &str| -> Option<String> {
        let value = map.get(key)?.as_str()?;
        match token_bytes(value, tokenized) {
            Some(bytes) => Some(format!("{key} ({bytes} bytes)")),
            None => first_line(value),
        }
    };
    if matches!(tool_name, "shell" | "bash")
        && let (Some(action), Some(job)) = (string("action"), string("job_id"))
        && matches!(action.as_str(), "poll" | "stdin" | "stop")
    {
        return Some(format!("{action} {job}"));
    }
    if let (Some(pattern), Some(path)) = (string("pattern"), string("path")) {
        return Some(format!("\"{pattern}\" in {path}"));
    }
    if let Some(found) = FILE_KEYS
        .iter()
        .chain(&SUBJECT_KEYS)
        .find_map(|key| string(key))
    {
        return Some(found);
    }
    let scalars: Vec<String> = map
        .iter()
        .filter_map(|(key, value)| match value {
            Value::String(_) => string(key).map(|s| format!("{key}={s}")),
            Value::Number(_) | Value::Bool(_) => Some(format!("{key}={value}")),
            _ => None,
        })
        .take(4)
        .collect();
    (!scalars.is_empty()).then(|| scalars.join(", "))
}

fn failure(kind: &ProviderFailureKind) -> String {
    match kind {
        ProviderFailureKind::RateLimited => "rate limited".into(),
        ProviderFailureKind::Http { status } => format!("HTTP {status}"),
        ProviderFailureKind::Timeout => "timeout".into(),
        ProviderFailureKind::InvalidResponse => "invalid response".into(),
        ProviderFailureKind::Transport => "transport error".into(),
        ProviderFailureKind::Server => "server error".into(),
        ProviderFailureKind::Quota => "quota exceeded".into(),
        ProviderFailureKind::Auth => "authentication failed".into(),
        ProviderFailureKind::Other => "unclassified failure".into(),
    }
}

fn named(profile: &str, model: Option<&str>) -> String {
    model.map_or_else(|| profile.to_owned(), |model| format!("{profile}/{model}"))
}

/// `named` with the speed and Daybreak that tell two candidates of one model apart.
fn named_with(profile: &str, model: Option<&str>, attributes: Option<&str>) -> String {
    let name = named(profile, model);
    attributes.map_or(name.clone(), |attributes| format!("{name} [{attributes}]"))
}

/// Provider and run-state events a reader should see in the transcript, with the text the
/// core wrote for them. The set is closed: any other event is not a transcript row.
fn notice(kind: &EventKind, tokenized: bool) -> Option<Committed<'_>> {
    let one = |run, role, text: String| {
        Some(Committed {
            run,
            role,
            parts: vec![(text, false)],
            tool: None,
            presentation: None,
            context_len: None,
            compaction: None,
            agent_input: None,
        })
    };
    match kind {
        EventKind::Provider(ProviderEvent::RequestFailed {
            provider,
            model,
            failure: kind,
            detail,
            run_id: Some(run),
            ..
        }) => {
            let mut text = format!("Request to {provider} ({model}) failed: {}", failure(kind));
            if let Some(detail) = detail {
                text.push_str(": ");
                text.push_str(detail);
            }
            one(run, Role::Error, text)
        }
        EventKind::Provider(ProviderEvent::FallbackTriggered {
            from_provider,
            from_model,
            from_attributes,
            to_provider,
            to_model,
            to_attributes,
            failure: kind,
            session_id,
            detail,
            ..
        }) => {
            let mut text = format!(
                "Switched from {} to {} after {}",
                named_with(
                    from_provider,
                    from_model.as_deref(),
                    from_attributes.as_deref()
                ),
                named_with(to_provider, Some(to_model), to_attributes.as_deref()),
                failure(kind)
            );
            if let Some(detail) = detail {
                text.push_str(": ");
                text.push_str(detail);
            }
            one(session_id, Role::Notice, text)
        }
        EventKind::Provider(ProviderEvent::CooldownStarted {
            profile,
            model,
            attributes,
            failure: kind,
            cooldown_ms,
            run_id: Some(run),
        }) => one(
            run,
            Role::Notice,
            format!(
                "Paused {} after {} {}",
                named_with(profile, model.as_deref(), attributes.as_deref()),
                failure(kind),
                cooldown_ms.map_or_else(
                    || "until reconfigured".to_owned(),
                    |ms| format!("for {}s", ms.div_ceil(1000))
                )
            ),
        ),
        EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            from,
            to: to @ (AgentRunPhase::Error | AgentRunPhase::Stopped),
            reason,
            ..
        }) if from != to => {
            let (role, head) = if *to == AgentRunPhase::Error {
                (Role::Error, "Run failed")
            } else {
                (Role::Notice, "Run stopped")
            };
            let mut parts = vec![(head.to_owned(), false)];
            if let Some(reason) = reason {
                parts.push((": ".to_owned(), false));
                parts.push((reason.clone(), tokenized));
            }
            Some(Committed {
                run: run_id,
                role,
                parts: super::normalize(parts),
                tool: None,
                presentation: None,
                context_len: None,
                compaction: None,
                agent_input: None,
            })
        }
        _ => None,
    }
}
