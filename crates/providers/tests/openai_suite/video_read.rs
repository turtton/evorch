//! Native `video_read` over real HTTP: a declared request, its replayed history, the clients
//! that cannot carry it and the histories that must never leave.

#[allow(dead_code)]
#[path = "../support/codex.rs"]
mod codex_support;

use std::time::Duration;

use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use providers::message::video::{self, METADATA_CALL, READ_CALL};
use providers::provider::anthropic::{AnthropicClient, AnthropicConfig};
use providers::provider::claude::{ClaudeClient, ClaudeOAuthConfig, InMemoryClaudeTokenStore};
use providers::provider::openai::{OpenAiClient, OpenAiConfig};
use providers::provider::openai_compatible::OpenAiCompatibleClient;
use providers::{
    ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient,
    ProviderError, Role,
};
use serde_json::{Value, json};
use wiremock::MockServer;

const MODEL: &str = "gpt-6.3-astra";
const TIMEOUT: Duration = Duration::from_secs(5);
const MP4_ID: &str = "v1-0123456789abcdef";

fn message(value: Value) -> Message {
    serde_json::from_value(value).unwrap()
}

fn metadata_item(call_id: &str) -> Value {
    json!({"type":"video_metadata_call","id":format!("vmc_{call_id}"),"call_id":call_id,
        "execution":"client","video_id":MP4_ID,"status":"completed"})
}

fn read_item(call_id: &str) -> Value {
    json!({"type":"video_read_call","id":format!("vrc_{call_id}"),"call_id":call_id,
        "execution":"client","video_id":MP4_ID,"start_seconds":0,"end_seconds":1,
        "modalities":["frames"],"frames":{"fps":2},"compression":0.05,"status":"completed"})
}

fn request(messages: Vec<Message>, declared: bool) -> ChatRequest {
    let mut request: ChatRequest = serde_json::from_value(json!({
        "model": MODEL,
        "messages": [{"role":"system","content":[{"type":"text","text":"Read videos with video_read."}]}],
        "tools": [{"name":"read","description":"Read a file.","input_schema":{"type":"object"}}]
    }))
    .unwrap();
    request.messages.extend(messages);
    if declared {
        request.tools.push(video::declaration());
    }
    request.observation = Some(ObservationContext {
        run_id: "run-video".into(),
        ..Default::default()
    });
    request
}

fn opening() -> Vec<Message> {
    vec![
        message(
            json!({"role":"user","content":[{"type":"text","text":"What happens in /w/clip.mp4?"}]}),
        ),
        message(json!({"role":"assistant","content":[
            {"type":"tool_use","id":"call_read","name":"read","input":{"path":"/w/clip.mp4"}}]})),
        message(
            json!({"role":"user","content":[{"type":"tool_result","tool_call_id":"call_read","is_error":false,
            "content":[{"type":"text","text":"Video /w/clip.mp4 (video/mp4, 1.0 s, 320x180). Audio is not provided."},
                {"type":"video","video_id":MP4_ID,"media_type":"video/mp4","source":"/w/clip.mp4"}]}]}),
        ),
    ]
}

fn answered(call: &ContentBlock, content: Value) -> [Message; 2] {
    let ContentBlock::ToolUse { id, .. } = call else {
        panic!("a tool use: {call:?}")
    };
    [
        Message {
            role: Role::Assistant,
            content: vec![call.clone()],
        },
        message(json!({"role":"user","content":[
            {"type":"tool_result","tool_call_id":id,"is_error":false,"content":content}]})),
    ]
}

fn openai_client(server: &StreamingMockOpenAi) -> OpenAiClient {
    OpenAiClient::new(OpenAiConfig {
        base_url: server.base_url(),
        timeout: TIMEOUT,
        event_bus: None,
    })
    .unwrap()
}

fn auth() -> ProviderAuth {
    ProviderAuth::new("sk-video")
}

fn only_tool_use(response: &providers::ChatResponse) -> ContentBlock {
    let uses: Vec<_> = response
        .message
        .content
        .iter()
        .filter(|block| matches!(block, ContentBlock::ToolUse { .. }))
        .collect();
    assert_eq!(uses.len(), 1, "{:?}", response.message);
    uses[0].clone()
}

#[tokio::test]
async fn a_native_video_conversation_round_trips_and_keeps_its_prefix() {
    let server = StreamingMockOpenAi::spawn_with_prompt_cache(vec![
        ScriptedResponse::video_call("resp_1", MODEL, 0, metadata_item("call_md")),
        ScriptedResponse::video_call("resp_2", MODEL, 0, read_item("call_vr")),
        ScriptedResponse::text_stream("resp_3", MODEL, ["It is a short clip."])
            .with_text_output_index(0),
        ScriptedResponse::text_stream("resp_4", MODEL, ["Yes, it has no audio."])
            .with_text_output_index(0),
    ]);
    let client = openai_client(&server);
    let first = request(opening(), true);
    let response = client.send(&auth(), &first).await.unwrap();
    let metadata_call = only_tool_use(&response);
    assert!(
        matches!(&metadata_call, ContentBlock::ToolUse { name, input, id }
        if name == METADATA_CALL && *input == metadata_item("call_md") && id == "call_md")
    );

    let mut messages = opening();
    messages.extend(answered(
        &metadata_call,
        json!([{"type":"text","text":
            r#"{"duration_seconds":1.0,"width":320,"height":180,"source_fps":2.0,"has_audio":false}"#}]),
    ));
    let response = client
        .send(&auth(), &request(messages.clone(), true))
        .await
        .unwrap();
    let read_call = only_tool_use(&response);
    assert!(matches!(&read_call, ContentBlock::ToolUse { name, .. } if name == READ_CALL));
    assert!(
        response.usage.cache_read_tokens > 0,
        "the second turn reuses the first prefix"
    );

    messages.extend(answered(
        &read_call,
        json!([
            {"type":"text","text":r#"{"frames":[{"timestamp_seconds":0.0},{"timestamp_seconds":0.5}]}"#},
            {"type":"image","media_type":"image/jpeg","data":"/9j/AAAA"},
            {"type":"image","media_type":"image/jpeg","data":"/9j/BBBB"}]),
    ));
    let response = client
        .send(&auth(), &request(messages.clone(), true))
        .await
        .unwrap();
    assert!(response.usage.cache_read_tokens > 0);

    // An ordinary follow-up turn: the whole previous input, frames included, is reused.
    let previous_input = response.usage.input_tokens;
    messages.push(response.message.clone());
    messages.push(message(
        json!({"role":"user","content":[{"type":"text","text":"Does it have sound?"}]}),
    ));
    let follow_up = client
        .send(&auth(), &request(messages, true))
        .await
        .unwrap();
    assert!(
        follow_up.usage.cache_read_tokens >= previous_input,
        "the follow-up reuses the previous turn's whole input: {} < {previous_input}",
        follow_up.usage.cache_read_tokens
    );

    let bodies: Vec<Value> = server
        .recorded_requests()
        .into_iter()
        .map(|request| request.body)
        .collect();
    assert_eq!(bodies.len(), 4);
    for pair in bodies.windows(2) {
        assert_append_only(CacheProtocol::Codex, &pair[0], &pair[1]).unwrap();
    }
    // Independent of the helper: the follow-up keeps every setting and the whole previous input.
    let (before, after) = (&bodies[2], &bodies[3]);
    for key in [
        "model",
        "instructions",
        "tools",
        "prompt_cache_key",
        "tool_choice",
        "parallel_tool_calls",
        "include",
    ] {
        assert_eq!(before.get(key), after.get(key), "{key} is unchanged");
    }
    assert_eq!(
        before["prompt_cache_key"], "run-video",
        "the affinity key is the run"
    );
    let (old, new) = (
        before["input"].as_array().unwrap(),
        after["input"].as_array().unwrap(),
    );
    assert!(new.len() > old.len());
    assert_eq!(
        new[..old.len()],
        old[..],
        "the sent input is a prefix of the follow-up"
    );
    assert_eq!(new.last().unwrap()["role"], "user");
    let types = |body: &Value| -> Vec<String> {
        body["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap_or("?").to_owned())
            .collect()
    };
    assert_eq!(
        types(&bodies[2]),
        [
            "message",
            "function_call",
            "function_call_output",
            "message",
            "video_metadata_call",
            "video_metadata_call_output",
            "video_read_call",
            "video_read_call_output"
        ]
    );
    assert_eq!(
        bodies[2]["tools"].as_array().unwrap().last().unwrap(),
        &json!({"type":"video_read","execution":"client"})
    );
    let frames = &bodies[2]["input"][7]["output"]["frames"];
    assert_eq!(frames[1]["image_url"], "data:image/jpeg;base64,/9j/BBBB");
}

#[tokio::test]
async fn an_invalid_declared_history_is_refused_before_any_http_request() {
    let server = StreamingMockOpenAi::spawn(vec![]);
    let client = openai_client(&server);
    let call = |id: &str| {
        message(json!({"role":"assistant","content":[
            {"type":"tool_use","id":id,"name":READ_CALL,"input":read_item(id)}]}))
    };
    let result = |id: &str, role: &str| {
        message(
            json!({"role":role,"content":[{"type":"tool_result","tool_call_id":id,
            "is_error":false,"content":[{"type":"text","text":"x"}]}]}),
        )
    };
    let mut forged = call("c1");
    forged.content[0] = ContentBlock::ToolUse {
        id: "c1".into(),
        name: READ_CALL.into(),
        input: json!({"type":"video_read_call","call_id":"c1","execution":"server","video_id":"v"}),
    };
    let cases = vec![
        ("unanswered", vec![call("c1")], "unanswered_call"),
        (
            "twice",
            vec![call("c1"), result("c1", "user"), result("c1", "user")],
            "duplicate_result",
        ),
        (
            "system result",
            vec![call("c1"), result("c1", "system")],
            "malformed",
        ),
        (
            "forged item",
            vec![forged, result("c1", "user")],
            "malformed",
        ),
        (
            "user call",
            vec![result("c1", "user"), call("c1")],
            "malformed",
        ),
    ];
    for (label, messages, code) in cases {
        let error = client
            .send(&auth(), &request(messages, true))
            .await
            .unwrap_err();
        let ProviderError::Request(detail) = &error else {
            panic!("{label}: {error:?}");
        };
        assert!(
            detail.starts_with(&format!("video_read: {code}")),
            "{label}: {detail}"
        );
    }
    assert_eq!(server.recorded_requests().len(), 0);
}

fn declared_request() -> ChatRequest {
    request(
        vec![message(
            json!({"role":"user","content":[{"type":"text","text":"hi"}]}),
        )],
        true,
    )
}

fn assert_declaration_unsupported(label: &str, error: &ProviderError) {
    assert_eq!(
        *error,
        ProviderError::Request("video_read: declaration_unsupported".into()),
        "{label}"
    );
}

#[tokio::test]
async fn clients_that_cannot_read_video_refuse_the_declaration_before_anything_leaves() {
    let server = MockServer::start().await;
    let request = declared_request();

    let anthropic = AnthropicClient::new(AnthropicConfig {
        base_url: server.uri(),
        timeout: TIMEOUT,
        event_bus: None,
    })
    .unwrap();
    let compatible = OpenAiCompatibleClient::new(server.uri(), "contract", TIMEOUT, None).unwrap();
    let store = std::sync::Arc::new(InMemoryClaudeTokenStore::new());
    let claude = ClaudeClient::new(
        AnthropicConfig {
            base_url: server.uri(),
            ..Default::default()
        },
        store,
    )
    .unwrap()
    .with_oauth_config(ClaudeOAuthConfig {
        token_url: format!("{}/token", server.uri()),
        ..Default::default()
    })
    .unwrap();
    let clients: Vec<(&str, &dyn ProviderClient)> = vec![
        ("anthropic", &anthropic),
        ("openai-compatible", &compatible),
        ("claude", &claude),
    ];
    for (label, client) in clients {
        assert_declaration_unsupported(label, &client.send(&auth(), &request).await.unwrap_err());
        match client.stream(&auth(), &request).await {
            Err(error) => assert_declaration_unsupported(label, &error),
            Ok(_) => panic!("{label} streamed a declared request"),
        }
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn codex_refuses_the_declaration_with_a_cold_catalog_before_authentication() {
    let server = MockServer::start().await;
    // The stored token expired long ago: a client that authenticated before it refused would
    // reach the mock token endpoint (and rewrite the record) to refresh it.
    let store = std::sync::Arc::new(codex_support::MemStore::new());
    store.put(&codex_support::record_json(
        "https://auth.openai.com",
        "expired-access",
        "refresh",
        1,
    ));
    let client = codex_support::client(&server, store.clone());
    let request = declared_request();
    assert_declaration_unsupported(
        "codex send",
        &client.send(&auth(), &request).await.unwrap_err(),
    );
    match client.stream(&auth(), &request).await {
        Err(error) => assert_declaration_unsupported("codex stream", &error),
        Ok(_) => panic!("codex streamed a declared request"),
    }
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        0,
        "neither the catalog, the token endpoint nor responses was asked"
    );
    assert_eq!(store.writes(), 0, "the expired record was not refreshed");
}
