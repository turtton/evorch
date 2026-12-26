use super::super::*;
use crate::message::{ChatRequest, ContentBlock, Message, Role, ToolResultContent, ToolSpec};
use serde_json::json;

#[test]
fn apply_patch_history_stays_a_function_pair() {
    let request: ChatRequest = serde_json::from_value(json!({
        "model": "m", "messages": [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "patch", "name": "apply_patch", "input": {"input": "patch\n日本語"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_call_id": "patch", "is_error": false, "content": [{"type": "text", "text": "ok"}]}]}
        ], "tools": [{"name": "apply_patch", "description": "patch", "input_schema": apply_patch::tool_contract::json_schema()}]
    })).unwrap();
    for tools_present in [true, false] {
        let mut request = request.clone();
        if !tools_present {
            request.tools.clear();
        }
        for input in [json!({"input": "patch\n日本語"}), serde_json::Value::Null] {
            let ContentBlock::ToolUse {
                input: tool_input, ..
            } = &mut request.messages[0].content[0]
            else {
                unreachable!()
            };
            *tool_input = input.clone();
            let wire = serde_json::to_value(to_wire_request(&request, false)).unwrap();
            if tools_present {
                assert_eq!(wire["tools"][0]["type"], "function");
                assert_eq!(
                    wire["tools"][0]["function"]["parameters"],
                    apply_patch::tool_contract::json_schema()
                );
            }
            let call = &wire["messages"][0]["tool_calls"][0];
            assert_eq!(call["type"], "function");
            assert_eq!(call["id"], "patch");
            assert_eq!(call["function"]["name"], "apply_patch");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(
                    call["function"]["arguments"].as_str().unwrap()
                )
                .unwrap(),
                input
            );
            assert_eq!(wire["messages"][1]["role"], "tool");
            assert_eq!(wire["messages"][1]["tool_call_id"], "patch");
            assert_eq!(wire["messages"][1]["content"], "ok");
        }
    }
}

// Mirror runtime::context::push_tool_result without coupling provider tests to runtime.
#[test]
fn tool_result_content_preserves_single_text_and_redaction_notice_shapes() {
    let request: ChatRequest = serde_json::from_value(json!({
        "model": "m",
        "messages": [{
            "role": "user",
            "content": [
                {
                    "type": "tool_result",
                    "tool_call_id": "ordinary",
                    "is_error": false,
                    "content": [{"type": "text", "text": "ordinary tool output"}]
                },
                {
                    "type": "tool_result",
                    "tool_call_id": "redacted",
                    "is_error": false,
                    "content": [
                        {"type": "text", "text": "output with [REDACTED:github-token]"},
                        {"type": "text", "text": "Redaction notice: do not treat markers as original values."}
                    ]
                }
            ]
        }]
    }))
    .unwrap();

    let wire = serde_json::to_value(to_wire_request(&request, false)).unwrap();
    let messages = wire["messages"].as_array().unwrap();

    assert_eq!(messages[0]["role"], "tool");
    assert_eq!(messages[0]["tool_call_id"], "ordinary");
    assert_eq!(messages[0]["content"], "ordinary tool output");

    assert_eq!(messages[1]["role"], "tool");
    assert_eq!(messages[1]["tool_call_id"], "redacted");
    assert_eq!(
        messages[1]["content"],
        json!([
            {"type": "text", "text": "output with [REDACTED:github-token]"},
            {"type": "text", "text": "Redaction notice: do not treat markers as original values."}
        ])
    );
}

#[test]
fn wire_request_maps_reasoning_effort_when_configured() {
    for effort in [Some("medium"), None] {
        // Given: 推論強度を指定または省略した canonical request。
        let mut input = json!({"model": "gpt-test", "messages": []});
        if let Some(effort) = effort {
            input["reasoning_effort"] = json!(effort);
        }
        let canonical: ChatRequest = serde_json::from_value(input).unwrap();
        // When: OpenAI wire JSON に変換する。
        let value = serde_json::to_value(to_wire_request(&canonical, false)).unwrap();
        // Then: 指定値を保持し、未指定ならキーを省略する。
        assert_eq!(
            value.get("reasoning_effort"),
            effort.map(|v| json!(v)).as_ref()
        );
    }
}

// Given: 全 role とツール往復を含む canonical request / When: OpenAI wire request に変換 / Then: 公式 Chat Completions JSON 形状になる
#[test]
fn canonical_request_maps_to_chat_completions_json() {
    let request = ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: "gpt-test".to_string(),
        messages: vec![
            Message {
                role: Role::System,
                content: vec![ContentBlock::Text {
                    text: "system".to_string(),
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "weather?".to_string(),
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Reasoning {
                        text: "omitted".to_string(),
                        replay: None,
                    },
                    ContentBlock::Text {
                        text: "checking".to_string(),
                    },
                    ContentBlock::ToolUse {
                        id: "call_1".to_string(),
                        name: "weather".to_string(),
                        input: json!({"city": "Tokyo"}),
                    },
                    ContentBlock::ToolUse {
                        id: "call_2".to_string(),
                        name: "time".to_string(),
                        input: json!({"zone": "JST"}),
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![
                    ContentBlock::ToolResult {
                        tool_call_id: "call_1".to_string(),
                        content: vec![ToolResultContent::Text {
                            text: "sunny".to_string(),
                        }],
                        is_error: false,
                    },
                    ContentBlock::ToolResult {
                        tool_call_id: "call_2".to_string(),
                        content: vec![ToolResultContent::Text {
                            text: "10:00".to_string(),
                        }],
                        is_error: false,
                    },
                ],
            },
        ],
        tools: vec![ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "weather".to_string(),
            description: "Get weather".to_string(),
            input_schema: json!({"type": "object"}),
        }],
        temperature: Some(0.2),
        max_tokens: Some(128),
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    };

    let wire = to_wire_request(&request, true);
    let actual = serde_json::to_value(&wire).expect("wire request must serialize");

    assert_eq!(
        actual,
        json!({
            "model": "gpt-test",
            "messages": [
                {"role": "system", "content": "system"},
                {"role": "user", "content": "weather?"},
                {
                    "role": "assistant",
                    "content": "checking",
                    "tool_calls": [
                        {"id": "call_1", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Tokyo\"}"}},
                        {"id": "call_2", "type": "function", "function": {"name": "time", "arguments": "{\"zone\":\"JST\"}"}}
                    ]
                },
                {"role": "tool", "content": "sunny", "tool_call_id": "call_1"},
                {"role": "tool", "content": "10:00", "tool_call_id": "call_2"}
            ],
            "tools": [{
                "type": "function",
                "function": {"name": "weather", "description": "Get weather", "parameters": {"type": "object"}}
            }],
            "temperature": 0.2,
            "max_tokens": 128,
            "stream": true,
            "stream_options": {"include_usage": true}
        })
    );
    assert_eq!(
        from_wire_messages(&wire.messages).expect("wire messages must convert"),
        vec![
            request.messages[0].clone(),
            request.messages[1].clone(),
            Message {
                role: Role::Assistant,
                content: request.messages[2].content[1..].to_vec(),
            },
            request.messages[3].clone(),
        ]
    );
}

#[test]
fn unsupported_compaction_blocks_do_not_leak_into_wire() {
    let request: ChatRequest = serde_json::from_value(json!({
        "model":"test-model",
        "messages":[
            {"role":"system", "content":[{"type":"compaction", "encrypted_content":"opaque-secret"},{"type":"text", "text":"instructions"}]},
            {"role":"user", "content":[{"type":"compaction", "encrypted_content":"opaque-secret"},{"type":"text", "text":"visible"}]}
        ]
    })).unwrap();
    let wire = serde_json::to_string(&to_wire_request(&request, true)).unwrap();
    assert!(!wire.contains("opaque-secret"));
    assert!(!wire.contains("compaction"));
    assert!(wire.contains("visible"));
    assert!(wire.contains("instructions"));
}

fn image_result_request() -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: "gpt-test".to_string(),
        messages: vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call_1".to_string(),
                    name: "read".to_string(),
                    input: json!({"path": "shot.png"}),
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "call_1".to_string(),
                    content: vec![
                        ToolResultContent::Text {
                            text: "Image shot.png".to_string(),
                        },
                        ToolResultContent::Image {
                            media_type: "image/png".to_string(),
                            data: "iVBORw0K".to_string(),
                            source: Some("/w/shot.png".to_string()),
                        },
                    ],
                    is_error: false,
                }],
            },
        ],
        tools: vec![],
        temperature: None,
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    }
}

// Given: 画像を含む tool result / When: wire request に変換 / Then: tool message は text のみで、画像は直後の user message で送る
#[test]
fn tool_result_images_follow_the_text_only_tool_message() {
    let wire = serde_json::to_value(to_wire_request(&image_result_request(), false)).unwrap();
    let messages = wire["messages"].as_array().unwrap();

    assert_eq!(messages[1]["role"], "tool");
    let tool_text = messages[1]["content"].to_string();
    assert!(tool_text.contains("Image shot.png"));
    assert!(!tool_text.contains("iVBORw0K"));
    assert!(!wire.to_string().contains("/w/shot.png"));
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(
        messages[2]["content"][1],
        json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0K"}})
    );
}

// Given: a request with tools / When: tool calls are forbidden / Then: only
// `tool_choice` is added; the tools and messages stay as they were
#[test]
fn forbidding_tools_adds_only_tool_choice() {
    let mut request: ChatRequest = serde_json::from_value(json!({
        "model": "m", "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
        "tools": [{"name": "b", "description": "d", "input_schema": {"type": "object"}},
                  {"name": "a", "description": "d", "input_schema": {"type": "object"}}]
    }))
    .unwrap();
    let default = serde_json::to_value(to_wire_request(&request, false)).unwrap();
    assert!(default.get("tool_choice").is_none());
    request.tool_choice = Some(crate::message::ToolChoice::None);
    let mut forbidden = serde_json::to_value(to_wire_request(&request, false)).unwrap();
    assert_eq!(forbidden["tool_choice"], "none");
    forbidden.as_object_mut().unwrap().remove("tool_choice");
    assert_eq!(forbidden, default);

    request.tools.clear();
    let value = serde_json::to_value(to_wire_request(&request, false)).unwrap();
    assert!(value.get("tool_choice").is_none(), "{value}");
}

// Given: a tool schema with every top-level combinator and a nested one
// When: converted to a Chat Completions request
// Then: only the top-level oneOf / allOf / anyOf / not are dropped
#[test]
fn chat_completions_drops_top_level_combinators_and_keeps_nested_ones() {
    let nested = json!({"anyOf": [{"type": "string"}, {"type": "integer"}]});
    let request: ChatRequest = serde_json::from_value(json!({
        "model": "m", "messages": [], "tools": [{
            "name": "t", "description": "d",
            "input_schema": {
                "type": "object",
                "properties": {"a": nested},
                "oneOf": [{"required": ["a"]}],
                "allOf": [{"required": ["a"]}],
                "anyOf": [{"required": ["a"]}],
                "not": {"required": ["a"]}
            }
        }]
    }))
    .unwrap();
    let wire = serde_json::to_value(to_wire_request(&request, false)).unwrap();
    assert_eq!(
        wire["tools"][0]["function"]["parameters"],
        json!({"type": "object", "properties": {"a": nested}})
    );
}
