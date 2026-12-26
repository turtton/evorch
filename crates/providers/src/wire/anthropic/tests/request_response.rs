use super::super::*;
use crate::message::{
    ChatRequest, ChatResponse, ContentBlock, FinishReason, Message, Role, ToolResultContent,
    ToolSpec, Usage,
};
use serde_json::json;

#[test]
fn redaction_notice_is_a_second_text_part_of_the_same_result() {
    let parts = json!([
        {"type":"text", "text":"before [REDACTED:github-token] after"},
        {"type":"text", "text":"Do not use the redaction as a value."}
    ]);
    let request: ChatRequest = serde_json::from_value(json!({
        "model":"m","messages":[
            {"role":"assistant","content":[{"type":"tool_use","id":"read-1","name":"read","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_call_id":"read-1","is_error":false,"content":parts}]}
        ]
    }))
    .unwrap();
    let wire = serde_json::to_value(to_wire_request(&request, false)).unwrap();
    assert_eq!(wire["messages"].as_array().unwrap().len(), 2);
    let blocks = wire["messages"][1]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[0]["tool_use_id"], "read-1");
    assert_eq!(blocks[0]["is_error"], false);
    assert_eq!(blocks[0]["content"], parts);
}

#[test]
fn apply_patch_history_keeps_anthropic_tool_use_and_result_pair() {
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
        for (input, expected) in [
            (
                json!({"input": "patch\n日本語"}),
                json!({"input": "patch\n日本語"}),
            ),
            (serde_json::Value::Null, json!({})),
        ] {
            let ContentBlock::ToolUse {
                input: tool_input, ..
            } = &mut request.messages[0].content[0]
            else {
                unreachable!()
            };
            *tool_input = input.clone();
            let wire = serde_json::to_value(to_wire_request(&request, false)).unwrap();
            if tools_present {
                assert_eq!(
                    wire["tools"][0]["input_schema"],
                    apply_patch::tool_contract::json_schema()
                );
                assert!(wire["tools"][0].get("type").is_none());
            }
            assert_eq!(
                wire["messages"][0]["content"][0],
                json!({
                    "type": "tool_use", "id": "patch", "name": "apply_patch", "input": expected
                })
            );
            let result = &wire["messages"][1]["content"][0];
            assert_eq!(result["type"], "tool_result");
            assert_eq!(result["tool_use_id"], "patch");
            assert_eq!(result["content"], json!([{"type": "text", "text": "ok"}]));
        }
    }
}

// Given: system・thinking・tool result・tool 定義を含む canonical request / When: wire request に変換 / Then: Anthropic の実フィールド形状になる
#[test]
fn canonical_request_converts_to_anthropic_wire_shape() {
    let request = ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: "claude-test".to_string(),
        messages: vec![
            Message {
                role: Role::System,
                content: vec![ContentBlock::Text {
                    text: "first".to_string(),
                }],
            },
            Message {
                role: Role::System,
                content: vec![ContentBlock::Text {
                    text: "second".to_string(),
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Reasoning {
                    text: "考え中".to_string(),
                    replay: None,
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "toolu_1".to_string(),
                    content: vec![ToolResultContent::Text {
                        text: "晴れ".to_string(),
                    }],
                    is_error: false,
                }],
            },
        ],
        tools: vec![ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "weather".to_string(),
            description: "天気を取得".to_string(),
            input_schema: json!({"type": "object"}),
        }],
        temperature: Some(0.2),
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    };

    let wire = serde_json::to_value(to_wire_request(&request, true)).unwrap();

    assert_eq!(
        wire,
        json!({
            "model": "claude-test",
            "max_tokens": 4096,
            "system": [{"type": "text", "text": "first\n\nsecond", "cache_control": {"type": "ephemeral"}}],
            "messages": [
                {"role": "assistant", "content": [{"type": "thinking", "thinking": "考え中"}]},
                {"role": "user", "content": [{
                    "type": "tool_result", "tool_use_id": "toolu_1",
                    "content": [{"type": "text", "text": "晴れ"}], "is_error": false,
                    "cache_control": {"type": "ephemeral"}
                }]}
            ],
            "tools": [{"name": "weather", "description": "天気を取得", "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}}],
            "temperature": 0.2,
            "stream": true
        })
    );
}

// Given: tool result と user reasoning を含む canonical request / When: wire request に変換 / Then: user role を強制し reasoning は text になる
#[test]
fn user_only_blocks_follow_anthropic_role_constraints() {
    let request = ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: "claude-test".to_string(),
        messages: vec![
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "toolu_1".to_string(),
                    content: vec![],
                    is_error: true,
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::Reasoning {
                    text: "内部メモ".to_string(),
                    replay: None,
                }],
            },
        ],
        tools: vec![],
        temperature: None,
        max_tokens: Some(32),
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    };

    let wire = serde_json::to_value(to_wire_request(&request, false)).unwrap();

    assert_eq!(wire["messages"][0]["role"], "user");
    assert_eq!(
        wire["messages"][1]["content"][0],
        json!({"type": "text", "text": "内部メモ", "cache_control": {"type": "ephemeral"}})
    );
    assert_eq!(wire["max_tokens"], 32);
    assert_eq!(wire["stream"], false);
}

// Given: トップレベルとネストに合成キーワードを持つ tool schema / When: wire request に変換 / Then: Anthropic が拒否するトップレベルだけを除く
#[test]
fn top_level_schema_combinators_are_omitted_for_anthropic() {
    let nested = json!({"anyOf": [{"type": "string"}, {"type": "integer"}]});
    let request = ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: "claude-test".to_string(),
        messages: vec![],
        tools: vec![ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "wait".to_string(),
            description: "待機".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {"run_id": nested.clone()},
                "additionalProperties": false,
                "oneOf": [{"required": ["run_id"]}],
                "allOf": [{"if": {"required": ["run_id"]}, "then": {"required": ["run_id"]}}],
                "anyOf": [{"required": ["run_id"]}],
                "not": {"required": ["run_id"]}
            }),
        }],
        temperature: None,
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    };

    let wire = serde_json::to_value(to_wire_request(&request, false)).unwrap();

    assert_eq!(
        wire["tools"][0]["input_schema"],
        // Anthropic accepts a top-level `not`, so it stays; only Chat Completions drops it.
        json!({"type": "object", "properties": {"run_id": nested}, "additionalProperties": false, "not": {"required": ["run_id"]}})
    );
}

// Given: cache usage と全 content block を含む wire response / When: canonical response に変換 / Then: role・内容・4 usage フィールドが保存される
#[test]
fn wire_response_converts_to_canonical_response() {
    let wire: WireMessagesResponse = serde_json::from_value(json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test",
        "content": [
            {"type": "text", "text": "回答"},
            {"type": "thinking", "thinking": "思考"},
            {"type": "tool_use", "id": "toolu_1", "name": "weather", "input": {"city": "東京"}},
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text", "text": "晴れ"}], "is_error": false}
        ],
        "stop_reason": "tool_use", "stop_sequence": null,
        "usage": {"input_tokens": 11, "output_tokens": 7, "cache_creation_input_tokens": 5, "cache_read_input_tokens": 3}
    }))
    .unwrap();

    let response = from_wire_response(wire);

    assert_eq!(
        response,
        ChatResponse {
            usage_reported: true,
            message: Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text {
                        text: "回答".to_string()
                    },
                    ContentBlock::Reasoning {
                        text: "思考".to_string(),
                        replay: None,
                    },
                    ContentBlock::ToolUse {
                        id: "toolu_1".to_string(),
                        name: "weather".to_string(),
                        input: json!({"city": "東京"})
                    },
                    ContentBlock::ToolResult {
                        tool_call_id: "toolu_1".to_string(),
                        content: vec![ToolResultContent::Text {
                            text: "晴れ".to_string()
                        }],
                        is_error: false
                    },
                ]
            },
            usage: Usage {
                context_tokens: None,
                input_tokens: 19,
                output_tokens: 7,
                cache_read_tokens: 3,
                cache_write_tokens: 5,
                reasoning_tokens: None,
            },
            finish_reason: FinishReason::ToolUse,
        }
    );
}

// Given: Anthropic の既知・未知 stop reason / When: canonical に変換 / Then: 対応する finish reason になる
#[test]
fn stop_reason_mapping_covers_known_and_unknown_values() {
    let cases = [
        (Some("end_turn"), FinishReason::Stop),
        (Some("max_tokens"), FinishReason::Length),
        (Some("tool_use"), FinishReason::ToolUse),
        (Some("stop_sequence"), FinishReason::Stop),
        (
            Some("model_context_window_exceeded"),
            FinishReason::Other("model_context_window_exceeded".to_string()),
        ),
        (None, FinishReason::Stop),
    ];

    for (wire, expected) in cases {
        assert_eq!(to_finish_reason(wire), expected);
    }
}

#[test]
fn canonical_input_includes_cache_reads_and_writes_once() {
    use super::super::convert::from_wire_usage;
    for (input, read, write, expected) in [
        (100, 0, 0, 100),
        (20, 80, 0, 100),
        (20, 0, 80, 100),
        (20, 50, 30, 100),
        (u64::MAX, 1, 1, u64::MAX),
    ] {
        let usage = from_wire_usage(WireUsage {
            input_tokens: input,
            output_tokens: 7,
            cache_read_input_tokens: Some(read),
            cache_creation_input_tokens: Some(write),
            ..WireUsage::default()
        });
        assert_eq!(
            usage,
            Usage {
                context_tokens: None,
                input_tokens: expected,
                output_tokens: 7,
                cache_read_tokens: read,
                cache_write_tokens: write,
                reasoning_tokens: None,
            }
        );
    }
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

// Given: 画像を含む tool result / When: wire request に変換 / Then: tool_result 内の base64 image block として送り、ローカルパスは送らない
#[test]
fn tool_result_images_are_native_image_blocks() {
    let request = ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: "claude-test".to_string(),
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "toolu_1".to_string(),
                content: vec![ToolResultContent::Image {
                    media_type: "image/png".to_string(),
                    data: "iVBORw0K".to_string(),
                    source: Some("/w/shot.png".to_string()),
                }],
                is_error: false,
            }],
        }],
        tools: vec![],
        temperature: None,
        max_tokens: Some(32),
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    };

    let wire = serde_json::to_value(to_wire_request(&request, false)).unwrap();

    assert_eq!(
        wire["messages"][0]["content"][0]["content"][0],
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0K"}})
    );
    assert!(!wire.to_string().contains("/w/shot.png"));
}

#[test]
fn usage_reports_thinking_tokens_only_when_the_breakdown_is_present() {
    use super::super::convert::from_wire_usage;

    let reported: WireUsage = serde_json::from_value(
        json!({"input_tokens": 3, "output_tokens": 50, "output_tokens_details": {"thinking_tokens": 40}}),
    )
    .unwrap();
    let absent: WireUsage =
        serde_json::from_value(json!({"input_tokens": 3, "output_tokens": 50})).unwrap();

    assert_eq!(from_wire_usage(reported).reasoning_tokens, Some(40));
    assert_eq!(from_wire_usage(absent).reasoning_tokens, None);
}

// Given: a request with tools / When: tool calls are forbidden / Then: only
// `tool_choice` is added; tools, their cache breakpoint and messages are unchanged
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
    assert_eq!(forbidden["tool_choice"], json!({"type": "none"}));
    forbidden.as_object_mut().unwrap().remove("tool_choice");
    assert_eq!(forbidden, default);

    request.tools.clear();
    let value = serde_json::to_value(to_wire_request(&request, false)).unwrap();
    assert!(value.get("tool_choice").is_none(), "{value}");
}
