use serde_json::{Value, json};

use super::*;
use crate::message::{ChatRequest, ContentBlock, Message};

const FIXTURE: &str = include_str!("../../../tests/fixtures/video_mixed_history.json");

fn history() -> Vec<Message> {
    let mut all: Value = serde_json::from_str(FIXTURE).unwrap();
    serde_json::from_value(all["A"].take()).unwrap()
}

fn request(messages: Vec<Message>) -> ChatRequest {
    let mut request: ChatRequest =
        serde_json::from_value(json!({"model":"m","messages":[]})).unwrap();
    request.messages = messages;
    request
}

/// Every wire a history without the declaration can reach through a whole-history converter.
fn wires(request: &ChatRequest) -> Vec<(&'static str, Value)> {
    vec![
        (
            "anthropic",
            serde_json::to_value(crate::wire::anthropic::to_wire_request(request, false)).unwrap(),
        ),
        (
            "openai chat",
            serde_json::to_value(crate::wire::openai::to_wire_request(request, false)).unwrap(),
        ),
        (
            "codex dialect",
            serde_json::to_value(crate::wire::codex::to_wire_request(request)).unwrap(),
        ),
    ]
}

fn walk<'a>(value: &'a Value, visit: &mut impl FnMut(&'a Value)) {
    visit(value);
    match value {
        Value::Array(items) => items.iter().for_each(|item| walk(item, visit)),
        Value::Object(fields) => fields.values().for_each(|item| walk(item, visit)),
        _ => {}
    }
}

#[test]
fn reserved_names_are_ordinary_names_to_every_converter() {
    let messages = history();
    let plain: Vec<Message> = messages
        .iter()
        .map(|message| Message {
            role: message.role,
            content: message
                .content
                .iter()
                .map(|block| match block {
                    ContentBlock::ToolUse { id, name, input } if is_reserved_name(name) => {
                        ContentBlock::ToolUse {
                            id: id.clone(),
                            name: "plain_tool".into(),
                            input: input.clone(),
                        }
                    }
                    other => other.clone(),
                })
                .collect(),
        })
        .collect();
    let reserved = wires(&request(messages));
    let plain = wires(&request(plain));
    for ((label, reserved), (_, plain)) in reserved.iter().zip(&plain) {
        let renamed = reserved
            .to_string()
            .replace(METADATA_CALL, "plain_tool")
            .replace(READ_CALL, "plain_tool");
        assert_eq!(renamed, plain.to_string(), "{label}");
        assert!(!renamed.contains("input_video_reference"), "{label}");
    }
}

#[test]
fn the_text_projection_leaves_no_executable_video_item_in_any_converter() {
    let mut messages = history();
    messages.extend([
        serde_json::from_value::<Message>(json!({"role":"assistant","content":[
            {"type":"tool_use","id":"call_png2","name":"read","input":{"path":"d.png"}}]}))
        .unwrap(),
        serde_json::from_value::<Message>(json!({"role":"user","content":[
            {"type":"tool_result","tool_call_id":"call_png2","is_error":false,"content":[
                {"type":"image","media_type":"image/png","data":"DDDD"}]}]}))
        .unwrap(),
    ]);
    let projected = textualize_batches(&messages, &[], TextProjectionUse::UnsupportedFork).unwrap();

    let uses: Vec<&str> = projected
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    for block in projected.iter().flat_map(|message| &message.content) {
        if let ContentBlock::ToolResult { tool_call_id, .. } = block {
            assert!(uses.contains(&tool_call_id.as_str()), "{tool_call_id}");
        }
        if let ContentBlock::ToolUse { name, .. } = block {
            assert!(!is_reserved_name(name));
        }
        if let ContentBlock::Text { text } = block {
            assert!(!text.contains("data:"));
            let run = text
                .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')))
                .map(str::len)
                .max()
                .unwrap_or(0);
            assert!(run < 256, "a long base64 run in a note");
        }
    }
    let images = |messages: &[Message]| {
        messages
            .iter()
            .flat_map(|message| &message.content)
            .map(|block| match block {
                ContentBlock::ToolResult { content, .. } => content
                    .iter()
                    .filter(|part| matches!(part, ToolResultContent::Image { .. }))
                    .count(),
                _ => 0,
            })
            .sum::<usize>()
    };
    assert_eq!(images(&messages), 5);
    assert_eq!(
        images(&projected),
        1,
        "only the batch without video keeps its image"
    );

    for (label, wire) in wires(&request(projected)) {
        let mut data_strings = Vec::new();
        walk(&wire, &mut |value| {
            if let Value::Object(fields) = value {
                let name = fields.get("name").and_then(Value::as_str);
                assert!(!name.is_some_and(is_reserved_name), "{label}: {value}");
                let kind = fields
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                assert!(
                    !kind.starts_with("video_") && kind != "input_video_reference",
                    "{label}: {value}"
                );
            }
            if let Value::String(text) = value
                && text.contains("data:")
            {
                data_strings.push(text.clone());
            }
        });
        let text = wire.to_string();
        for data in ["iVBORw0KGgo=", "/9j/AAAA", "/9j/BBBB", "/9j/CCCC"] {
            assert!(!text.contains(data), "{label}: {data}");
        }
        assert!(
            data_strings.len() <= 1 && data_strings.iter().all(|s| s.starts_with("data:image/png")),
            "{label}: {data_strings:?}"
        );
        if label != "anthropic" {
            assert_eq!(
                data_strings.len(),
                1,
                "{label}: the kept image is sent once"
            );
        }
        assert!(text.contains("DDDD"), "{label}");
    }
}
