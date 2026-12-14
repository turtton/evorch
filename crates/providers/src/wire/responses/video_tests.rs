use serde_json::{Value, json};

use super::{
    ResponsesDialect, ResponsesRequestOptions, check_video, to_wire_request,
    to_wire_request_with_scope,
};
use crate::message::video::{self, TextProjectionUse};
use crate::message::{ChatRequest, ContentBlock, Message, ToolChoice, ToolResultContent, ToolSpec};

const FIXTURE: &str = include_str!("../../../tests/fixtures/video_mixed_history.json");

fn history(name: &str) -> Vec<Message> {
    let mut all: Value = serde_json::from_str(FIXTURE).unwrap();
    serde_json::from_value(all[name].take()).unwrap()
}

fn function(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: format!("{name} tool"),
        description_overridden: false,
        codex_nullable_closed_v1: false,
        input_schema: json!({"type":"object"}),
    }
}

fn chat(messages: Vec<Message>, tools: Vec<ToolSpec>) -> ChatRequest {
    let mut request: ChatRequest =
        serde_json::from_value(json!({"model":"gpt-6.3-astra","messages":[]})).unwrap();
    request.messages = messages;
    request.tools = tools;
    request
}

fn declared(messages: Vec<Message>) -> ChatRequest {
    chat(
        messages,
        vec![function("zeta"), video::declaration(), function("alpha")],
    )
}

fn options(dialect: ResponsesDialect) -> ResponsesRequestOptions {
    ResponsesRequestOptions {
        dialect,
        prompt_cache_key: Some("run".into()),
        codex_model: None,
    }
}

fn wire(request: &ChatRequest) -> Value {
    serde_json::to_value(to_wire_request(request, &options(ResponsesDialect::OpenAi))).unwrap()
}

fn scope(request: &ChatRequest, dialect: ResponsesDialect) -> crate::ResolvedResponsesScope {
    crate::ResolvedResponsesScope::resolve(
        request,
        dialect,
        Some("work"),
        "https://example.test/v1/responses",
        crate::ResponsesAccount::Unavailable,
    )
}

fn scoped(request: &ChatRequest) -> Result<Value, crate::ProviderError> {
    let scope = scope(request, ResponsesDialect::OpenAi);
    to_wire_request_with_scope(request, &options(ResponsesDialect::OpenAi), &scope)
        .map(|wire| serde_json::to_value(wire).unwrap())
}

fn item_types(wire: &Value) -> Vec<String> {
    wire["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap_or("untyped").to_owned())
        .collect()
}

#[test]
fn the_declaration_closes_the_tool_list_and_tool_choice_stays_the_callers() {
    let base = declared(history("A"));
    let value = wire(&base);
    let tools = value["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3);
    assert_eq!(tools[0]["name"], "alpha");
    assert_eq!(tools[1]["name"], "zeta");
    assert_eq!(tools[2], json!({"type":"video_read","execution":"client"}));
    assert_eq!(value["tool_choice"], "auto");
    assert_eq!(value["parallel_tool_calls"], true);

    let mut forbidden = base.clone();
    forbidden.tool_choice = Some(ToolChoice::None);
    let mut none = wire(&forbidden);
    assert_eq!(none["tool_choice"], "none");
    none.as_object_mut().unwrap().remove("tool_choice");
    let mut auto = value;
    auto.as_object_mut().unwrap().remove("tool_choice");
    assert_eq!(
        none, auto,
        "forbidding tools keeps the declaration in the prefix"
    );

    let only = chat(vec![], vec![video::declaration()]);
    let value = wire(&only);
    assert_eq!(
        value["tools"],
        json!([{"type":"video_read","execution":"client"}])
    );
    assert_eq!(value["tool_choice"], "auto");
}

#[test]
fn codex_refuses_a_declared_request_with_a_scope() {
    let request = declared(vec![]);
    let scope = scope(&request, ResponsesDialect::Codex);
    let error = to_wire_request_with_scope(&request, &options(ResponsesDialect::Codex), &scope)
        .unwrap_err();
    assert_eq!(
        error,
        crate::ProviderError::Request("video_read: declaration_unsupported".into())
    );
    assert!(check_video(&declared(vec![]), ResponsesDialect::Codex).is_err());
}

fn result_output(content: Vec<ToolResultContent>, is_error: bool, kind: &str) -> Value {
    let (name, item) = if kind == "metadata" {
        (
            video::METADATA_CALL,
            json!({"type":"video_metadata_call","id":"i","call_id":"c","execution":"client","video_id":"v"}),
        )
    } else {
        (
            video::READ_CALL,
            json!({"type":"video_read_call","id":"i","call_id":"c","execution":"client","video_id":"v",
                "start_seconds":0,"modalities":["frames"]}),
        )
    };
    let messages = vec![
        Message {
            role: crate::message::Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "c".into(),
                name: name.into(),
                input: item,
            }],
        },
        Message {
            role: crate::message::Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "c".into(),
                content,
                is_error,
            }],
        },
    ];
    let value = scoped(&declared(messages)).unwrap();
    value["input"][1].clone()
}

fn text(text: &str) -> ToolResultContent {
    ToolResultContent::Text { text: text.into() }
}

fn image(media_type: &str, data: &str) -> ToolResultContent {
    ToolResultContent::Image {
        media_type: media_type.into(),
        data: data.into(),
        source: None,
    }
}

const FRAMES2: &str = r#"{"frames":[{"timestamp_seconds":0.0},{"timestamp_seconds":0.5}]}"#;

#[test]
fn successful_results_carry_structured_output() {
    let metadata = result_output(
        vec![text(
            r#"{"duration_seconds":2.0,"width":320,"height":180,"source_fps":2.0,"has_audio":false}"#,
        )],
        false,
        "metadata",
    );
    assert_eq!(
        metadata,
        json!({"type":"video_metadata_call_output","call_id":"c","execution":"client",
            "output":{"duration_seconds":2.0,"width":320,"height":180,"source_fps":2.0,"has_audio":false}})
    );
    let frames = result_output(
        vec![
            text(FRAMES2),
            image("image/jpeg", "AAAA"),
            image("image/png", "BBBB"),
        ],
        false,
        "read",
    );
    assert_eq!(
        frames,
        json!({"type":"video_read_call_output","call_id":"c","execution":"client","status":"completed",
            "output":{"frames":[
                {"timestamp_seconds":0.0,"image_url":"data:image/jpeg;base64,AAAA"},
                {"timestamp_seconds":0.5,"image_url":"data:image/png;base64,BBBB"}]}})
    );
}

#[test]
fn anything_else_falls_back_to_a_string_output_without_data() {
    let cases: Vec<(&str, Vec<ToolResultContent>, bool)> = vec![
        ("is_error text", vec![text("no such video")], true),
        (
            "is_error with frames",
            vec![
                text(FRAMES2),
                image("image/jpeg", "AAAA"),
                image("image/jpeg", "BBBB"),
            ],
            true,
        ),
        (
            "notice",
            vec![
                text(FRAMES2),
                text("note"),
                image("image/jpeg", "AAAA"),
                image("image/jpeg", "BBBB"),
            ],
            false,
        ),
        (
            "count",
            vec![text(FRAMES2), image("image/jpeg", "AAAA")],
            false,
        ),
        (
            "not json",
            vec![text("frames"), image("image/jpeg", "AAAA")],
            false,
        ),
        (
            "gif",
            vec![
                text(FRAMES2),
                image("image/gif", "AAAA"),
                image("image/jpeg", "BBBB"),
            ],
            false,
        ),
        (
            "order",
            vec![
                text(r#"{"frames":[{"timestamp_seconds":0.5},{"timestamp_seconds":0.5}]}"#),
                image("image/jpeg", "AAAA"),
                image("image/jpeg", "BBBB"),
            ],
            false,
        ),
        ("empty", vec![text(r#"{"frames":[]}"#)], false),
    ];
    for (label, content, is_error) in cases {
        let item = result_output(content, is_error, "read");
        assert_eq!(item["type"], "video_read_call_output", "{label}");
        assert_eq!(item["status"], "completed", "{label}");
        let output = item["output"]
            .as_str()
            .unwrap_or_else(|| panic!("{label}: string"));
        assert!(
            !output.contains("AAAA") && !output.contains("BBBB"),
            "{label}"
        );
    }
    let metadata = result_output(vec![text("{\"width\":1}")], false, "metadata");
    assert_eq!(metadata["output"], "{\"width\":1}");
    assert_eq!(
        metadata["status"], "completed",
        "the guide asks for a status on an explanation string"
    );
}

#[test]
fn a_video_result_is_referenced_once_in_the_next_message() {
    let messages = history("A");
    let value = scoped(&declared(messages.clone())).unwrap();
    let references: Vec<_> = value["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter(|part| part["type"] == "input_video_reference")
        .collect();
    assert_eq!(
        references,
        vec![
            &json!({"type":"input_video_reference","execution":"client","video_id":"v1-0123456789abcdef"})
        ]
    );
    let outputs: Vec<_> = value["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["call_id"] == "call_mp4" && item["type"] == "function_call_output")
        .collect();
    assert_eq!(
        outputs[0]["output"],
        "Video clip.mp4 (video/mp4, 2.0 s, 320x180). Audio is not provided.\n[video video/mp4 attached in the next user message as video_id v1-0123456789abcdef]"
    );

    let images_only: Vec<Message> = messages
        .into_iter()
        .take(3)
        .map(|mut message| {
            message.content.retain(|block| match block {
                ContentBlock::ToolUse { name, .. } => !video::is_reserved_name(name),
                ContentBlock::ToolResult { tool_call_id, .. } => tool_call_id != "call_vr1",
                _ => true,
            });
            message
        })
        .collect();
    assert_eq!(
        wire(&declared(images_only.clone()))["input"],
        wire(&chat(images_only, vec![function("alpha")]))["input"],
        "an image-only history keeps its input with or without the declaration"
    );
}

#[test]
fn the_mixed_history_is_sent_as_native_items_in_call_order() {
    let value = scoped(&declared(history("A"))).unwrap();
    assert_eq!(
        item_types(&value),
        [
            "message",
            "function_call",
            "video_read_call",
            "function_call_output",
            "message",
            "video_read_call_output",
            "function_call",
            "function_call_output",
            "message",
            "video_metadata_call",
            "video_metadata_call_output",
            "video_read_call",
            "video_read_call_output",
            "message",
        ]
    );
    let input = value["input"].as_array().unwrap();
    assert_eq!(input[2]["call_id"], "call_vr1");
    assert_eq!(input[2]["id"], "vrc_call_vr1");
    assert_eq!(input[5]["call_id"], "call_vr1");
    assert_eq!(
        input[5]["output"]["frames"],
        json!([{"timestamp_seconds":0.0,"image_url":"data:image/jpeg;base64,/9j/AAAA"}])
    );
    assert_eq!(
        input[3]["output"],
        "[image image/png attached in the next user message]"
    );
    assert_eq!(
        input[4]["content"],
        json!([
            {"type":"input_text","text":"Images returned by tool call call_png:"},
            {"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="}
        ])
    );
    assert_eq!(
        input[12]["output"]["frames"],
        json!([
            {"timestamp_seconds":0.0,"image_url":"data:image/jpeg;base64,/9j/BBBB"},
            {"timestamp_seconds":0.5,"image_url":"data:image/jpeg;base64,/9j/CCCC"}
        ])
    );
    let text = serde_json::to_string(&value).unwrap();
    for data in ["iVBORw0KGgo=", "/9j/AAAA", "/9j/BBBB", "/9j/CCCC"] {
        assert_eq!(text.matches(data).count(), 1, "{data} is sent once");
    }
    assert_eq!(text.matches("input_video_reference").count(), 1);
}

#[test]
fn a_notice_or_a_count_mismatch_sends_a_string_and_no_frame() {
    for name in ["B", "C"] {
        let value = scoped(&declared(history(name))).unwrap();
        let input = value["input"].as_array().unwrap();
        let output = input
            .iter()
            .find(|item| item["call_id"] == "call_vr2" && item["type"] == "video_read_call_output")
            .unwrap();
        assert!(output["output"].is_string(), "{name}");
        let text = serde_json::to_string(&value).unwrap();
        assert!(
            !text.contains("/9j/BBBB") && !text.contains("/9j/CCCC"),
            "{name}"
        );
        assert_eq!(
            text.matches("/9j/AAAA").count(),
            1,
            "{name}: the first batch is intact"
        );
    }
}

#[test]
fn a_history_with_a_prefix_keeps_the_input_prefix() {
    let full = history("A");
    let h = wire(&declared(full[..5].to_vec()));
    let h_delta = wire(&declared(full[..9].to_vec()));
    let before = h["input"].as_array().unwrap();
    assert_eq!(
        before[..],
        h_delta["input"].as_array().unwrap()[..before.len()]
    );
    assert_eq!(wire(&declared(full.clone())), wire(&declared(full.clone())));
    let projected = |n: usize| {
        video::textualize_batches(&full[..n], &[], TextProjectionUse::UnsupportedFork).unwrap()
    };
    assert_eq!(projected(5)[..], projected(9)[..projected(5).len()]);
}

#[test]
fn a_declared_request_is_checked_before_it_leaves() {
    let full = history("A");
    assert!(scoped(&declared(full.clone())).is_ok());
    let unanswered = &full[..2];
    let error = scoped(&declared(unanswered.to_vec())).unwrap_err();
    assert_eq!(
        error,
        crate::ProviderError::Request("video_read: unanswered_call call_id=call_vr1".into())
    );
    let mut twice = full.clone();
    twice.push(Message {
        role: crate::message::Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: "call_vr2".into(),
            content: vec![text("again")],
            is_error: false,
        }],
    });
    assert!(scoped(&declared(twice)).is_err());
    let mut system = full.clone();
    system[2].role = crate::message::Role::System;
    let error = scoped(&declared(system)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("malformed call_id=call_vr1 (role)"),
        "{error}"
    );
    let mut forged = full.clone();
    forged[1].content[1] = ContentBlock::ToolUse {
        id: "call_vr1".into(),
        name: video::READ_CALL.into(),
        input: json!({"type":"video_read_call","call_id":"call_vr1","execution":"server","video_id":"v"}),
    };
    assert!(scoped(&declared(forged)).is_err());
    assert!(scoped(&chat(unanswered.to_vec(), vec![function("alpha")])).is_ok());
}

#[test]
fn without_the_declaration_reserved_names_are_ordinary_calls() {
    let value = wire(&chat(history("A"), vec![function("alpha")]));
    let calls: Vec<_> = value["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(|item| item["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(calls.contains(&video::READ_CALL.to_owned()));
    assert!(
        !serde_json::to_string(&value)
            .unwrap()
            .contains("input_video_reference")
    );
}
