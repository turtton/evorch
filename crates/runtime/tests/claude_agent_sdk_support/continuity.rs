//! What the host owns of a request to the `agent-sdk` backend, asserted independently of
//! the SDK's own wire encoding and of usage: the instructions, the ordered tool catalog
//! with its schemas and descriptions, and the conversation as a prefix. Shared by the cache
//! suite and the restart suite, so a resume or restart is held to the same oracle as a
//! normal turn.
use super::mock::Recorded;
use serde_json::{Value, json};

/// The instructions the host gave the run (the test catalog's baseline and family text).
pub const HOST_INSTRUCTIONS: &str =
    "You are the worker of the SDK backend E2E.\n\nUse tools and preserve context";

pub const REMINDER_OPEN: &str = concat!("<", "system-reminder", ">");
pub const REMINDER_CLOSE: &str = concat!("</", "system-reminder", ">");
/// How Claude Code introduces a message the user sent while a turn was running, and how
/// it closes it (`--replay-user-messages` surfaces it next to the tool result).
pub const USER_INPUT_HEAD: &str = "The user sent a new message while you were working:\n";
pub const USER_INPUT_TAIL: &str = "\n\nThis is how Claude Code surfaces messages the user sends mid-turn — within the running turn, often alongside the next tool result, rather than as a separate conversation turn. Address the message above as you continue this turn.";

/// Texts the SDK (Claude Code) wraps around the host's own content.
pub fn sdk_owned(block: &Value) -> bool {
    block["type"] == "text"
        && block["text"]
            .as_str()
            .is_some_and(|text| text.trim_start().starts_with(REMINDER_OPEN))
}

/// The host's own input inside Claude Code's frame for a message the user sent while the
/// turn ran: only the frame is the SDK's, the text between its head and tail is the
/// host's, byte for byte.
pub fn framed_user_input(block: &Value) -> Option<String> {
    let text = block["text"].as_str()?.trim();
    let inner = text
        .strip_prefix(REMINDER_OPEN)?
        .strip_suffix(REMINDER_CLOSE)?
        .trim_matches('\n');
    Some(
        inner
            .strip_prefix(USER_INPUT_HEAD)?
            .strip_suffix(USER_INPUT_TAIL)?
            .to_owned(),
    )
}

/// What the host owns of one block: itself, the input inside the user-input frame (as a
/// block of its own kind, so it is told apart from tool output), or nothing.
pub fn host_block(block: &Value) -> Option<Value> {
    if !sdk_owned(block) {
        return Some(block.clone());
    }
    framed_user_input(block)
        .map(|input| json!({"type": "text", "text": input, "surfaced_as": "user_input"}))
}

/// The host-owned content of a message: its role and its blocks without the SDK's own
/// reminders and without `cache_control` placement.
pub fn host_blocks(message: &Value) -> Value {
    let blocks = match &message["content"] {
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        Value::Array(blocks) => blocks.clone(),
        _ => Vec::new(),
    };
    let mut blocks: Vec<Value> = blocks.iter().filter_map(host_block).collect();
    for block in &mut blocks {
        if let Some(Value::Array(inner)) = block.get_mut("content") {
            *inner = inner.iter().filter_map(host_block).collect();
        }
    }
    let mut value = Value::Array(blocks);
    strip_cache_control(&mut value);
    json!({"role": message["role"], "content": value})
}

/// Every text the SDK's reminders carry that is not the host's user-input frame.
pub fn dropped_texts(request: &Recorded) -> Vec<String> {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if sdk_owned(value) && framed_user_input(value).is_none() {
                    out.extend(map["text"].as_str().map(str::to_owned));
                }
                map.values().for_each(|inner| walk(inner, out));
            }
            Value::Array(items) => items.iter().for_each(|inner| walk(inner, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(&request.body["messages"], &mut out);
    out
}

/// Strings that only the host can have written into a conversation of these tests: none
/// of them may sit in a reminder the comparison leaves out.
pub const HOST_STRINGS: &[&str] = &[
    "first follow-up",
    "second follow-up",
    "third normal turn",
    "after the restart",
    "the next normal turn",
    "second question",
    "contents of a.txt",
    "call-tool",
];

pub fn strip_cache_control(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("cache_control");
            map.values_mut().for_each(strip_cache_control);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_cache_control),
        _ => {}
    }
}

pub fn host_messages(request: &Recorded) -> Vec<Value> {
    request.body["messages"]
        .as_array()
        .map(|messages| messages.iter().map(host_blocks).collect())
        .unwrap_or_default()
}

pub fn instruction_blocks(request: &Recorded) -> Vec<String> {
    request.body["system"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .filter(|text| text.contains("You are the worker of the SDK backend E2E."))
        .map(str::to_owned)
        .collect()
}

pub fn catalog(request: &Recorded) -> Vec<Value> {
    request.body["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Why `next` does not keep what the host owns of `previous`, if it does not: the
/// instructions, the ordered tool catalog with its schemas, and every earlier message
/// (user text, assistant calls, tool results with call IDs) as a prefix.
pub fn host_continuity_broken(previous: &Recorded, next: &Recorded) -> Option<String> {
    host_continuity_broken_with(previous, next, &[HOST_INSTRUCTIONS.to_owned()])
}

/// The same comparison for a run whose host instructions are `instructions` (the host's own
/// system text, not the fixture default): carried exactly once, unchanged, in each request.
pub fn host_continuity_broken_with(
    previous: &Recorded,
    next: &Recorded,
    instructions: &[String],
) -> Option<String> {
    for request in [previous, next] {
        for text in dropped_texts(request) {
            if let Some(host) = HOST_STRINGS.iter().find(|host| text.contains(**host)) {
                return Some(format!(
                    "host content {host:?} sits in a reminder the comparison drops"
                ));
            }
        }
    }
    if instruction_blocks(previous) != instructions || instruction_blocks(next) != instructions {
        return Some("the host's instructions are not carried exactly once, unchanged".into());
    }
    if catalog(previous) != catalog(next) {
        return Some("the tool catalog (schemas, descriptions or order) changed".into());
    }
    let (before, after) = (host_messages(previous), host_messages(next));
    if after.len() <= before.len() || after[..before.len()] != before[..] {
        return Some("an earlier message is not the same prefix of the next request".into());
    }
    None
}

pub fn message_ids(request: &Recorded) -> Vec<(String, String)> {
    host_messages(request)
        .iter()
        .flat_map(|message| {
            let role = message["role"].as_str().unwrap().to_owned();
            message["content"]
                .as_array()
                .unwrap()
                .iter()
                .map(|block| {
                    let id = block["tool_use_id"]
                        .as_str()
                        .or_else(|| block["id"].as_str())
                        .unwrap_or_default()
                        .to_owned();
                    (format!("{role}:{}", block["type"].as_str().unwrap()), id)
                })
                .collect::<Vec<_>>()
        })
        .collect()
}
