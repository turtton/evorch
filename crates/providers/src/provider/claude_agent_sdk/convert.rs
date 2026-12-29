//! Canonical history <-> bridge frames (ADR 0048, decisions 1 and 2). Pure: no I/O.
//!
//! The host's conversation is the record; the SDK session only holds a copy. A
//! request is therefore read as "what the host added since the session last
//! agreed with it", and anything that is not a plain continuation is refused
//! instead of being flattened or replayed into a session.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::protocol::{self, BlockSummary, CatalogTool, ToolContent};
use crate::{
    ChatResponse, ContentBlock, FinishReason, Message, ProviderError, Role, StreamEvent,
    ToolResultContent, ToolSpec, Usage,
};

/// The MCP namespace the bridge serves the host catalog under.
pub(super) const TOOL_PREFIX: &str = "mcp__evorch__";

/// The digest of the effective catalog a session is started with: the tools in the order the
/// host sent them, as the bridge is given them. A binding records it; so does restart evidence.
pub(super) fn catalog_digest(tools: &[ToolSpec]) -> String {
    digest(&[&serde_json::to_string(&catalog_of(tools)).unwrap_or_default()])
}

pub(super) fn catalog_of(tools: &[ToolSpec]) -> Vec<CatalogTool> {
    tools
        .iter()
        .map(|tool| CatalogTool {
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
        })
        .collect()
}

/// What identifies a content block of an assistant message, whether the SDK reported it as a
/// stream result or the CLI wrote it to its transcript: its kind and the content the host
/// records. Opaque provider state (`redacted_thinking`) is a block like any other here: its
/// presence and payload must be in the copy too, though the host records nothing of it.
pub(super) fn block_key(block: &Value) -> Option<String> {
    match block["type"].as_str()? {
        "redacted_thinking" => Some(format!(
            "redacted_thinking:{}",
            block["data"].as_str().unwrap_or_default()
        )),
        "text" => Some(format!(
            "text:{}",
            block["text"].as_str().unwrap_or_default()
        )),
        "thinking" => Some(format!(
            "thinking:{}",
            block["thinking"].as_str().unwrap_or_default()
        )),
        "tool_use" => Some(format!(
            "tool_use:{}",
            canonical(&serde_json::json!({
                "id": block["id"],
                "name": block["name"],
                "input": block["input"],
            }))
        )),
        other => Some(format!("{other}:")),
    }
}

pub(super) fn system_text(messages: &[Message]) -> String {
    messages
        .iter()
        .filter(|message| message.role == Role::System)
        .flat_map(|message| &message.content)
        .filter_map(ContentBlock::text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn digest(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Whether `text` has the form of a digest [`digest`] produces: 64 lowercase hexadecimal digits.
/// A saved catalog digest of any other form identifies no catalog.
pub(super) fn is_catalog_digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// What identifies a message as part of the shared conversation: its role, the
/// text a user sent, and the tool-call IDs on either side. An assistant's prose
/// is left out: the host stores the response it was handed, and the session
/// agreeing on *which calls were made* is what keeps results from being misrouted.
pub(super) fn shape(message: &Message) -> String {
    let role = match message.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let mut parts = vec![role.to_owned()];
    for block in &message.content {
        match block {
            ContentBlock::Text { text } if message.role == Role::User => {
                parts.push(format!("text:{text}"));
            }
            ContentBlock::ToolUse { id, .. } => parts.push(format!("call:{id}")),
            ContentBlock::ToolResult {
                tool_call_id,
                is_error,
                ..
            } => parts.push(format!("result:{tool_call_id}:{is_error}")),
            ContentBlock::Image { .. } if message.role == Role::User => {
                parts.push("image".to_owned());
            }
            _ => {}
        }
    }
    digest(&parts.iter().map(String::as_str).collect::<Vec<_>>())
}

/// Digest of everything a message says: every block with its text, tool names, call IDs,
/// arguments, results and images. Unlike [`shape`] it changes when any of that does; it
/// is what the binding's fingerprint of the host history is made of.
pub(super) fn content_digest(message: &Message) -> String {
    let value = serde_json::to_value(message).unwrap_or(Value::Null);
    digest(&[&canonical(&value)])
}

/// JSON with every object's keys in sorted order, so that equal content is equal text
/// however the value was built or stored.
pub(super) fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical(&map[key])
                    )
                })
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

/// A host tool result, ready for the call it answers.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct HostResult {
    pub call_id: String,
    pub content: Vec<ToolContent>,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Input {
    /// The user-side input that starts a turn: its text and images, in the host's order.
    Turn {
        content: Vec<ToolContent>,
        /// What `content` comes to (see [`BlockSummary`]): what the bridge must report it
        /// received, and the host's side of the record of any conversion.
        sent: Vec<BlockSummary>,
    },
    /// Answers for the waiting batch, and the user-side text and images that came with them
    /// in the host's order. The input is handed to the SDK before the results are
    /// returned, so that it attaches to the same inference as the results.
    Results {
        results: Vec<HostResult>,
        queued: Option<Queued>,
    },
}

/// The user-side input that came with tool results: ordered text and image blocks, and what
/// they come to as the host hands them over (see [`BlockSummary`]).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Queued {
    pub content: Vec<ToolContent>,
    pub sent: Vec<BlockSummary>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Plan {
    pub input: Input,
    /// The shapes of the tail the session is about to consume.
    pub consumed: Vec<String>,
}

fn refuse(detail: impl std::fmt::Display) -> ProviderError {
    ProviderError::Request(format!("Claude Agent SDK backend: {detail}"))
}

/// Reads the part of `conversation` the session has not seen.
///
/// `history` holds the shapes the session already agrees on and `pending` the call
/// IDs of the last assistant batch the host has not answered yet.
pub(super) fn plan(
    conversation: &[&Message],
    history: &[String],
    pending: &[String],
) -> Result<Plan, ProviderError> {
    if conversation.len() < history.len() {
        return Err(refuse(format!(
            "the host history has {} messages but the session already holds {} (a compaction or edit \
             rewrote it); a session cannot be reseeded in this build",
            conversation.len(),
            history.len()
        )));
    }
    if let Some(index) = history
        .iter()
        .zip(conversation)
        .position(|(held, message)| *held != shape(message))
    {
        return Err(refuse(format!(
            "the host history no longer matches the session at message {index} (another model or \
             an edit changed it); a session cannot be reseeded in this build"
        )));
    }
    let tail = &conversation[history.len()..];
    if tail.is_empty() {
        return Err(refuse("the request carries no new input"));
    }
    let consumed = tail.iter().map(|message| shape(message)).collect();
    let input = if pending.is_empty() {
        let content = turn_blocks(tail)?;
        protocol::check_user_input(&content).map_err(refuse)?;
        let sent = protocol::summarize(&content).map_err(refuse)?;
        Input::Turn { content, sent }
    } else {
        let (results, queued) = results(tail, pending)?;
        Input::Results { results, queued }
    };
    Ok(Plan { input, consumed })
}

/// The user-side blocks of new messages, in the host's order: the text between two images stays
/// one block with the images where the user put them, and adjacent text (of one message or of
/// several) is joined by a blank line as it always has been. Text that is only whitespace
/// carries nothing and the API refuses it as a block, so it is dropped. A turn and the input
/// that comes with tool results are put together by this one rule.
#[derive(Default)]
struct UserBlocks<'a> {
    blocks: Vec<ToolContent>,
    run: Vec<&'a str>,
    /// Whether any block was added, even one that carries nothing.
    any: bool,
}

impl<'a> UserBlocks<'a> {
    fn text(&mut self, text: &'a str) {
        self.any = true;
        self.run.push(text);
    }

    fn image(&mut self, media_type: &str, data: &str) {
        self.any = true;
        self.flush();
        self.blocks.push(ToolContent::Image {
            data: data.to_owned(),
            mime_type: media_type.to_owned(),
        });
    }

    fn flush(&mut self) {
        let text = self.run.join("\n\n");
        self.run.clear();
        if !text.trim().is_empty() {
            self.blocks.push(ToolContent::Text { text });
        }
    }

    fn finish(mut self) -> Vec<ToolContent> {
        self.flush();
        self.blocks
    }
}

fn turn_blocks(tail: &[&Message]) -> Result<Vec<ToolContent>, ProviderError> {
    let mut input = UserBlocks::default();
    for message in tail {
        if message.role != Role::User {
            return Err(refuse(
                "an assistant message arrived that the session did not produce",
            ));
        }
        for block in &message.content {
            match block {
                ContentBlock::Text { text } => input.text(text),
                ContentBlock::Image { media_type, data } => input.image(media_type, data),
                ContentBlock::ToolResult { tool_call_id, .. } => {
                    return Err(refuse(format!(
                        "a result for {tool_call_id} arrived but no call is waiting for one"
                    )));
                }
                _ => return Err(refuse("a user message carries a block it cannot deliver")),
            }
        }
    }
    let blocks = input.finish();
    if blocks.is_empty() {
        return Err(refuse("the new user input is empty"));
    }
    Ok(blocks)
}

type Answered = (Vec<HostResult>, Option<Queued>);

fn results(tail: &[&Message], pending: &[String]) -> Result<Answered, ProviderError> {
    let mut answered: Vec<HostResult> = Vec::new();
    let mut input = UserBlocks::default();
    for message in tail {
        for block in &message.content {
            let ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } = block
            else {
                if message.role != Role::User {
                    return Err(refuse(
                        "an assistant message arrived that the session did not produce",
                    ));
                }
                match block {
                    ContentBlock::Text { text } => input.text(text),
                    ContentBlock::Image { media_type, data } => input.image(media_type, data),
                    _ => return Err(refuse("a user message carries a block it cannot deliver")),
                }
                continue;
            };
            if input.any {
                return Err(refuse(
                    "user input arrived before a tool result; the order cannot be kept",
                ));
            }
            if !pending.contains(tool_call_id) {
                return Err(refuse(format!(
                    "a result for {tool_call_id} arrived but that call is not waiting"
                )));
            }
            if answered.iter().any(|held| held.call_id == *tool_call_id) {
                return Err(refuse(format!("{tool_call_id} was answered twice")));
            }
            answered.push(HostResult {
                call_id: tool_call_id.clone(),
                content: tool_content(content),
                is_error: *is_error,
            });
        }
    }
    if let Some(missing) = pending
        .iter()
        .find(|id| !answered.iter().any(|held| held.call_id == **id))
    {
        return Err(refuse(format!(
            "the batch is not complete: {missing} has no result yet"
        )));
    }
    let queued = if input.any {
        let content = input.finish();
        if content.is_empty() {
            return Err(refuse("the user input that came with the results is empty"));
        }
        // Refused here, before anything is released: a result is never let go ahead of an
        // input that cannot be delivered.
        protocol::check_user_input(&content).map_err(refuse)?;
        let sent = protocol::summarize(&content).map_err(refuse)?;
        Some(Queued { content, sent })
    } else {
        None
    };
    Ok((answered, queued))
}

fn tool_content(content: &[ToolResultContent]) -> Vec<ToolContent> {
    let mapped: Vec<ToolContent> = content
        .iter()
        .map(|part| match part {
            ToolResultContent::Text { text } => ToolContent::Text { text: text.clone() },
            ToolResultContent::Image {
                media_type, data, ..
            } => ToolContent::Image {
                data: data.clone(),
                mime_type: media_type.clone(),
            },
            video @ ToolResultContent::Video { .. } => ToolContent::Text {
                text: video.text_or_image_note().into_owned(),
            },
        })
        .collect();
    if mapped.is_empty() {
        vec![ToolContent::Text {
            text: String::new(),
        }]
    } else {
        mapped
    }
}

/// One call of a batch that is entirely outside the host catalog, as the model made it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ForeignCall {
    pub id: String,
    /// The name the model used (not the host's: nothing of the host has it).
    pub name: String,
    pub input: Value,
}

/// One finished inference step as the host records it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Step {
    pub response: ChatResponse,
    /// Call IDs of the batch the host now has to answer, in order.
    pub calls: Vec<String>,
    /// The calls of a batch that is entirely outside the host catalog, in order (empty for any
    /// other step). The response records each of them under [`crate::SDK_UNAVAILABLE_TOOL`] with
    /// the input the model gave, and `calls` still names them: no host tool is behind any of
    /// them, and only the Claude Code CLI's rejection of the batch answers them.
    pub foreign: Vec<ForeignCall>,
}

/// Why [`step_of_run`] refuses a step.
#[derive(Debug)]
pub(super) struct Refused {
    pub error: ProviderError,
    /// The calls outside the catalog of a refused mixed batch, for its diagnostic only (empty for
    /// every other refusal).
    pub mixed: Vec<ForeignCall>,
}

impl From<ProviderError> for Refused {
    fn from(error: ProviderError) -> Self {
        Self {
            error,
            mixed: Vec::new(),
        }
    }
}

pub(super) fn step_from_completed(
    content: &[Value],
    stop_reason: Option<&str>,
    usage: &Value,
) -> Result<Step, ProviderError> {
    build_step(content, stop_reason, usage, None).map_err(|refused| refused.error)
}

/// [`step_from_completed`] for a run's step: a call whose name is not a tool of `tools` under
/// the host namespace is a call outside the catalog. A batch of such calls only is carried (as
/// [`Step::foreign`]); a batch that mixes them with host calls is refused.
pub(super) fn step_of_run(
    content: &[Value],
    stop_reason: Option<&str>,
    usage: &Value,
    tools: &[ToolSpec],
) -> Result<Step, Refused> {
    build_step(content, stop_reason, usage, Some(tools))
}

fn build_step(
    content: &[Value],
    stop_reason: Option<&str>,
    usage: &Value,
    catalog: Option<&[ToolSpec]>,
) -> Result<Step, Refused> {
    let mut blocks = Vec::new();
    let mut calls = Vec::new();
    let mut foreign: Vec<ForeignCall> = Vec::new();
    let mut hosted = 0_usize;
    for block in content {
        match block["type"].as_str() {
            Some("text") => blocks.push(ContentBlock::Text {
                text: block["text"].as_str().unwrap_or_default().to_owned(),
            }),
            Some("thinking") => blocks.push(ContentBlock::Reasoning {
                text: block["thinking"].as_str().unwrap_or_default().to_owned(),
                replay: None,
            }),
            // Opaque provider state with nothing to show or replay to another wire.
            Some("redacted_thinking") => {}
            Some("tool_use") => {
                let id = block["id"]
                    .as_str()
                    .ok_or_else(|| refuse("a tool call has no ID"))?;
                let raw = block["name"]
                    .as_str()
                    .ok_or_else(|| refuse("a tool call has no name"))?;
                calls.push(id.to_owned());
                let host = raw.strip_prefix(TOOL_PREFIX);
                match (catalog, host) {
                    (None, None) => {
                        return Err(
                            refuse("a tool call is outside the host catalog namespace").into()
                        );
                    }
                    (Some(tools), host)
                        if !host.is_some_and(|name| tools.iter().any(|tool| tool.name == name)) =>
                    {
                        foreign.push(ForeignCall {
                            id: id.to_owned(),
                            name: raw.to_owned(),
                            input: block["input"].clone(),
                        });
                        blocks.push(ContentBlock::ToolUse {
                            id: id.to_owned(),
                            name: crate::SDK_UNAVAILABLE_TOOL.to_owned(),
                            input: block["input"].clone(),
                        });
                    }
                    (_, host) => {
                        hosted += 1;
                        blocks.push(ContentBlock::ToolUse {
                            id: id.to_owned(),
                            name: host.unwrap_or_default().to_owned(),
                            input: block["input"].clone(),
                        });
                    }
                }
            }
            other => {
                return Err(refuse(format!(
                    "the model produced a {other:?} block this backend cannot carry"
                ))
                .into());
            }
        }
    }
    if !foreign.is_empty() {
        if hosted > 0 {
            return Err(Refused {
                error: refuse("a tool batch mixes calls of the host catalog with calls outside it"),
                mixed: foreign,
            });
        }
        let mut ids: Vec<&str> = foreign.iter().map(|call| call.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.len() != foreign.len()
            || stop_reason != Some("tool_use")
            || foreign.iter().any(|call| !call.input.is_object())
        {
            return Err(refuse(
                "a tool batch outside the host catalog is not of the shape this build continues",
            )
            .into());
        }
    }
    let (usage, usage_reported) = usage_of(usage);
    Ok(Step {
        response: ChatResponse {
            message: Message {
                role: Role::Assistant,
                content: blocks,
            },
            usage,
            usage_reported,
            finish_reason: finish_reason(stop_reason),
        },
        calls,
        foreign,
    })
}

fn finish_reason(stop_reason: Option<&str>) -> FinishReason {
    match stop_reason {
        Some("end_turn" | "stop_sequence") => FinishReason::Stop,
        Some("tool_use") => FinishReason::ToolUse,
        Some("max_tokens") => FinishReason::Length,
        Some("refusal") => FinishReason::ContentFilter,
        Some(other) => FinishReason::Other(other.to_owned()),
        None => FinishReason::Other("unknown".to_owned()),
    }
}

/// Anthropic counts uncached input, cache reads and cache writes separately: the
/// total is their sum, counted once, and reads/writes are subtotals of it.
pub(super) fn usage_of(usage: &Value) -> (Usage, bool) {
    let count = |key: &str| usage[key].as_u64();
    let reported = [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "output_tokens",
    ]
    .iter()
    .any(|key| count(key).is_some());
    let read = count("cache_read_input_tokens").unwrap_or(0);
    let write = count("cache_creation_input_tokens").unwrap_or(0);
    (
        Usage {
            input_tokens: count("input_tokens")
                .unwrap_or(0)
                .saturating_add(read)
                .saturating_add(write),
            output_tokens: count("output_tokens").unwrap_or(0),
            cache_read_tokens: read,
            cache_write_tokens: write,
            reasoning_tokens: None,
            context_tokens: None,
        },
        reported,
    )
}

/// Live deltas from a raw Anthropic stream event. Display only: the tool calls the
/// host runs come from the finished step.
pub(super) fn deltas(event: &Value) -> Vec<StreamEvent> {
    let index = event["index"].as_u64().unwrap_or(0) as usize;
    match event["type"].as_str() {
        Some("content_block_start") if event["content_block"]["type"] == "tool_use" => {
            let block = &event["content_block"];
            vec![StreamEvent::ToolCallDelta {
                index,
                id: block["id"].as_str().map(str::to_owned),
                name: block["name"]
                    .as_str()
                    .map(|name| name.strip_prefix(TOOL_PREFIX).unwrap_or(name).to_owned()),
                arguments_delta: String::new(),
            }]
        }
        Some("content_block_delta") => {
            let delta = &event["delta"];
            match delta["type"].as_str() {
                Some("text_delta") => vec![StreamEvent::TextDelta {
                    text: delta["text"].as_str().unwrap_or_default().to_owned(),
                }],
                Some("thinking_delta") => vec![StreamEvent::ReasoningDelta {
                    text: delta["thinking"].as_str().unwrap_or_default().to_owned(),
                }],
                Some("input_json_delta") => vec![StreamEvent::ToolCallDelta {
                    index,
                    id: None,
                    name: None,
                    arguments_delta: delta["partial_json"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                }],
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// The last plan-window report the CLI made, kept to explain a rejected turn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct WindowSeen {
    pub rejected: bool,
    pub resets_at: Option<f64>,
}

/// Maps a failed turn onto the error classes routing already understands. A 429
/// is recognised by the HTTP status the CLI saw, never by words in its message,
/// and a reset time the CLI did not report stays unknown.
pub(super) fn turn_error(
    status: Option<u16>,
    text: Option<&str>,
    window: Option<WindowSeen>,
    now: SystemTime,
) -> ProviderError {
    let text: String = text.unwrap_or("no message").chars().take(256).collect();
    match status {
        Some(429) => ProviderError::RateLimited {
            retry_after: window
                .filter(|window| window.rejected)
                .and_then(|window| window.resets_at)
                .and_then(|resets_at| {
                    let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
                    (resets_at > now).then(|| Duration::from_secs_f64(resets_at - now))
                }),
        },
        Some(status) => ProviderError::Http { status, body: text },
        None => refuse(format!("the turn failed: {text}")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    // Given: digests of the form `digest` produces and other texts
    // When: each is asked whether it is a catalog digest
    // Then: only 64 lowercase hexadecimal digits are
    #[test]
    fn only_a_sha256_lowercase_hex_digest_is_a_catalog_digest() {
        assert!(is_catalog_digest(&digest(&["tools"])));
        assert!(is_catalog_digest(&catalog_digest(&[])));
        for text in [
            "",
            "other",
            &"a".repeat(63),
            &"a".repeat(65),
            &"A".repeat(64),
            &"g".repeat(64),
        ] {
            assert!(!is_catalog_digest(text), "{text:?}");
        }
    }

    fn user(text: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    fn assistant_calling(ids: &[&str]) -> Message {
        Message {
            role: Role::Assistant,
            content: ids
                .iter()
                .map(|id| ContentBlock::ToolUse {
                    id: (*id).into(),
                    name: "read".into(),
                    input: json!({}),
                })
                .collect(),
        }
    }

    fn result(id: &str, is_error: bool) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: id.into(),
                content: vec![ToolResultContent::Text { text: "r".into() }],
                is_error,
            }],
        }
    }

    fn refs(messages: &[Message]) -> Vec<&Message> {
        messages.iter().collect()
    }

    fn shapes(messages: &[Message]) -> Vec<String> {
        messages.iter().map(shape).collect()
    }

    fn detail(error: ProviderError) -> String {
        error.to_string()
    }

    #[test]
    fn a_new_user_message_is_the_next_turn() {
        let history = [user("one"), assistant_calling(&[])];
        let all = [
            user("one"),
            assistant_calling(&[]),
            user("two"),
            user("three"),
        ];
        let plan = plan(&refs(&all), &shapes(&history), &[]).unwrap();
        assert_eq!(plan.input, turn(vec![text("two\n\nthree")]));
        assert_eq!(plan.consumed, shapes(&all[2..]));
    }

    #[test]
    fn results_answer_exactly_the_waiting_batch_in_host_order() {
        let history = [user("go"), assistant_calling(&["a", "b"])];
        let all = [
            user("go"),
            assistant_calling(&["a", "b"]),
            result("b", true),
            result("a", false),
        ];
        let pending = ["a".to_owned(), "b".to_owned()];
        let Input::Results { results, queued } = plan(&refs(&all), &shapes(&history), &pending)
            .unwrap()
            .input
        else {
            panic!("expected results")
        };
        let order: Vec<_> = results
            .iter()
            .map(|r| (r.call_id.as_str(), r.is_error))
            .collect();
        assert_eq!(order, [("b", true), ("a", false)]);
        assert_eq!(queued, None);
    }

    #[test]
    fn input_that_comes_with_the_results_is_kept_in_order_and_queued_not_dropped() {
        let history = [user("go"), assistant_calling(&["a"])];
        let pending = ["a".to_owned()];
        let all = [
            user("go"),
            assistant_calling(&["a"]),
            result("a", false),
            user("first follow-up"),
            user("second follow-up"),
        ];
        let plan = plan(&refs(&all), &shapes(&history), &pending).unwrap();
        let Input::Results { results, queued } = plan.input else {
            panic!("expected results")
        };
        assert_eq!(results.len(), 1);
        assert_eq!(
            queued,
            Some(queued_of(vec![text("first follow-up\n\nsecond follow-up")]))
        );
        assert_eq!(
            plan.consumed,
            shapes(&all[2..]),
            "all of it is consumed together"
        );
        let before = [
            user("go"),
            assistant_calling(&["a"]),
            user("too early"),
            result("a", false),
        ];
        assert!(detail(plan_of(&before, &history, &pending)).contains("order"));
    }

    fn queued_of(content: Vec<ToolContent>) -> Queued {
        let sent = protocol::summarize(&content).unwrap();
        Queued { content, sent }
    }

    fn queued_by(all: &[Message], history: &[Message], pending: &[String]) -> Queued {
        let Input::Results { queued, .. } =
            plan(&refs(all), &shapes(history), pending).unwrap().input
        else {
            panic!("expected results")
        };
        queued.expect("input came with the results")
    }

    #[test]
    fn images_that_come_with_the_results_are_queued_in_the_users_order() {
        let history = [user("go"), assistant_calling(&["a"])];
        let pending = ["a".to_owned()];
        let tail = |follow_up: Vec<Message>| {
            let mut all = vec![user("go"), assistant_calling(&["a"]), result("a", false)];
            all.extend(follow_up);
            all
        };
        // The same blocks, joined and split by the rule a turn follows.
        let ordered = tail(vec![
            with_blocks(vec![words("a"), words("b"), png()]),
            with_blocks(vec![png(), words("c")]),
            with_blocks(vec![words("d")]),
        ]);
        let queued = queued_by(&ordered, &history, &pending);
        assert_eq!(
            queued.content,
            vec![
                text("a\n\nb"),
                picture(PNG, "image/png"),
                picture(PNG, "image/png"),
                text("c\n\nd"),
            ]
        );
        assert_eq!(queued.sent, protocol::summarize(&queued.content).unwrap());
        assert_eq!(
            queued.sent[1].bytes, 70,
            "what the host hands over, decoded"
        );
        // An image alone is input; the whole tail is consumed with the results.
        let alone = tail(vec![with_blocks(vec![png()])]);
        assert_eq!(
            queued_by(&alone, &history, &pending).content,
            vec![picture(PNG, "image/png")]
        );
        let planned = plan(&refs(&alone), &shapes(&history), &pending).unwrap();
        assert_eq!(planned.consumed, shapes(&alone[2..]));
        // Input before a result still cannot keep its order.
        let early = [
            user("go"),
            assistant_calling(&["a"]),
            with_blocks(vec![png()]),
            result("a", false),
        ];
        assert!(detail(plan_of(&early, &history, &pending)).contains("order"));
    }

    #[test]
    fn an_image_that_cannot_be_queued_is_refused_before_a_result_is_released() {
        let history = [user("go"), assistant_calling(&["a"])];
        let pending = ["a".to_owned()];
        let refused = |block: ContentBlock| {
            let all = [
                user("go"),
                assistant_calling(&["a"]),
                result("a", false),
                with_blocks(vec![words("x"), block]),
            ];
            detail(plan_of(&all, &history, &pending))
        };
        let image = |media_type: &str, data: &str| ContentBlock::Image {
            media_type: media_type.into(),
            data: data.into(),
        };
        assert!(refused(image("image/png", "not base64!")).contains("not valid base64"));
        assert!(refused(image("image/png", "")).contains("needs data and a MIME type"));
        assert!(refused(image("", PNG)).contains("needs data and a MIME type"));
        let not_an_image = "dGhpcyBpcyBub3QgYW4gaW1hZ2U="; // valid base64 of text
        assert!(
            refused(image("image/png", not_an_image)).contains("is not a valid image/png image")
        );
        assert!(refused(image(" ", PNG)).contains("which is not one of"));
        assert!(refused(image("image/jpeg", PNG)).contains("is not a valid image/jpeg image"));
        let blank = [
            user("go"),
            assistant_calling(&["a"]),
            result("a", false),
            user(" \n"),
        ];
        assert!(detail(plan_of(&blank, &history, &pending)).contains("empty"));
    }

    fn plan_of(all: &[Message], history: &[Message], pending: &[String]) -> ProviderError {
        plan(&refs(all), &shapes(history), pending).unwrap_err()
    }

    #[test]
    fn a_batch_must_be_answered_whole_once_and_alone() {
        let history = [user("go"), assistant_calling(&["a", "b"])];
        let pending = ["a".to_owned(), "b".to_owned()];
        let check = |tail: Vec<Message>| {
            let mut all = vec![user("go"), assistant_calling(&["a", "b"])];
            all.extend(tail);
            detail(plan(&refs(&all), &shapes(&history), &pending).unwrap_err())
        };
        assert!(check(vec![result("a", false)]).contains("b has no result"));
        assert!(
            check(vec![
                result("a", false),
                result("a", false),
                result("b", false)
            ])
            .contains("twice")
        );
        assert!(check(vec![result("a", false), result("zzz", false)]).contains("zzz"));
    }

    #[test]
    fn a_rewritten_or_shrunken_history_is_refused_not_reseeded() {
        let history = [user("one"), assistant_calling(&[]), user("two")];
        let rewritten = [user("a summary"), user("two"), user("three")];
        assert!(
            detail(plan(&refs(&rewritten), &shapes(&history), &[]).unwrap_err())
                .contains("no longer matches")
        );
        let shorter = [user("one")];
        assert!(
            detail(plan(&refs(&shorter), &shapes(&history), &[]).unwrap_err())
                .contains("rewrote it")
        );
        assert!(
            detail(plan(&refs(&history), &shapes(&history), &[]).unwrap_err())
                .contains("no new input")
        );
    }

    /// A 1x1 PNG.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    fn text(text: &str) -> ToolContent {
        ToolContent::Text { text: text.into() }
    }

    fn picture(data: &str, mime: &str) -> ToolContent {
        ToolContent::Image {
            data: data.into(),
            mime_type: mime.into(),
        }
    }

    fn turn(content: Vec<ToolContent>) -> Input {
        let sent = protocol::summarize(&content).unwrap();
        Input::Turn { content, sent }
    }

    fn with_blocks(content: Vec<ContentBlock>) -> Message {
        Message {
            role: Role::User,
            content,
        }
    }

    fn png() -> ContentBlock {
        ContentBlock::Image {
            media_type: "image/png".into(),
            data: PNG.into(),
        }
    }

    fn words(text: &str) -> ContentBlock {
        ContentBlock::Text { text: text.into() }
    }

    #[test]
    fn a_turn_of_text_and_images_keeps_every_block_in_the_users_order() {
        let alone = [with_blocks(vec![png()])];
        assert_eq!(
            plan(&refs(&alone), &[], &[]).unwrap().input,
            turn(vec![picture(PNG, "image/png")]),
            "an image alone is a turn"
        );
        let ordered = [with_blocks(vec![words("left"), png(), words("right")])];
        assert_eq!(
            plan(&refs(&ordered), &[], &[]).unwrap().input,
            turn(vec![text("left"), picture(PNG, "image/png"), text("right")])
        );
        let two_images = [with_blocks(vec![png(), png(), words("after")])];
        let Input::Turn { content, sent } = plan(&refs(&two_images), &[], &[]).unwrap().input
        else {
            panic!("expected a turn")
        };
        assert_eq!(content.len(), 3, "images are never merged");
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0], sent[1]);
        assert_eq!(sent[0].kind, "image");
        assert_eq!(sent[0].mime_type.as_deref(), Some("image/png"));
        assert_eq!(sent[0].bytes, 70);
        assert_eq!(sent[2].bytes, "after".len());
    }

    #[test]
    fn text_next_to_a_message_boundary_joins_as_it_always_did_and_an_image_splits_it() {
        let all = [
            with_blocks(vec![words("a"), words("b")]),
            with_blocks(vec![png(), words("c")]),
            with_blocks(vec![words("d")]),
        ];
        assert_eq!(
            plan(&refs(&all), &[], &[]).unwrap().input,
            turn(vec![
                text("a\n\nb"),
                picture(PNG, "image/png"),
                text("c\n\nd")
            ])
        );
    }

    #[test]
    fn whitespace_between_images_carries_nothing_and_is_not_a_block() {
        let all = [with_blocks(vec![png(), words("  \n"), png()])];
        let Input::Turn { content, .. } = plan(&refs(&all), &[], &[]).unwrap().input else {
            panic!("expected a turn")
        };
        assert_eq!(content.len(), 2);
        let blank = [with_blocks(vec![words(" \n")])];
        assert!(detail(plan(&refs(&blank), &[], &[]).unwrap_err()).contains("empty"));
    }

    #[test]
    fn an_image_that_cannot_be_carried_is_refused_before_anything_starts() {
        let refused = |block: ContentBlock| {
            detail(plan(&refs(&[with_blocks(vec![words("x"), block])]), &[], &[]).unwrap_err())
        };
        let not_base64 = ContentBlock::Image {
            media_type: "image/png".into(),
            data: "not base64!".into(),
        };
        assert!(refused(not_base64).contains("not valid base64"));
        let no_data = ContentBlock::Image {
            media_type: "image/png".into(),
            data: String::new(),
        };
        assert!(refused(no_data).contains("needs data and a MIME type"));
        let no_mime = ContentBlock::Image {
            media_type: String::new(),
            data: PNG.into(),
        };
        assert!(refused(no_mime).contains("needs data and a MIME type"));
        let text_as_image = ContentBlock::Image {
            media_type: "image/png".into(),
            data: "dGhpcyBpcyBub3QgYW4gaW1hZ2U=".into(),
        };
        assert!(refused(text_as_image).contains("is not a valid image/png image"));
        let blank_mime = ContentBlock::Image {
            media_type: "  ".into(),
            data: PNG.into(),
        };
        assert!(refused(blank_mime).contains("which is not one of"));
        let too_many: Vec<ContentBlock> = std::iter::repeat_with(png)
            .take(protocol::MAX_RESULT_BLOCKS + 1)
            .collect();
        assert!(
            detail(plan(&refs(&[with_blocks(too_many)]), &[], &[]).unwrap_err())
                .contains("exceeds the bridge limits")
        );
    }

    #[test]
    fn an_assistant_prose_edit_does_not_diverge_but_a_call_id_change_does() {
        let mut held = assistant_calling(&["a"]);
        held.content.insert(
            0,
            ContentBlock::Text {
                text: "I will read".into(),
            },
        );
        let history = [user("go"), held];
        let mut stored = assistant_calling(&["a"]);
        stored.content.insert(
            0,
            ContentBlock::Text {
                text: "edited".into(),
            },
        );
        let all = [user("go"), stored, result("a", false)];
        assert!(plan(&refs(&all), &shapes(&history), &["a".to_owned()]).is_ok());
        let other = [user("go"), assistant_calling(&["b"]), result("b", false)];
        assert!(plan(&refs(&other), &shapes(&history), &["a".to_owned()]).is_err());
    }

    #[test]
    fn tool_content_keeps_images_and_never_goes_empty() {
        let mapped = tool_content(&[
            ToolResultContent::Text { text: "t".into() },
            ToolResultContent::Image {
                media_type: "image/png".into(),
                data: "AAAA".into(),
                source: Some("/p".into()),
            },
        ]);
        assert_eq!(
            mapped,
            [
                ToolContent::Text { text: "t".into() },
                ToolContent::Image {
                    data: "AAAA".into(),
                    mime_type: "image/png".into()
                }
            ]
        );
        assert_eq!(tool_content(&[]).len(), 1);
    }

    #[test]
    fn a_finished_step_becomes_one_response_with_total_input_counted_once() {
        let content = [
            json!({"type":"thinking","thinking":"hmm","signature":"s"}),
            json!({"type":"redacted_thinking","data":"x"}),
            json!({"type":"text","text":"on it"}),
            json!({"type":"tool_use","id":"toolu_1","name":"mcp__evorch__read","input":{"path":"a"}}),
        ];
        let usage = json!({"input_tokens":20,"cache_read_input_tokens":100,"cache_creation_input_tokens":5,"output_tokens":9});
        let step = step_from_completed(&content, Some("tool_use"), &usage).unwrap();
        assert_eq!(step.calls, ["toolu_1"]);
        assert_eq!(step.response.finish_reason, FinishReason::ToolUse);
        assert_eq!(
            step.response.usage,
            Usage {
                input_tokens: 125,
                output_tokens: 9,
                cache_read_tokens: 100,
                cache_write_tokens: 5,
                reasoning_tokens: None,
                context_tokens: None,
            }
        );
        assert!(step.response.usage_reported);
        assert_eq!(
            step.response.message.content,
            [
                ContentBlock::Reasoning {
                    text: "hmm".into(),
                    replay: None,
                },
                ContentBlock::Text {
                    text: "on it".into()
                },
                ContentBlock::ToolUse {
                    id: "toolu_1".into(),
                    name: "read".into(),
                    input: json!({"path":"a"})
                },
            ]
        );
    }

    #[test]
    fn a_call_outside_the_host_namespace_or_an_unknown_block_is_refused() {
        let outside = [json!({"type":"tool_use","id":"t","name":"Bash","input":{}})];
        assert!(step_from_completed(&outside, Some("tool_use"), &json!({})).is_err());
        let server = [json!({"type":"server_tool_use","id":"t","name":"web_search","input":{}})];
        assert!(step_from_completed(&server, Some("end_turn"), &json!({})).is_err());
        let missing = step_from_completed(&[], Some("end_turn"), &json!({})).unwrap();
        assert!(
            !missing.response.usage_reported,
            "an absent usage is not a measured zero"
        );
    }

    #[test]
    fn stream_events_map_to_live_deltas_with_the_host_tool_name() {
        let start = json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"mcp__evorch__read","input":{}}});
        assert_eq!(
            deltas(&start),
            [StreamEvent::ToolCallDelta {
                index: 1,
                id: Some("toolu_1".into()),
                name: Some("read".into()),
                arguments_delta: String::new()
            }]
        );
        let text = json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}});
        assert_eq!(
            deltas(&text),
            [StreamEvent::TextDelta { text: "hi".into() }]
        );
        let json_part = json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"p"}});
        assert!(matches!(
            &deltas(&json_part)[0],
            StreamEvent::ToolCallDelta {
                index: 1,
                id: None,
                ..
            }
        ));
        assert!(deltas(&json!({"type":"message_stop"})).is_empty());
    }

    #[test]
    fn a_429_is_recognised_by_status_and_a_reset_time_stays_unknown_without_a_report() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let rejected = WindowSeen {
            rejected: true,
            resets_at: Some(1_060.0),
        };
        assert_eq!(
            turn_error(Some(429), Some("limit"), Some(rejected), now),
            ProviderError::RateLimited {
                retry_after: Some(Duration::from_secs(60))
            }
        );
        let warning = WindowSeen {
            rejected: false,
            resets_at: Some(1_060.0),
        };
        for window in [None, Some(warning)] {
            assert_eq!(
                turn_error(Some(429), None, window, now),
                ProviderError::RateLimited { retry_after: None }
            );
        }
        // Words in the message are not a status.
        assert!(matches!(
            turn_error(None, Some("429 rate limit reached"), Some(rejected), now),
            ProviderError::Request(_)
        ));
        assert!(matches!(
            turn_error(Some(401), Some("login"), None, now),
            ProviderError::Http { status: 401, .. }
        ));
    }

    #[test]
    fn a_video_in_a_waiting_batch_reaches_the_session_as_a_note() {
        let history = [user("go"), assistant_calling(&["a"])];
        let pending = ["a".to_owned()];
        let all = [
            user("go"),
            assistant_calling(&["a"]),
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "a".into(),
                    content: vec![
                        ToolResultContent::Text {
                            text: "Video clip.mp4".into(),
                        },
                        ToolResultContent::Video {
                            video_id: "v1".into(),
                            media_type: "video/mp4".into(),
                            source: Some("/w/clip.mp4".into()),
                        },
                    ],
                    is_error: false,
                }],
            },
        ];
        let Input::Results { results, queued } = plan(&refs(&all), &shapes(&history), &pending)
            .unwrap()
            .input
        else {
            panic!("expected results")
        };
        assert_eq!(queued, None);
        assert_eq!(
            results[0].content,
            vec![
                text("Video clip.mp4"),
                text("[video video/mp4: /w/clip.mp4]"),
            ]
        );
        assert!(!results[0].is_error);
    }

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: String::new(),
            description_overridden: false,
            codex_nullable_closed_v1: false,
            input_schema: json!({"type": "object"}),
        }
    }

    fn call(id: &str, name: &str, input: Value) -> Value {
        json!({"type": "tool_use", "id": id, "name": name, "input": input})
    }

    fn run_step_of(content: &[Value], stop_reason: Option<&str>) -> Result<Step, ProviderError> {
        step_of_run(content, stop_reason, &json!({}), &[spec("read")])
            .map_err(|refused| refused.error)
    }

    // Given: a batch whose calls are all outside the host catalog
    // When: the step is built
    // Then: it is carried under the reserved name with the model's names and inputs, and
    // the calls it names are the batch the CLI rejects.
    #[test]
    fn a_batch_entirely_outside_the_catalog_is_carried_under_the_reserved_name() {
        let step = run_step_of(
            &[
                call("a", "Bash", json!({"command": "ls"})),
                call("b", "mcp__evorch__Nope", json!({})),
                call("c", "read", json!({})),
            ],
            Some("tool_use"),
        )
        .unwrap();
        assert_eq!(step.calls, ["a", "b", "c"]);
        assert_eq!(
            step.foreign
                .iter()
                .map(|call| (call.id.as_str(), call.name.as_str()))
                .collect::<Vec<_>>(),
            [("a", "Bash"), ("b", "mcp__evorch__Nope"), ("c", "read")]
        );
        assert!(step.response.message.content.iter().all(|block| matches!(
            block,
            ContentBlock::ToolUse { name, .. } if name == crate::SDK_UNAVAILABLE_TOOL
        )));
    }

    // Given: batches that are not of the one shape this build holds
    // When: the step is built
    // Then: each is refused with its own text, as before (a mixed batch, a repeated ID, an input
    // that is not an object, a batch that did not end in a tool use).
    #[test]
    fn a_batch_of_another_shape_is_refused_as_before() {
        let refused = |content: &[Value], stop: Option<&str>| {
            detail(run_step_of(content, stop).expect_err("refused"))
        };
        assert!(
            refused(
                &[
                    call("a", "Bash", json!({})),
                    call("b", "mcp__evorch__read", json!({}))
                ],
                Some("tool_use")
            )
            .contains("mixes calls of the host catalog with calls outside it")
        );
        let shape = "not of the shape this build continues";
        assert!(
            refused(
                &[call("a", "Bash", json!({})), call("a", "Task", json!({}))],
                Some("tool_use")
            )
            .contains(shape)
        );
        assert!(refused(&[call("a", "Bash", json!("ls"))], Some("tool_use")).contains(shape));
        assert!(refused(&[call("a", "Bash", json!({}))], Some("end_turn")).contains(shape));
    }
}
