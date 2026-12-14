use serde_json::{Value, json};

use super::ResponsesStreamInterpreter;
use crate::error::ProviderError;
use crate::http::stream::WireStreamInterpreter;
use crate::message::video::{self, METADATA_CALL, READ_CALL};
use crate::message::{
    ChatRequest, ChatResponse, ContentBlock, FinishReason, Message, Role, ToolResultContent,
};
use crate::responses_replay::{ResponsesReplayContext, ResponsesSpeed};
use crate::sse::SseFrame;
use crate::stream::StreamAccumulator;
use crate::wire::responses::{
    ResponsesDialect, ResponsesRequestOptions, to_wire_request_with_scope,
};

fn frame(event: &str, data: Value) -> SseFrame {
    SseFrame {
        event: Some(event.to_owned()),
        data: data.to_string(),
    }
}

fn base_request() -> ChatRequest {
    serde_json::from_value(json!({"model":"gpt-6.3-astra","messages":[]})).unwrap()
}

fn scope(dialect: ResponsesDialect) -> crate::ResolvedResponsesScope {
    crate::ResolvedResponsesScope::resolve(
        &base_request(),
        dialect,
        Some("test"),
        "https://example.test/v1/responses",
        crate::ResponsesAccount::Unavailable,
    )
}

fn run(
    mut interpreter: ResponsesStreamInterpreter,
    frames: Vec<SseFrame>,
) -> Result<ChatResponse, ProviderError> {
    let mut accumulator = StreamAccumulator::default();
    let mut response = None;
    for frame in frames {
        let interpreted = interpreter.interpret(frame)?;
        for event in &interpreted.events {
            accumulator.feed(event);
        }
        if let Some((usage, reason)) = interpreted.completion {
            let mut completed = std::mem::take(&mut accumulator).finish(usage, reason);
            interpreter.finalize_message(&mut completed.message);
            response = Some(completed);
        }
    }
    Ok(response.expect("the stream completes"))
}

fn openai(video: bool) -> ResponsesStreamInterpreter {
    ResponsesStreamInterpreter::with_origin(scope(ResponsesDialect::OpenAi)).with_video_read(video)
}

fn done(index: u64, item: Value) -> SseFrame {
    frame(
        "response.output_item.done",
        json!({"output_index":index,"item":item}),
    )
}

fn added(index: u64, item: Value) -> SseFrame {
    frame(
        "response.output_item.added",
        json!({"output_index":index,"item":item}),
    )
}

fn completed() -> SseFrame {
    frame(
        "response.completed",
        json!({"response":{"usage":{"input_tokens":9,"output_tokens":4}}}),
    )
}

fn reasoning(id: &str) -> Value {
    json!({"type":"reasoning","id":id,"summary":[],"encrypted_content":"cipher","status":"completed"})
}

fn read_item(call_id: &str) -> Value {
    json!({"type":"video_read_call","id":format!("vrc_{call_id}"),"call_id":call_id,"execution":"client",
        "video_id":"v1","start_seconds":0,"end_seconds":2,"modalities":["frames"],"frames":{"fps":2},
        "compression":0.05,"status":"completed"})
}

fn metadata_item(call_id: &str) -> Value {
    json!({"type":"video_metadata_call","id":format!("vmc_{call_id}"),"call_id":call_id,
        "execution":"client","video_id":"v1","status":"completed"})
}

fn function_item(index: u64, call_id: &str, name: &str) -> Value {
    json!({"type":"function_call","id":format!("fc_{index}"),"call_id":call_id,"name":name,"arguments":"{}"})
}

fn message_item(index: u64, text: &str) -> Value {
    json!({"type":"message","id":format!("msg_{index}"),"content":[{"type":"output_text","text":text}]})
}

fn text_delta(index: u64, text: &str) -> SseFrame {
    frame(
        "response.output_text.delta",
        json!({"output_index":index,"delta":text}),
    )
}

fn invalid(error: &ProviderError) -> &str {
    match error {
        ProviderError::InvalidSse { detail } => detail,
        other => panic!("not an InvalidSse: {other:?}"),
    }
}

fn mixed_stream(with_video: bool) -> Vec<SseFrame> {
    let mut frames = vec![
        done(0, reasoning("rs_0")),
        added(1, function_item(1, "call_fn", "read")),
        done(1, function_item(1, "call_fn", "read")),
    ];
    if with_video {
        frames.push(added(2, read_item("call_vr")));
        frames.push(done(2, read_item("call_vr")));
    }
    frames.push(text_delta(3, "answer"));
    frames.push(done(3, message_item(3, "answer")));
    frames.push(completed());
    frames
}

fn kinds(response: &ChatResponse) -> Vec<String> {
    serde_json::to_value(&response.message.content)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|block| match block["type"].as_str().unwrap() {
            "tool_use" => format!("tool_use:{}", block["name"].as_str().unwrap()),
            other => other.to_owned(),
        })
        .collect()
}

#[test]
fn without_the_flag_video_items_read_as_unknown_items() {
    for interpreter in [
        openai(false),
        ResponsesStreamInterpreter::new(),
        ResponsesStreamInterpreter::with_origin(scope(ResponsesDialect::Codex)),
    ] {
        let with = run(interpreter.clone(), mixed_stream(true)).unwrap();
        let without = run(interpreter, mixed_stream(false)).unwrap();
        assert_eq!(with.message, without.message);
        assert_eq!(with.finish_reason, FinishReason::ToolUse);
    }
}

#[test]
fn without_the_flag_reserved_names_and_odd_calls_behave_as_before() {
    let frames = vec![
        done(0, function_item(0, "c1", READ_CALL)),
        done(
            1,
            json!({"type":"mystery_call","id":"m1","call_id":"c2","execution":"client"}),
        ),
        completed(),
    ];
    let response = run(openai(false), frames).unwrap();
    assert_eq!(kinds(&response), [format!("tool_use:{READ_CALL}")]);
}

#[test]
fn without_the_flag_broken_video_items_do_not_cost_the_reasoning_order() {
    let broken_video = |index: u64, id: &str, call_id: Option<&str>| {
        let mut item = json!({"type":"video_read_call","id":id,"execution":"client"});
        if let Some(call_id) = call_id {
            item["call_id"] = json!(call_id);
        }
        done(index, item)
    };
    let frames = |with_video: bool| {
        let mut frames = vec![
            done(0, reasoning("rs_0")),
            done(1, function_item(1, "call_fn", "read")),
        ];
        if with_video {
            frames.push(broken_video(2, "vrc_a", None));
            frames.push(broken_video(3, "vrc_b", Some("call_fn")));
            frames.push(broken_video(4, "vrc_c", Some("call_x")));
            frames.push(broken_video(5, "vrc_d", Some("call_x")));
        }
        frames.push(text_delta(6, "answer"));
        frames.push(done(6, message_item(6, "answer")));
        frames.push(completed());
        frames
    };
    let with = run(openai(false), frames(true)).unwrap();
    let without = run(openai(false), frames(false)).unwrap();
    assert_eq!(with.message, without.message);
    assert_eq!(
        kinds(&with),
        ["responses_reasoning", "tool_use:read", "text"],
        "the confirmed reasoning still sits in its position"
    );
}

#[test]
fn a_video_call_becomes_a_reserved_tool_use_holding_the_item() {
    for (item, name) in [
        (read_item("call_vr"), READ_CALL),
        (metadata_item("call_vm"), METADATA_CALL),
    ] {
        let call_id = item["call_id"].as_str().unwrap().to_owned();
        let response = run(
            openai(true),
            vec![added(0, item.clone()), done(0, item.clone()), completed()],
        )
        .unwrap();
        assert_eq!(response.finish_reason, FinishReason::ToolUse);
        assert_eq!(
            response.message.content,
            vec![ContentBlock::ToolUse {
                id: call_id,
                name: name.to_owned(),
                input: item
            }]
        );
    }
}

#[test]
fn forged_or_unknown_client_items_are_refused() {
    let cases: Vec<(&str, Vec<SseFrame>)> = vec![
        (
            "reserved function",
            vec![done(0, function_item(0, "c", READ_CALL))],
        ),
        (
            "reserved custom",
            vec![done(
                0,
                json!({"type":"custom_tool_call","id":"ct","call_id":"c","name":METADATA_CALL,"input":""}),
            )],
        ),
        (
            "unknown client call",
            vec![done(
                0,
                json!({"type":"mystery_call","id":"m","call_id":"c","execution":"client"}),
            )],
        ),
        (
            "server execution",
            vec![done(0, {
                let mut item = read_item("c");
                item["execution"] = json!("server");
                item
            })],
        ),
        (
            "no call id",
            vec![done(0, {
                let mut item = read_item("c");
                item.as_object_mut().unwrap().remove("call_id");
                item
            })],
        ),
        (
            "added without call id",
            vec![added(0, {
                let mut item = metadata_item("c");
                item["call_id"] = json!("");
                item
            })],
        ),
        (
            "done twice",
            vec![
                done(0, read_item("c")),
                done(1, {
                    let mut item = read_item("c");
                    item["id"] = json!("vrc_other");
                    item
                }),
            ],
        ),
    ];
    for (label, frames) in cases {
        let mut frames = frames;
        frames.push(completed());
        let error = run(openai(true), frames).unwrap_err();
        assert!(invalid(&error).starts_with("video_read: "), "{label}");
    }
    let error = run(
        ResponsesStreamInterpreter::with_origin(scope(ResponsesDialect::Codex))
            .with_video_read(true),
        vec![done(0, read_item("c")), completed()],
    )
    .unwrap_err();
    assert_eq!(invalid(&error), "video_read: unsupported_dialect");
}

#[test]
fn a_mixed_response_keeps_every_block_in_output_order_and_replays_in_it() {
    let response = run(openai(true), mixed_stream(true)).unwrap();
    assert_eq!(
        kinds(&response),
        [
            "responses_reasoning".to_owned(),
            "tool_use:read".to_owned(),
            format!("tool_use:{READ_CALL}"),
            "text".to_owned()
        ]
    );
    let main = run(openai(false), mixed_stream(true)).unwrap();
    assert_ne!(
        main.message, response.message,
        "the flag changes the reconstruction only for a response that holds video calls"
    );

    let mut request = base_request();
    request.responses_replay = Some(ResponsesReplayContext {
        route_model: "gpt-6.3-astra".into(),
        speed: ResponsesSpeed::Standard,
        expected_scope: Some(scope(ResponsesDialect::OpenAi)),
    });
    request.tools = vec![video::declaration()];
    request.messages = vec![
        response.message.clone(),
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    tool_call_id: "call_fn".into(),
                    content: vec![ToolResultContent::Text { text: "ok".into() }],
                    is_error: false,
                },
                ContentBlock::ToolResult {
                    tool_call_id: "call_vr".into(),
                    content: vec![ToolResultContent::Text {
                        text: "no frames".into(),
                    }],
                    is_error: true,
                },
            ],
        },
    ];
    let scope = scope(ResponsesDialect::OpenAi);
    let wire = to_wire_request_with_scope(
        &request,
        &ResponsesRequestOptions {
            dialect: ResponsesDialect::OpenAi,
            prompt_cache_key: None,
            codex_model: None,
        },
        &scope,
    )
    .unwrap();
    let wire = serde_json::to_value(wire).unwrap();
    let types: Vec<_> = wire["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap_or("?").to_owned())
        .collect();
    assert_eq!(
        types,
        [
            "reasoning",
            "function_call",
            "video_read_call",
            "message",
            "function_call_output",
            "video_read_call_output"
        ]
    );
}

#[test]
fn a_video_call_without_an_item_id_keeps_its_place_beside_the_reasoning() {
    let mut item = read_item("call_vr");
    item.as_object_mut().unwrap().remove("id");
    let response = run(
        openai(true),
        vec![
            done(0, reasoning("rs_0")),
            added(1, item.clone()),
            done(1, item),
            text_delta(2, "answer"),
            done(2, message_item(2, "answer")),
            completed(),
        ],
    )
    .unwrap();
    assert_eq!(
        kinds(&response),
        [
            "responses_reasoning".to_owned(),
            format!("tool_use:{READ_CALL}"),
            "text".to_owned()
        ]
    );
}
