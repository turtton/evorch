//! Claude API-key wire and cost-sensitive prompt contracts.
use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
use providers::provider::anthropic::{AnthropicClient, AnthropicConfig};
use providers::{ChatRequest, ProviderAuth, ProviderClient};
use serde_json::{Value, json};
use std::sync::Arc;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

#[allow(dead_code)]
#[path = "support/claude_models.rs"]
mod models;

fn request() -> ChatRequest {
    serde_json::from_value(json!({ "model": "claude-test", "max_tokens": 1024,
        "messages": [{"role":"system", "content":[{"type":"text", "text":"stable instructions".repeat(100)}]},
            {"role":"user", "content":[{"type":"text", "text":"Read 東京 report"}]}],
        "observation": {"run_id":"claude-cache-run"},
        "tools": [{"name":"read", "description":"Read report", "input_schema":{"type":"object",
            "properties":{"path":{"type":"string"},"byte_offset":{"type":"integer","minimum":0}},
            "required":["path"],"additionalProperties":false}},
            {"name":"search", "description":"Search", "input_schema":{"type":"object"}}] })).unwrap()
}
fn config(server: &MockServer) -> AnthropicConfig {
    AnthropicConfig {
        base_url: server.uri(),
        ..Default::default()
    }
}
fn send_response() -> Value {
    json!({"role":"assistant", "content":[{"type":"text", "text":"ok"}],
    "stop_reason":"end_turn", "usage":{"input_tokens":10,"output_tokens":1} })
}

#[tokio::test]
async fn adaptive_reasoning_is_model_validated_on_the_api_key_wire() {
    let server = MockServer::start().await;
    models::mount_models(&server, &[models::adaptive("claude-sonnet-4-6")]).await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(send_response()))
        .expect(1)
        .mount(&server)
        .await;
    let mut input = request();
    input.model = "claude-sonnet-4-6".into();
    input.reasoning_effort = Some("high".into());
    let auth = ProviderAuth::new("fixture-token");
    let api = AnthropicClient::new(config(&server)).unwrap();
    api.send(&auth, &input).await.unwrap();
    let captured = models::received(&server, "POST").await;
    // API-key requests carry the thinking/effort mapping but none of the Claude Code
    // transport: no context_management beta, beta header, or CLI identity.
    let api_body: Value = serde_json::from_slice(&captured[0].body).unwrap();
    assert_eq!(
        api_body["thinking"],
        json!({"type":"adaptive","display":"summarized"})
    );
    assert_eq!(api_body["output_config"], json!({"effort":"high"}));
    assert!(api_body.get("context_management").is_none());
    assert!(!captured[0].headers.contains_key("anthropic-beta"));
    assert!(
        !captured[0]
            .headers
            .contains_key("x-stainless-package-version")
    );
}

// Given: Claude Fable 5.2, a thinking-required xhigh model, including a dated snapshot
// When: xhigh is sent over the API-key transport
// Then: the wire carries adaptive thinking and the effort, and no context_management or beta
// header; an unrecognised snapshot is not listed by the Models API, so it is refused before
// sending and makes no inference request.
#[tokio::test]
async fn fable_5_2_xhigh_reaches_the_api_key_wire() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(send_response()))
        .expect(2)
        .mount(&server)
        .await;
    models::mount_models(
        &server,
        &[
            models::always_thinking("claude-fable-5-2"),
            models::always_thinking("claude-fable-5-2-20261017"),
        ],
    )
    .await;
    let auth = ProviderAuth::new("fixture-token");
    let api = AnthropicClient::new(config(&server)).unwrap();
    let mut input = request();
    input.reasoning_effort = Some("xhigh".into());
    for model in ["claude-fable-5-2", "claude-fable-5-2-20261017"] {
        input.model = model.into();
        api.send(&auth, &input).await.unwrap();
    }
    // An unrecognised suffix is not a Fable 5.2 snapshot: the Models API does not list it.
    input.model = "claude-fable-5-2-custom".into();
    let refused = api.send(&auth, &input).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("no capability data for claude-fable-5-2-custom"),
        "{refused}"
    );

    let captured = models::received(&server, "POST").await;
    assert_eq!(captured.len(), 2);
    for sent in &captured[..2] {
        let api_body: Value = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(
            api_body["thinking"],
            json!({"type":"adaptive","display":"summarized"})
        );
        assert_eq!(api_body["output_config"], json!({"effort":"xhigh"}));
        assert!(api_body.get("context_management").is_none());
        assert!(!sent.headers.contains_key("anthropic-beta"));
    }
}

#[tokio::test]
async fn api_key_tool_surface_roundtrips_without_changing_requests() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(|_: &Request| {
            ResponseTemplate::new(200).set_body_json(json!({
                "role":"assistant", "stop_reason":"tool_use",
                "content":[
                    {"type":"tool_use","id":"read-call", "name":"read",
                        "input":json!({"path":"report","byte_offset":7})},
                    {"type":"tool_use","id":"write-call", "name":"write",
                        "input":json!({"path":"output","content":"file_path stays in text"})},
                    {"type":"tool_use","id":"custom-call", "name":"inspect_run",
                        "input":{"path":"canonical-custom-path","nested":{"file_path":"unchanged"}}}
                ], "usage":{"input_tokens":10,"output_tokens":5}
            }))
        })
        .expect(1)
        .mount(&server)
        .await;
    let mut input = request();
    input.tools.extend(serde_json::from_value::<Vec<providers::ToolSpec>>(json!([
        {"name":"write","description":"Write content","input_schema":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"],"additionalProperties":false}},
        {"name":"inspect_run","description":"Inspect run","input_schema":{"type":"object","properties":{"path":{"type":"string"},"nested":{"type":"object","properties":{"file_path":{"type":"string"}}}}}},
        {"name":"Read","description":"A custom tool named Read","input_schema":{"type":"object"}},
        {"name":"mcp__evorch__inspect_run","description":"An existing MCP-looking tool","input_schema":{"type":"object"}}
    ])).unwrap());
    let original = serde_json::to_value(&input).unwrap();
    let auth = ProviderAuth::new("fixture-key");
    let api = AnthropicClient::new(config(&server)).unwrap();
    let api_response = api.send(&auth, &input).await.unwrap();
    let names: Vec<_> = api_response
        .message
        .content
        .iter()
        .filter_map(|block| match block {
            providers::ContentBlock::ToolUse { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["read", "write", "inspect_run"]);
    assert_eq!(serde_json::to_value(&input).unwrap(), original);
    let captured = server.received_requests().await.unwrap();
    let api_body: Value = serde_json::from_slice(&captured[0].body).unwrap();
    for tool in &input.tools {
        let api_tool = api_body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["name"] == tool.name)
            .unwrap();
        assert_eq!(api_tool["input_schema"], tool.input_schema);
        assert_eq!(api_tool["description"], tool.description);
    }
    assert_eq!(
        api_body["system"][0]["text"],
        "stable instructions".repeat(100)
    );
    assert!(api_body.get("metadata").is_none());
    assert!(!captured[0].headers.contains_key("authorization"));
    assert_eq!(captured[0].headers["x-api-key"], "fixture-key");
}

#[tokio::test]
async fn claude_api_model_discovery_uses_the_key_and_pagination() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("x-api-key", "api-secret"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"claude-key"},{"id":"claude-haiku-4-5-20251001"},{"id":"claude-unrecognized-4-5-20251001"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = AnthropicClient::new(config(&server)).unwrap();
    assert_eq!(
        client
            .list_models(&ProviderAuth::new("api-secret"))
            .await
            .unwrap()
            .unwrap(),
        [
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            "claude-key",
            "claude-unrecognized-4-5-20251001"
        ]
    );
    server.reset().await;
    Mock::given(method("GET"))
        .and(header("x-api-key", "api-secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"data":[{"id":"claude-a"}], "has_more":true,"last_id":"claude-a"}),
        ))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(query_param("after_id", "claude-a"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"claude-b"}]})))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        client
            .list_models(&ProviderAuth::new("api-secret"))
            .await
            .unwrap()
            .unwrap(),
        ["claude-a", "claude-b"]
    );
}

#[tokio::test]
async fn api_replays_other_provider_reasoning_without_unsigned_thinking() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(send_response()))
        .expect(2)
        .mount(&server)
        .await;
    let client = AnthropicClient::new(config(&server)).unwrap();
    let mut history = request();
    history.messages.extend(serde_json::from_value::<Vec<providers::Message>>(json!([
        {"role":"assistant","content":[{"type":"reasoning","text":"foreign private reasoning"}]},
        {"role":"user","content":[{"type":"text","text":"continue"}]},
        {"role":"assistant","content":[{"type":"reasoning","text":"foreign mixed reasoning"},{"type":"text","text":"answer"}]},
        {"role":"user","content":[{"type":"text","text":"follow up"}]}
    ])).unwrap());
    client
        .send(&ProviderAuth::new("test-secret"), &history)
        .await
        .unwrap();
    history.messages.extend(
        serde_json::from_value::<Vec<providers::Message>>(json!([
            {"role":"assistant","content":[{"type":"text","text":"ok"}]},
            {"role":"user","content":[{"type":"text","text":"next turn"}]}
        ]))
        .unwrap(),
    );
    client
        .send(&ProviderAuth::new("test-secret"), &history)
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let bodies: Vec<Value> = requests
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    for body in &bodies {
        assert!(!body.to_string().contains("foreign private reasoning"));
        assert!(!body.to_string().contains("foreign mixed reasoning"));
        assert_eq!(
            body["messages"][1]["content"][0]["text"],
            "[Reasoning omitted from replay]"
        );
        assert_eq!(body["messages"][3]["content"][0]["text"], "answer");
        assert!(body["messages"].as_array().unwrap().iter().all(|message| {
            message["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|block| block["type"] != "thinking")
        }));
    }
    assert_append_only(CacheProtocol::Anthropic, &bodies[0], &bodies[1]).unwrap();
}

#[tokio::test]
async fn claude_api_credentials_are_not_forwarded_to_redirect_destinations() {
    let server = MockServer::start().await;
    let destination = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header("Location", destination.uri()))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(307).insert_header("Location", destination.uri()))
        .expect(1)
        .mount(&server)
        .await;
    let client = AnthropicClient::new(config(&server)).unwrap();
    let auth = ProviderAuth::new("credential-sentinel");
    assert!(matches!(
        client.send(&auth, &request()).await,
        Err(providers::ProviderError::Http { status: 307, .. })
    ));
    assert!(matches!(
        client.stream(&auth, &request()).await,
        Err(providers::ProviderError::Http { status: 307, .. })
    ));
    assert!(matches!(
        client.list_models(&auth).await,
        Err(providers::ProviderError::Http { status: 307, .. })
    ));
    assert!(destination.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn request_started_records_the_effort_actually_sent() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(send_response()))
        .expect(1)
        .mount(&server)
        .await;
    models::mount_models(&server, &[models::always_thinking("claude-opus-5-5")]).await;
    let bus = Arc::new(event_bus::EventBus::new(32));
    let mut receiver = bus.subscribe();
    let config = || AnthropicConfig {
        event_bus: Some(bus.clone()),
        ..config(&server)
    };
    let mut input = request();
    input.model = "claude-opus-5-5".into();
    input.reasoning_effort = Some("high".into());
    let auth = ProviderAuth::new("fixture-token");
    AnthropicClient::new(config())
        .unwrap()
        .send(&auth, &input)
        .await
        .unwrap();
    // A model the Models API does not describe is refused before sending: nothing is sent and no
    // request is recorded.
    input.model = "some-gateway/claude".into();
    AnthropicClient::new(config())
        .unwrap()
        .send(&auth, &input)
        .await
        .unwrap_err();

    // Every send has completed, so its RequestStarted is already published.
    let efforts: Vec<_> = receiver
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestStarted {
                reasoning_effort,
                ..
            }) => Some(reasoning_effort),
            _ => None,
        })
        .collect();

    assert_eq!(efforts, [Some("high".to_owned())]);
}
