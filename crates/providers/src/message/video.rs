//! Native client-executed `video_read` for OpenAI Responses.
//!
//! The model asks for video through the reserved items `video_metadata_call` and
//! `video_read_call`. The canonical history keeps each of them as a [`ContentBlock::ToolUse`]
//! under a reserved name whose `input` is the confirmed output item, and answers it with a
//! [`ContentBlock::ToolResult`] in the canonical shapes of the table below. A request carries
//! the tool as one declaration ([`declaration`]) that only the OpenAI Responses wire renders.
//!
//! | what | canonical history | native wire |
//! |---|---|---|
//! | reserved call | `ToolUse{id: call_id, name: reserved, input: the item}` | the item as is |
//! | metadata, success | `[Text(json {duration_seconds,width,height,source_fps,has_audio})]` | `video_metadata_call_output` with that object |
//! | frames, success | `[Text(json {frames:[{timestamp_seconds}]}), Image(jpeg or png) × N]` | `video_read_call_output` with `frames[{timestamp_seconds,image_url}]` |
//! | anything else | any content, `is_error` | the same output type with a string |

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::error::ProviderError;
use crate::message::{ChatRequest, ContentBlock, Message, Role, ToolResultContent, ToolSpec};

/// Name of the declaration [`ToolSpec`]; rendered as `{"type":"video_read","execution":"client"}`.
pub const DECLARATION_NAME: &str = "openai.video_read";
/// Name of the [`ContentBlock::ToolUse`] that holds a `video_metadata_call` item.
pub const METADATA_CALL: &str = "openai.video_metadata_call";
/// Name of the [`ContentBlock::ToolUse`] that holds a `video_read_call` item.
pub const READ_CALL: &str = "openai.video_read_call";

const DECLARATION_MARKER: &str = "openai.video_read.client.v1";
const METADATA_ITEM: &str = "video_metadata_call";
const READ_ITEM: &str = "video_read_call";

/// The declaration a request carries to offer native video reading. It has no description:
/// the wire form is fixed by the provider and the schema only marks the tool.
#[must_use]
pub fn declaration() -> ToolSpec {
    ToolSpec {
        name: DECLARATION_NAME.to_owned(),
        description: String::new(),
        description_overridden: false,
        codex_nullable_closed_v1: false,
        input_schema: json!({ "x-evorch-native": DECLARATION_MARKER }),
    }
}

/// Whether `tool` is the declaration of [`declaration`].
#[must_use]
pub fn is_declaration(tool: &ToolSpec) -> bool {
    tool.name == DECLARATION_NAME
        && tool.input_schema == json!({ "x-evorch-native": DECLARATION_MARKER })
}

/// Whether any of `tools` is the declaration.
#[must_use]
pub fn declares(tools: &[ToolSpec]) -> bool {
    tools.iter().any(is_declaration)
}

/// Whether `name` is the name of a reserved call block.
#[must_use]
pub fn is_reserved_name(name: &str) -> bool {
    kind_of_name(name).is_some()
}

/// The declaration as compared across a restart: the wire definition, not the marker.
#[must_use]
pub fn comparison_definition() -> Value {
    json!({ "name": DECLARATION_NAME, "type": "video_read", "execution": "client" })
}

/// Which reserved item a call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeCallKind {
    /// `video_metadata_call`.
    Metadata,
    /// `video_read_call`.
    Read,
}

impl NativeCallKind {
    fn item_type(self) -> &'static str {
        match self {
            Self::Metadata => METADATA_ITEM,
            Self::Read => READ_ITEM,
        }
    }
}

pub(crate) fn kind_of_name(name: &str) -> Option<NativeCallKind> {
    match name {
        METADATA_CALL => Some(NativeCallKind::Metadata),
        READ_CALL => Some(NativeCallKind::Read),
        _ => None,
    }
}

/// What a `video_read_call` asks for. Audio and crop are only reported: they are refused by
/// whoever executes the call.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadArgs {
    /// First second to read; `0` when the item has none.
    pub start_seconds: f64,
    /// Exclusive end; the end of the video when absent.
    pub end_seconds: Option<f64>,
    /// Requested frames per second.
    pub fps: Option<f64>,
    /// Requested `(width, height)` of the returned frames.
    pub size: Option<(u32, u32)>,
    /// The item asks for a crop.
    pub crop_requested: bool,
    /// The item lists `frames` among its modalities.
    pub frames_requested: bool,
}

/// A parsed reserved call.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeCall {
    /// Which item it is.
    pub kind: NativeCallKind,
    /// The call's identifier, equal to the [`ContentBlock::ToolUse`] id.
    pub call_id: String,
    /// The video the model asks about.
    pub video_id: String,
    /// The read arguments of a `video_read_call`.
    pub read: Option<ReadArgs>,
}

/// Why a reserved item or a history holding one is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoItemError {
    /// A reserved call that this request or run never offered.
    Unauthorized { call_id: String },
    /// The item or its place in the history has the wrong form.
    Malformed {
        call_id: String,
        reason: &'static str,
    },
    /// The call id belongs to more than one tool call.
    DuplicateId { call_id: String },
    /// A result with no reserved call before it.
    OrphanResult { call_id: String },
    /// A reserved call nothing answers.
    UnansweredCall { call_id: String },
    /// A reserved call that is answered more than once.
    DuplicateResult { call_id: String },
}

impl VideoItemError {
    /// A stable classification, safe to put in an error message.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unauthorized { .. } => "unauthorized",
            Self::Malformed { .. } => "malformed",
            Self::DuplicateId { .. } => "duplicate_id",
            Self::OrphanResult { .. } => "orphan_result",
            Self::UnansweredCall { .. } => "unanswered_call",
            Self::DuplicateResult { .. } => "duplicate_result",
        }
    }

    /// The call the error is about.
    #[must_use]
    pub fn call_id(&self) -> &str {
        match self {
            Self::Unauthorized { call_id }
            | Self::Malformed { call_id, .. }
            | Self::DuplicateId { call_id }
            | Self::OrphanResult { call_id }
            | Self::UnansweredCall { call_id }
            | Self::DuplicateResult { call_id } => call_id,
        }
    }

    fn to_provider_error(&self) -> ProviderError {
        let detail = match self {
            Self::Malformed { reason, .. } => format!(" ({reason})"),
            _ => String::new(),
        };
        ProviderError::Request(format!(
            "video_read: {} call_id={}{detail}",
            self.code(),
            self.call_id()
        ))
    }
}

impl std::fmt::Display for VideoItemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "video_read: {} call_id={}", self.code(), self.call_id())
    }
}

impl std::error::Error for VideoItemError {}

fn malformed(call_id: &str, reason: &'static str) -> VideoItemError {
    VideoItemError::Malformed {
        call_id: call_id.to_owned(),
        reason,
    }
}

fn number(value: &Value, call_id: &str, reason: &'static str) -> Result<f64, VideoItemError> {
    value
        .as_f64()
        .filter(|number| number.is_finite())
        .ok_or_else(|| malformed(call_id, reason))
}

fn size(value: &Value, call_id: &str) -> Result<(u32, u32), VideoItemError> {
    let dimension = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| malformed(call_id, "size"))
    };
    Ok((dimension("width")?, dimension("height")?))
}

/// Parses the block `ToolUse{id, name, input}` of a reserved call.
///
/// # Errors
/// [`VideoItemError::Malformed`] when the name is not reserved or `input` is not the item
/// the name stands for: an object whose `type` matches, `execution` is `client`, `call_id`
/// equals `id` and `video_id` is a string; a read's numbers and `size` must be well formed.
pub fn parse_call(id: &str, name: &str, input: &Value) -> Result<NativeCall, VideoItemError> {
    let kind = kind_of_name(name).ok_or_else(|| malformed(id, "name"))?;
    let item = input.as_object().ok_or_else(|| malformed(id, "item"))?;
    if item.get("type").and_then(Value::as_str) != Some(kind.item_type()) {
        return Err(malformed(id, "type"));
    }
    if item.get("execution").and_then(Value::as_str) != Some("client") {
        return Err(malformed(id, "execution"));
    }
    if item.get("call_id").and_then(Value::as_str) != Some(id) {
        return Err(malformed(id, "call_id"));
    }
    let video_id = item
        .get("video_id")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed(id, "video_id"))?
        .to_owned();
    let read = match kind {
        NativeCallKind::Metadata => None,
        NativeCallKind::Read => {
            let present = |key: &str| item.get(key).filter(|value| !value.is_null());
            let frames = present("frames");
            if frames.is_some_and(|frames| !frames.is_object()) {
                return Err(malformed(id, "frames"));
            }
            let in_frames = |key: &str| {
                frames
                    .and_then(|frames| frames.get(key))
                    .filter(|v| !v.is_null())
            };
            let modalities = match present("modalities") {
                None => Vec::new(),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(Value::as_str)
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| malformed(id, "modalities"))?,
                Some(_) => return Err(malformed(id, "modalities")),
            };
            Some(ReadArgs {
                start_seconds: present("start_seconds")
                    .map(|value| number(value, id, "start_seconds"))
                    .transpose()?
                    .unwrap_or(0.0),
                end_seconds: present("end_seconds")
                    .map(|value| number(value, id, "end_seconds"))
                    .transpose()?,
                fps: in_frames("fps")
                    .map(|value| number(value, id, "fps"))
                    .transpose()?,
                size: in_frames("size").map(|value| size(value, id)).transpose()?,
                crop_requested: in_frames("crop").is_some(),
                frames_requested: modalities.contains(&"frames"),
            })
        }
    };
    Ok(NativeCall {
        kind,
        call_id: id.to_owned(),
        video_id,
        read,
    })
}

fn tool_uses(message: &Message) -> impl Iterator<Item = (&str, &str, &Value)> {
    message.content.iter().filter_map(|block| match block {
        ContentBlock::ToolUse { id, name, input } => Some((id.as_str(), name.as_str(), input)),
        _ => None,
    })
}

fn results(message: &Message) -> impl Iterator<Item = &str> {
    message.content.iter().filter_map(|block| match block {
        ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
        _ => None,
    })
}

/// Checks a response right after it arrived, before it is appended to `history`. The results
/// are not there yet. `authorized` is whether this request offered the declaration to this
/// run's video member.
///
/// # Errors
/// [`VideoItemError`] for a reserved call that is unauthorized, malformed or whose id any
/// other tool call of the response or of `history` already uses.
pub fn validate_batch(
    history: &[Message],
    response: &Message,
    authorized: bool,
) -> Result<(), VideoItemError> {
    for (id, name, input) in tool_uses(response).filter(|(_, name, _)| is_reserved_name(name)) {
        if !authorized {
            return Err(VideoItemError::Unauthorized {
                call_id: id.to_owned(),
            });
        }
        parse_call(id, name, input)?;
        let in_response = tool_uses(response)
            .filter(|(other, _, _)| *other == id)
            .count();
        let in_history = history
            .iter()
            .flat_map(tool_uses)
            .any(|(other, _, _)| other == id);
        if in_response > 1 || in_history {
            return Err(VideoItemError::DuplicateId {
                call_id: id.to_owned(),
            });
        }
    }
    Ok(())
}

/// Every reserved call of `messages` with its `(message, block)` position.
fn reserved_calls(messages: &[Message]) -> Vec<(usize, &str, &str, &Value)> {
    messages
        .iter()
        .enumerate()
        .flat_map(|(index, message)| {
            tool_uses(message)
                .filter(|(_, name, _)| is_reserved_name(name))
                .map(move |(id, name, input)| (index, id, name, input))
        })
        .collect()
}

/// Checks a history that is restored: the form of every reserved call, that no other tool
/// call shares its id, and that each result of a reserved call comes after the call and
/// answers it once. An unanswered call is allowed here (a batch can still be running).
///
/// # Errors
/// The first [`VideoItemError`] found, in history order.
pub fn validate_history(messages: &[Message]) -> Result<(), VideoItemError> {
    let calls = reserved_calls(messages);
    let all_ids: Vec<&str> = messages
        .iter()
        .flat_map(tool_uses)
        .map(|(id, _, _)| id)
        .collect();
    for (_, id, name, input) in &calls {
        parse_call(id, name, input)?;
        if all_ids.iter().filter(|other| *other == id).count() > 1 {
            return Err(VideoItemError::DuplicateId {
                call_id: (*id).to_owned(),
            });
        }
    }
    let first_use: BTreeMap<&str, usize> = calls
        .iter()
        .map(|(index, id, _, _)| (*id, *index))
        .collect();
    let mut answered = BTreeSet::new();
    for (index, message) in messages.iter().enumerate() {
        for id in results(message) {
            let Some(call_index) = first_use.get(id) else {
                continue;
            };
            if *call_index >= index {
                return Err(VideoItemError::OrphanResult {
                    call_id: id.to_owned(),
                });
            }
            if !answered.insert(id) {
                return Err(VideoItemError::DuplicateResult {
                    call_id: id.to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// Checks a finished history right before it is sent natively: [`validate_history`], and
/// each reserved call must have exactly one result later on. Only an assistant message
/// holds a reserved call and only a later user message holds its result, because any other
/// role is left out of the wire input and would turn the call into one nothing answers.
///
/// # Errors
/// The first [`VideoItemError`] found; a call or result in the wrong role or order is
/// [`VideoItemError::Malformed`] with reason `role`.
pub fn validate_request_history(messages: &[Message]) -> Result<(), VideoItemError> {
    let calls = reserved_calls(messages);
    for (call_index, id, _, _) in &calls {
        if messages[*call_index].role != Role::Assistant {
            return Err(malformed(id, "role"));
        }
        for (index, message) in messages.iter().enumerate() {
            if results(message).any(|result| result == *id)
                && (index <= *call_index || message.role != Role::User)
            {
                return Err(malformed(id, "role"));
            }
        }
    }
    validate_history(messages)?;
    for (_, id, _, _) in &calls {
        let answers = messages
            .iter()
            .flat_map(results)
            .filter(|result| result == id)
            .count();
        match answers {
            0 => {
                return Err(VideoItemError::UnansweredCall {
                    call_id: (*id).to_owned(),
                });
            }
            1 => {}
            _ => {
                return Err(VideoItemError::DuplicateResult {
                    call_id: (*id).to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// Refuses a request that declares native video reading, for a client that cannot carry it.
/// Call it first in every entry point, before authentication or any request leaves.
///
/// # Errors
/// [`ProviderError::Request`] when `request.tools` holds the declaration.
pub fn check_unsupported(request: &ChatRequest) -> Result<(), ProviderError> {
    if declares(&request.tools) {
        return Err(ProviderError::Request(
            "video_read: declaration_unsupported".to_owned(),
        ));
    }
    Ok(())
}

/// Checks a request that is about to be sent natively, in the order the wire reads it.
pub(crate) fn check_native(messages: &[Message]) -> Result<(), ProviderError> {
    validate_request_history(messages).map_err(|error| error.to_provider_error())
}

/// What a text projection is for. Nothing else may use [`textualize_batches`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextProjectionUse {
    /// A summary written by a model that is offered no tools.
    IndependentSummary,
    /// A fork onto a member that cannot read video natively.
    UnsupportedFork,
}

/// A text projection was asked for under a request that declares native video reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextProjectionRefused;

impl std::fmt::Display for TextProjectionRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a text projection of video batches is refused while video_read is declared")
    }
}

impl std::error::Error for TextProjectionRefused {}

/// The block as text evidence, for transcripts and summaries that must not carry an
/// executable wire item or a base64 payload. `None` drops provider-native state.
#[must_use]
pub fn evidence_block(block: &ContentBlock) -> Option<ContentBlock> {
    let text = match block {
        ContentBlock::Anthropic { .. }
        | ContentBlock::ResponsesReasoning { .. }
        | ContentBlock::Compaction { .. } => return None,
        ContentBlock::ToolUse { id, name, input } => {
            format!("[tool call {name} id={id}]\n{input}")
        }
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
        } => {
            let output = content
                .iter()
                .map(ToolResultContent::text_or_image_note)
                .collect::<Vec<_>>()
                .join("\n");
            format!("[tool result id={tool_call_id} is_error={is_error}]\n{output}")
        }
        _ => return Some(block.clone()),
    };
    Some(ContentBlock::Text { text })
}

/// Projects every video batch of `messages` to text and leaves the rest as it is. A batch is
/// an assistant message holding a reserved call together with the messages that answer any
/// tool call of it; all their blocks go through [`evidence_block`], so no executable video
/// item, no frame and no video reference remains while the rest of the history stays
/// byte-identical.
///
/// Use it only for the purposes of [`TextProjectionUse`]. It must not serve a request of an
/// Agent whose run is bound to a video member: when such a request cannot go out natively
/// the caller holds it before any scope change, re-summary or send, and no variant exists
/// to project it. A `tools` list that declares the tool is refused. It is a pure function
/// and never rewrites the canonical history.
///
/// # Errors
/// [`TextProjectionRefused`] when `tools` holds the declaration.
pub fn textualize_batches(
    messages: &[Message],
    tools: &[ToolSpec],
    _purpose: TextProjectionUse,
) -> Result<Vec<Message>, TextProjectionRefused> {
    if declares(tools) {
        return Err(TextProjectionRefused);
    }
    let mut batch_ids = BTreeSet::new();
    let mut projected = BTreeSet::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role == Role::Assistant
            && tool_uses(message).any(|(_, name, _)| is_reserved_name(name))
        {
            projected.insert(index);
            batch_ids.extend(tool_uses(message).map(|(id, _, _)| id));
        }
    }
    for (index, message) in messages.iter().enumerate() {
        if results(message).any(|id| batch_ids.contains(id)) {
            projected.insert(index);
        }
    }
    Ok(messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            if !projected.contains(&index) {
                return Some(message.clone());
            }
            let content: Vec<_> = message.content.iter().filter_map(evidence_block).collect();
            (!content.is_empty()).then_some(Message {
                role: message.role,
                content,
            })
        })
        .collect())
}

/// What a run's raw history says about offering native video reading to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HistoryVideo {
    /// No call under a reserved name came before the first video reference (or there is
    /// neither): a member that can read video is offered the declaration, any other member
    /// gets the text projection of [`project_for_unsupported_member`].
    Eligible,
    /// An ordinary call under a reserved name was made before any video was read, as before
    /// this feature existed: nothing is declared and nothing is projected, so the wire is the
    /// one the run always had. This is also the value of a history nobody classified.
    #[default]
    Unavailable,
}

fn has_video_part(message: &Message) -> bool {
    message.content.iter().any(|block| match block {
        ContentBlock::ToolResult { content, .. } => content
            .iter()
            .any(|part| matches!(part, ToolResultContent::Video { .. })),
        _ => false,
    })
}

/// Whether a result of `raw` holds a typed reference to a video the host opened. Only the
/// host creates one, when `read` opened a video file.
#[must_use]
pub fn has_video_reference(raw: &[Message]) -> bool {
    raw.iter().any(has_video_part)
}

/// Classifies a run from its whole raw history, not from a window of it: the first of an
/// ordinary call under a reserved name and a typed video reference decides. A pure function.
#[must_use]
pub fn classify_history(raw: &[Message]) -> HistoryVideo {
    for message in raw {
        if has_video_part(message) {
            return HistoryVideo::Eligible;
        }
        if tool_uses(message).any(|(_, name, _)| is_reserved_name(name)) {
            return HistoryVideo::Unavailable;
        }
    }
    HistoryVideo::Eligible
}

fn native_call_text(id: &str, input: &Value) -> ContentBlock {
    ContentBlock::Text {
        text: format!("[native video call id={id}; not available to this model]\n{input}"),
    }
}

fn native_result_text(id: &str, content: &[ToolResultContent], is_error: bool) -> ContentBlock {
    let output = content
        .iter()
        .map(ToolResultContent::text_or_image_note)
        .collect::<Vec<_>>()
        .join("\n");
    ContentBlock::Text {
        text: format!("[native video result id={id} is_error={is_error}]\n{output}"),
    }
}

/// Projects the native video calls of an [`HistoryVideo::Eligible`] history to text, for a
/// member that cannot read video natively, and leaves every other block as it is.
///
/// * A reserved call becomes a text block holding its item, placed before the first tool call
///   left in its message (at the call's place when none is left).
/// * The results of a response's reserved calls are taken out of the messages that answer it
///   (up to the next assistant message) and put, one text block each in the calls' order,
///   into one new user message directly after the last other result of the same response
///   (at the first taken result's place when there is none).
/// * A video reference in any result becomes its note.
///
/// A response's range closes at the next assistant message, so a prefix that ends where a
/// response's results end projects to a prefix of the projection. It never rewrites the
/// canonical history and names no reserved item in what it produces.
///
/// # Errors
/// [`VideoItemError::UnansweredCall`] for a reserved call no result answers.
pub fn project_for_unsupported_member(
    messages: &[Message],
) -> Result<Vec<Message>, VideoItemError> {
    let mut work = messages.to_vec();
    let assistants: Vec<usize> = work
        .iter()
        .enumerate()
        .filter(|(_, message)| {
            message.role == Role::Assistant
                && tool_uses(message).any(|(_, name, _)| is_reserved_name(name))
        })
        .map(|(index, _)| index)
        .collect();
    // From the last response to the first, so a change never shifts a position still to come.
    for &index in assistants.iter().rev() {
        let calls: Vec<(String, Value)> = tool_uses(&work[index])
            .filter(|(_, name, _)| is_reserved_name(name))
            .map(|(id, _, input)| (id.to_owned(), input.clone()))
            .collect();
        let other_ids: BTreeSet<String> = tool_uses(&work[index])
            .filter(|(_, name, _)| !is_reserved_name(name))
            .map(|(id, _, _)| id.to_owned())
            .collect();
        let end = work[index + 1..]
            .iter()
            .position(|message| message.role == Role::Assistant)
            .map_or(work.len(), |offset| index + 1 + offset);

        let mut answers: BTreeMap<String, (Vec<ToolResultContent>, bool)> = BTreeMap::new();
        let mut first_taken = None;
        let mut last_other = None;
        for (position, message) in work.iter_mut().enumerate().take(end).skip(index + 1) {
            let before = message.content.len();
            let mut kept = Vec::with_capacity(before);
            for block in std::mem::take(&mut message.content) {
                match block {
                    ContentBlock::ToolResult {
                        tool_call_id,
                        content,
                        is_error,
                    } if calls.iter().any(|(id, _)| *id == tool_call_id) => {
                        first_taken.get_or_insert(position);
                        answers.entry(tool_call_id).or_insert((content, is_error));
                    }
                    other => {
                        if matches!(&other, ContentBlock::ToolResult { tool_call_id, .. }
                            if other_ids.contains(tool_call_id))
                        {
                            last_other = Some(position);
                        }
                        kept.push(other);
                    }
                }
            }
            message.content = kept;
        }
        let mut results = Vec::with_capacity(calls.len());
        for (id, _) in &calls {
            let (content, is_error) =
                answers
                    .get(id)
                    .ok_or_else(|| VideoItemError::UnansweredCall {
                        call_id: id.clone(),
                    })?;
            results.push(native_result_text(id, content, *is_error));
        }
        let results = Message {
            role: Role::User,
            content: results,
        };
        // Where the new message goes, in `work` before any emptied message is dropped.
        let at = match (last_other, first_taken) {
            (Some(position), _) => position + 1,
            (None, Some(position)) if work[position].content.is_empty() => position,
            (None, Some(position)) => position + 1,
            (None, None) => end,
        };
        work.insert(at, results);
        // Messages the results left empty go; the new one is never empty.
        let mut position = end + 1;
        while position > index + 1 {
            position -= 1;
            if work[position].content.is_empty() {
                work.remove(position);
            }
        }

        // The calls themselves.
        let message = &mut work[index];
        let mut kept = Vec::with_capacity(message.content.len());
        let mut texts = Vec::with_capacity(calls.len());
        let mut first_native = None;
        for block in std::mem::take(&mut message.content) {
            match &block {
                ContentBlock::ToolUse { id, name, input } if is_reserved_name(name) => {
                    first_native.get_or_insert(kept.len());
                    texts.push(native_call_text(id, input));
                }
                _ => kept.push(block),
            }
        }
        let place = kept
            .iter()
            .position(|block| matches!(block, ContentBlock::ToolUse { .. }))
            .or(first_native)
            .unwrap_or(kept.len());
        kept.splice(place..place, texts);
        message.content = kept;
    }
    for message in &mut work {
        for block in &mut message.content {
            if let ContentBlock::ToolResult { content, .. } = block {
                for part in content.iter_mut() {
                    if matches!(part, ToolResultContent::Video { .. }) {
                        *part = ToolResultContent::Text {
                            text: part.text_or_image_note().into_owned(),
                        };
                    }
                }
            }
        }
    }
    Ok(work)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod converter_tests;

#[cfg(test)]
mod projection_tests;
