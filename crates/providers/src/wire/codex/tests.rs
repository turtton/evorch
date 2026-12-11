use serde_json::json;

use super::to_wire_request;
use crate::message::{ChatRequest, ContentBlock, Message, Role, ToolSpec};

#[test]
fn cache_tools_are_byte_stable_when_registration_order_changes() {
    // Given: a tool set in opposite registration orders.
    let mut input = request();
    input.tools = ["zeta", "alpha"]
        .map(|name| ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: name.into(),
            description: name.into(),
            input_schema: json!({"type":"object"}),
        })
        .to_vec();
    let mut shuffled = input.clone();
    shuffled.tools.reverse();
    // When: both permutations are serialized.
    let first = serde_json::to_value(to_wire_request(&input)).unwrap();
    let second = serde_json::to_value(to_wire_request(&shuffled)).unwrap();
    // Then: the wire tool array is byte-identical.
    assert_eq!(
        serde_json::to_vec(&first["tools"]).unwrap(),
        serde_json::to_vec(&second["tools"]).unwrap()
    );
}

fn request() -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: "gpt-5-codex".to_string(),
        messages: vec![
            Message {
                role: Role::System,
                content: vec![ContentBlock::Text {
                    text: "Follow the repository rules.".to_string(),
                }],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "Inspect the workspace.".to_string(),
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "I will inspect it.".to_string(),
                }],
            },
        ],
        tools: vec![ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "read_file".to_string(),
            description: "Read a workspace file".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
        }],
        temperature: Some(0.2),
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    }
}

#[test]
fn wire_request_maps_reasoning_effort_when_configured() {
    for (effort, expected) in [
        (Some("high"), "high"),
        (Some("low"), "low"),
        (None, "medium"),
    ] {
        // Given: 推論強度を指定または省略した canonical request。
        let mut input = serde_json::to_value(request()).unwrap();
        if let Some(effort) = effort {
            input["reasoning_effort"] = json!(effort);
        }
        let canonical: ChatRequest = serde_json::from_value(input).unwrap();
        // When: Codex wire JSON に変換する。
        let value = serde_json::to_value(to_wire_request(&canonical)).unwrap();
        // Then: 指定強度を使用し、未指定だけ medium にする。
        assert_eq!(value["reasoning"]["effort"], expected);
    }
}

// Given: canonical Codex request / When: wire JSON is serialized / Then: backend-required fields are forced
#[test]
fn wire_request_forces_store_false_stream_true() {
    let wire = to_wire_request(&request());

    let value = serde_json::to_value(wire).unwrap();

    assert_eq!(value["model"], "gpt-5-codex");
    assert_eq!(value["store"], false);
    assert_eq!(value["stream"], true);
    assert_eq!(value["tool_choice"], "auto");
    assert_eq!(value["parallel_tool_calls"], true);
    assert_eq!(value["reasoning"]["effort"], "medium");
    assert_eq!(value["reasoning"]["summary"], "auto");
    assert_eq!(value["include"], json!(["reasoning.encrypted_content"]));
    assert!(value.get("instructions").is_none());
    assert!(value["input"].is_array());
}

// Given: max_tokens is set / When: Codex wire JSON is serialized / Then: unconfirmed max_output_tokens is absent
#[test]
fn wire_request_omits_max_output_tokens() {
    let mut canonical = request();
    canonical.max_tokens = Some(1024);

    let value = serde_json::to_value(to_wire_request(&canonical)).unwrap();

    assert!(!value.as_object().unwrap().contains_key("max_output_tokens"));
}

// Given: system/user/assistant messages and a tool / When: converted / Then: Responses shapes preserve roles and schemas
#[test]
fn wire_request_maps_tools_and_messages() {
    let value = serde_json::to_value(to_wire_request(&request())).unwrap();

    let input = value["input"].as_array().unwrap();
    let tools = value["tools"].as_array().unwrap();

    assert!(value.get("instructions").is_none());
    assert_eq!(input[0]["type"], "message");
    assert_eq!(input[0]["role"], "developer");
    assert!(input[0]["id"].as_str().unwrap().starts_with("msg_"));
    assert_eq!(input[0]["content"][0]["type"], "input_text");
    assert_eq!(
        input[0]["content"][0]["text"],
        "Follow the repository rules."
    );
    assert_eq!(input[1]["type"], "message");
    assert_eq!(input[1]["role"], "user");
    assert_eq!(input[1]["content"][0]["type"], "input_text");
    assert_eq!(input[1]["content"][0]["text"], "Inspect the workspace.");
    assert_eq!(input[2]["role"], "assistant");
    assert_eq!(input[2]["content"][0]["type"], "output_text");
    assert_eq!(input[2]["content"][0]["text"], "I will inspect it.");
    assert_eq!(tools[0]["type"], "namespace");
    assert_eq!(tools[0]["name"], "functions");
    let tool = &tools[0]["tools"][0];
    assert_eq!(tool["type"], "function");
    assert_eq!(tool["name"], "read_file");
    assert_eq!(tool["description"], "Read a workspace file");
    assert_eq!(tool["parameters"]["required"], json!(["path"]));
}

// Given: a tool round trip (assistant ToolUse + user ToolResult) / When: converted / Then: replayed as function_call and function_call_output items
#[test]
fn wire_request_replays_tool_round_trip() {
    let mut canonical = request();
    canonical.messages.push(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "Reading the file.".to_string(),
            },
            ContentBlock::ToolUse {
                id: "call_123".to_string(),
                name: "read_file".to_string(),
                input: json!({"path": "AGENTS.md"}),
            },
        ],
    });
    canonical.messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: "call_123".to_string(),
            content: vec![crate::message::ToolResultContent::Text {
                text: "file body".to_string(),
            }],
            is_error: false,
        }],
    });

    let value = serde_json::to_value(to_wire_request(&canonical)).unwrap();
    let input = value["input"].as_array().unwrap();

    assert_eq!(input.len(), 6);
    assert_eq!(input[3]["type"], "message");
    assert_eq!(input[3]["role"], "assistant");
    assert_eq!(input[3]["content"][0]["text"], "Reading the file.");
    let call = &input[4];
    assert_eq!(call["type"], "function_call");
    assert_eq!(call["call_id"], "call_123");
    assert_eq!(call["name"], "read_file");
    assert_eq!(call["arguments"], json!({"path": "AGENTS.md"}).to_string());
    let output = &input[5];
    assert_eq!(output["type"], "function_call_output");
    assert_eq!(output["call_id"], "call_123");
    assert_eq!(output["output"], "file body");
    assert!(
        input
            .iter()
            .filter(|item| item["type"] == "message")
            .all(|item| !item["content"].as_array().unwrap().is_empty()),
        "空の content を持つ message 項目を送らない"
    );
}

#[test]
fn compaction_blob_round_trip_preserves_bytes_and_message_order() {
    use crate::responses_replay::{ResolvedResponsesScope, ResponsesAccount, ResponsesDialect};
    use crate::wire::responses::{ResponsesRequestOptions, to_wire_request_with_scope};
    let mut request = request();
    let scope = ResolvedResponsesScope::resolve(
        &request,
        ResponsesDialect::Codex,
        Some("p"),
        "https://example.test/v1/responses",
        ResponsesAccount::Codex {
            identity: "account".into(),
        },
    );
    let blob = "opaque+/=\n暗号文";
    request.messages[1].content = vec![
        ContentBlock::Text {
            text: "before".into(),
        },
        ContentBlock::Compaction {
            encrypted_content: blob.into(),
            origin: Some(crate::CompactionOrigin::from_scope(&scope)),
        },
        ContentBlock::Text {
            text: "after".into(),
        },
    ];
    let restored: ChatRequest =
        serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
    assert_eq!(restored, request);
    let options = ResponsesRequestOptions {
        dialect: ResponsesDialect::Codex,
        prompt_cache_key: None,
        codex_model: None,
    };
    let wire =
        serde_json::to_value(to_wire_request_with_scope(&restored, &options, &scope).unwrap())
            .unwrap();
    assert_eq!(wire["input"][0]["role"], "developer");
    assert_eq!(wire["input"][1]["content"][0]["text"], "before");
    // A blob that carries no origin (saved before origins existed) is refused before any wire exists.
    let mut unmarked = restored.clone();
    unmarked.messages[1].content[1] = ContentBlock::Compaction {
        encrypted_content: blob.into(),
        origin: None,
    };
    assert!(matches!(
        to_wire_request_with_scope(&unmarked, &options, &scope),
        Err(crate::ProviderError::ResponsesScopeChanged { .. })
    ));
    assert_eq!(
        wire["input"][2],
        json!({"type":"compaction", "encrypted_content":blob})
    );
    assert_eq!(wire["input"][3]["content"][0]["text"], "after");
    assert_eq!(
        serde_json::to_value(to_wire_request_with_scope(&request, &options, &scope).unwrap())
            .unwrap(),
        wire
    );
}

#[test]
fn compaction_trigger_is_the_only_change_and_is_last() {
    let request = request();
    let mut expected = serde_json::to_value(to_wire_request(&request)).unwrap();
    expected["input"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"compaction_trigger"}));
    assert_eq!(
        serde_json::to_value(super::to_wire_compaction_request(&request)).unwrap(),
        expected
    );
}

#[test]
fn tool_result_images_are_sent_as_input_images_after_the_call_output() {
    let mut canonical = request();
    canonical.messages.push(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call_1".to_string(),
            name: "read".to_string(),
            input: json!({"path": "shot.png"}),
        }],
    });
    canonical.messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: "call_1".to_string(),
            content: vec![
                crate::message::ToolResultContent::Text {
                    text: "Image shot.png".to_string(),
                },
                crate::message::ToolResultContent::Image {
                    media_type: "image/png".to_string(),
                    data: "iVBORw0K".to_string(),
                    source: Some("/w/shot.png".to_string()),
                },
            ],
            is_error: false,
        }],
    });

    let value = serde_json::to_value(to_wire_request(&canonical)).unwrap();
    let input = value["input"].as_array().unwrap();
    let output = input
        .iter()
        .position(|item| item["type"] == "function_call_output")
        .unwrap();

    assert!(
        !input[output]["output"]
            .as_str()
            .unwrap()
            .contains("iVBORw0K")
    );
    let images = &input[output + 1];
    assert_eq!(images["role"], "user");
    assert!(images["content"].as_array().unwrap().iter().any(|part| {
        part["type"] == "input_image" && part["image_url"] == "data:image/png;base64,iVBORw0K"
    }));
    assert!(!value.to_string().contains("/w/shot.png"));
}
