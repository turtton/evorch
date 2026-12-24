//! API-key Anthropic requests carry the selected reasoning effort only when the Models API says
//! the model supports it, and are refused before sending otherwise.
#[allow(dead_code)]
#[path = "../support/claude_models.rs"]
mod models;
#[allow(dead_code)]
#[path = "../support/mod.rs"]
mod support;

use futures_util::StreamExt;
use providers::provider::anthropic::{AnthropicClient, AnthropicConfig};
use providers::{
    ChatRequest, ContentBlock, Message, ProviderAuth, ProviderClient, ProviderError, Role,
};
use serde_json::{Value, json};
use support::{fixture, json_response, sse_response};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer};

fn request(model: &str, effort: Option<&str>) -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: model.to_owned(),
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "hello".into(),
            }],
        }],
        tools: Vec::new(),
        temperature: None,
        max_tokens: Some(8192),
        reasoning_effort: effort.map(str::to_owned),
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    }
}

fn client(server: &MockServer) -> AnthropicClient {
    AnthropicClient::new(AnthropicConfig {
        base_url: server.uri(),
        ..Default::default()
    })
    .unwrap()
}

/// The models of the fixtures every test below lists.
fn listed() -> Vec<Value> {
    vec![
        models::adaptive("claude-sonnet-4-6"),
        models::adaptive_xhigh("claude-opus-4-7"),
        models::always_thinking("claude-fable-5-2"),
        models::always_thinking("claude-fable-5-2-20261017"),
        models::always_thinking("claude-opus-5-5"),
        models::always_thinking("claude-mythos-preview"),
        models::manual_effort("claude-opus-4-5-20251101"),
        models::manual("claude-sonnet-4-5"),
        models::adaptive_xhigh("claude-sonnet-5-6"),
        models::adaptive_xhigh("claude-opus-5-6"),
    ]
}

async fn server_with(models: &[Value]) -> MockServer {
    let server = MockServer::start().await;
    models::mount_models(&server, models).await;
    Mock::given(method("POST"))
        .respond_with(json_response(200, &fixture("anthropic", "send_text.json")))
        .mount(&server)
        .await;
    server
}

/// Sends one non-streaming request against a server that lists the fixture models, and returns
/// the result, the wire body of the one inference request (if any) and whether it had a beta header.
async fn send(request: &ChatRequest) -> (Result<(), ProviderError>, Option<(Value, bool)>) {
    let server = server_with(&listed()).await;
    let result = client(&server)
        .send(&ProviderAuth::new("sk-ant-test"), request)
        .await
        .map(|_| ());
    let posts = models::received(&server, "POST").await;
    assert!(posts.len() <= 1);
    let sent = posts.first().map(|post| {
        (
            serde_json::from_slice(&post.body).unwrap(),
            post.headers.contains_key("anthropic-beta"),
        )
    });
    (result, sent)
}

async fn sent(request: &ChatRequest) -> (Value, bool) {
    let (result, sent) = send(request).await;
    result.unwrap_or_else(|error| panic!("{}: {error}", request.model));
    sent.expect("one inference request")
}

fn refusal(result: Result<(), ProviderError>) -> String {
    match result {
        Err(ProviderError::Request(text)) => text,
        other => panic!("a refusal was expected: {other:?}"),
    }
}

// Given: models the Models API describes as supporting effort
// When: an explicit effort is selected
// Then: the wire carries the thinking mode and effort exactly, without the Claude Code betas;
//       the 5.6 models are served by what the API says, not by a table
#[tokio::test]
async fn supported_effort_is_sent_without_beta_headers() {
    let adaptive = json!({"type": "adaptive", "display": "summarized"});
    for (model, effort, thinking, output_config) in [
        (
            "claude-sonnet-4-6",
            "high",
            adaptive.clone(),
            Some(json!({"effort": "high"})),
        ),
        (
            "claude-opus-4-7",
            "xhigh",
            adaptive.clone(),
            Some(json!({"effort": "xhigh"})),
        ),
        (
            "claude-fable-5-2",
            "xhigh",
            adaptive.clone(),
            Some(json!({"effort": "xhigh"})),
        ),
        (
            "claude-fable-5-2-20261017",
            "max",
            adaptive.clone(),
            Some(json!({"effort": "max"})),
        ),
        (
            "claude-sonnet-5-6",
            "xhigh",
            adaptive.clone(),
            Some(json!({"effort": "xhigh"})),
        ),
        (
            "claude-opus-5-6",
            "max",
            adaptive.clone(),
            Some(json!({"effort": "max"})),
        ),
        (
            "claude-opus-4-5-20251101",
            "medium",
            json!({"type": "enabled", "budget_tokens": 4096}),
            Some(json!({"effort": "medium"})),
        ),
        (
            "claude-sonnet-4-6",
            "none",
            json!({"type": "disabled"}),
            None,
        ),
    ] {
        let (body, has_beta) = sent(&request(model, Some(effort))).await;
        assert_eq!(body["thinking"], thinking, "{model} {effort}");
        assert_eq!(
            body.get("output_config").cloned(),
            output_config,
            "{model} {effort}"
        );
        assert!(body.get("context_management").is_none(), "{model}");
        assert!(
            !has_beta,
            "{model} must not require an anthropic-beta header"
        );
    }
}

// Given: the same supported selection / When: the request is streamed, also with `none` and a
//        custom temperature
// Then: the streaming wire carries the same controls as the non-streaming one; thinking turned
//       off keeps the caller's temperature
#[tokio::test]
async fn supported_effort_is_sent_on_streaming_requests() {
    for (effort, temperature, thinking, output_config, expected_temperature) in [
        (
            "medium",
            None,
            json!({"type": "adaptive", "display": "summarized"}),
            Some(json!({"effort": "medium"})),
            None,
        ),
        (
            "none",
            Some(0.2),
            json!({"type": "disabled"}),
            None,
            Some(0.2),
        ),
    ] {
        let server = MockServer::start().await;
        models::mount_models(&server, &listed()).await;
        Mock::given(method("POST"))
            .respond_with(sse_response(&fixture("anthropic", "stream_text.sse")))
            .mount(&server)
            .await;
        let mut input = request("claude-sonnet-4-6", Some(effort));
        input.temperature = temperature;
        let events = client(&server)
            .stream(&ProviderAuth::new("sk-ant-test"), &input)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(Result::is_ok));
        let body = &models::posted(&server).await[0];
        assert_eq!(body["stream"], true);
        assert_eq!(body["thinking"], thinking, "{effort}");
        assert_eq!(
            body.get("output_config").cloned(),
            output_config,
            "{effort}"
        );
        assert_eq!(
            body.get("temperature").and_then(Value::as_f64),
            expected_temperature,
            "{effort}"
        );
    }
}

// Given: no effort / When: the request is built
// Then: no reasoning field and the caller's temperature are untouched, with one listing and one send
#[tokio::test]
async fn unspecified_effort_keeps_the_default_wire() {
    for model in ["claude-sonnet-4-6", "claude-opus-4-7", "claude-sonnet-4-5"] {
        let server = server_with(&listed()).await;
        let mut input = request(model, None);
        input.temperature = Some(0.2);
        client(&server)
            .send(&ProviderAuth::new("sk-ant-test"), &input)
            .await
            .unwrap();
        assert_eq!(models::received(&server, "GET").await.len(), 1, "{model}");
        let body = &models::posted(&server).await[0];
        for field in ["thinking", "output_config", "context_management"] {
            assert!(body.get(field).is_none(), "{model} must not send {field}");
        }
        assert_eq!(body["temperature"], 0.2);
    }
    // Neither an effort nor a temperature: the capabilities are not needed and not fetched.
    let server = server_with(&listed()).await;
    client(&server)
        .send(
            &ProviderAuth::new("sk-ant-test"),
            &request("claude-sonnet-4-6", None),
        )
        .await
        .unwrap();
    assert!(models::received(&server, "GET").await.is_empty());
}

// Given: models or efforts the Models API does not support, or does not describe
// When: an explicit effort is selected
// Then: the request is refused before sending, with the reason; no inference request is made
#[tokio::test]
async fn unsupported_model_or_effort_is_refused_before_sending() {
    for (model, effort, max_tokens, expected) in [
        (
            "some-gateway/claude",
            "high",
            8192,
            "no capability data for some-gateway/claude (/v1/models did not list it; levels unknown)",
        ),
        (
            "claude-sonnet-4-6",
            "xhigh",
            8192,
            "is not supported by claude-sonnet-4-6 (Models API supports: none|low|medium|high|max)",
        ),
        (
            "claude-sonnet-4-5",
            "max",
            8192,
            "is not supported by claude-sonnet-4-5 (Models API supports: none)",
        ),
        (
            "claude-sonnet-4-5",
            "low",
            8192,
            "is not supported by claude-sonnet-4-5",
        ),
        (
            "claude-mythos-preview",
            "none",
            8192,
            "is not supported by claude-mythos-preview",
        ),
        (
            "claude-opus-4-5-20251101",
            "max",
            8192,
            "is not supported by claude-opus-4-5-20251101",
        ),
        (
            "claude-opus-4-5-20251101",
            "high",
            1024,
            "needs max_tokens above 1024 on claude-opus-4-5-20251101 (now 1024)",
        ),
    ] {
        let mut input = request(model, Some(effort));
        input.max_tokens = Some(max_tokens);
        input.temperature = Some(1.0);
        let (result, sent) = send(&input).await;
        let text = refusal(result);
        assert!(text.contains(expected), "{model} {effort}: {text}");
        assert!(text.contains("To continue,"), "{text}");
        assert!(sent.is_none(), "{model} {effort}: nothing is sent");
    }
}

// Given: thinking is enabled / When: a custom temperature is requested
// Then: only the default temperature is allowed, mirroring the Anthropic API rule.
#[tokio::test]
async fn enabled_thinking_requires_the_default_temperature() {
    let mut input = request("claude-sonnet-4-6", Some("high"));
    input.temperature = Some(0.2);
    assert!(refusal(send(&input).await.0).contains("default temperature"));
    input.temperature = Some(1.0);
    let (body, _) = sent(&input).await;
    assert!(body.get("temperature").is_none());
}

// Given: a model that always thinks (Fable 5.2, Opus 5.5) / When: no effort is selected
// Then: a custom temperature is rejected before sending, the default one is omitted, and a
// model that can switch thinking off keeps the caller's temperature.
#[tokio::test]
async fn always_thinking_models_require_the_default_temperature_without_an_effort() {
    for model in [
        "claude-fable-5-2",
        "claude-fable-5-2-20261017",
        "claude-opus-5-5",
    ] {
        let mut input = request(model, None);
        input.temperature = Some(0.2);
        assert!(
            refusal(send(&input).await.0).contains("default temperature"),
            "{model}"
        );
        input.temperature = Some(1.0);
        let (body, _) = sent(&input).await;
        assert!(body.get("temperature").is_none(), "{model}");
        for field in ["thinking", "output_config", "context_management"] {
            assert!(body.get(field).is_none(), "{model}: {field}");
        }
    }
    let mut input = request("claude-opus-4-7", None);
    input.temperature = Some(0.2);
    let (body, _) = sent(&input).await;
    assert_eq!(body["temperature"], 0.2);
}

// Given: a model the API does not describe and an unspecified effort / When: a temperature is set
// Then: the request is sent as given
#[tokio::test]
async fn a_model_nothing_is_known_of_is_sent_as_given_without_an_effort() {
    let mut input = request("some-gateway/claude", None);
    input.temperature = Some(0.2);
    let (body, _) = sent(&input).await;
    assert_eq!(body["temperature"], 0.2);
    assert!(body.get("thinking").is_none());
}

// Given: settings that thinking or an always-thinking model cannot carry, efforts the API does not
//        support (formerly dropped silently), and settings that are sent
// When: the client is asked before and after its capabilities are known and the same request is then sent
// Then: before they are known it answers nothing; afterwards it refuses exactly when the send does,
//       with the send's own text, and a refusal makes no inference request
#[tokio::test]
async fn anthropic_generation_refusal_is_exactly_the_send_refusal() {
    // (model, effort, temperature, max_tokens, refused)
    let rows: [(&str, Option<&str>, Option<f64>, Option<u64>, bool); 14] = [
        (
            "claude-sonnet-4-6",
            Some("high"),
            Some(0.2),
            Some(8192),
            true,
        ),
        (
            "claude-sonnet-4-6",
            Some("high"),
            Some(1.0),
            Some(8192),
            false,
        ),
        ("claude-fable-5-2", None, Some(0.2), Some(8192), true),
        ("claude-opus-5-5", None, Some(0.2), Some(8192), true),
        ("claude-opus-4-7", None, Some(0.2), Some(8192), false),
        ("claude-sonnet-4-5", Some("low"), Some(0.2), None, true),
        ("claude-sonnet-4-6", Some("high"), None, Some(8192), false),
        (
            "some-gateway/claude",
            Some("high"),
            Some(0.2),
            Some(8192),
            true,
        ),
        (
            "claude-sonnet-4-6",
            Some("xhigh"),
            Some(0.2),
            Some(8192),
            true,
        ),
        (
            "claude-sonnet-4-5",
            Some("max"),
            Some(0.2),
            Some(8192),
            true,
        ),
        (
            "claude-mythos-preview",
            Some("none"),
            None,
            Some(8192),
            true,
        ),
        (
            "claude-opus-4-5-20251101",
            Some("low"),
            Some(0.2),
            Some(1024),
            true,
        ),
        (
            "claude-sonnet-4-6",
            Some("none"),
            Some(0.2),
            Some(8192),
            false,
        ),
        ("claude-opus-4-7", None, None, None, false),
    ];
    for (model, effort, temperature, max_tokens, refused) in rows {
        let mut input = request(model, effort);
        input.temperature = temperature;
        input.max_tokens = max_tokens;
        let server = server_with(&listed()).await;
        let client = client(&server);
        let auth = ProviderAuth::new("sk-ant-test");
        let case = format!("{model} {effort:?} {temperature:?} {max_tokens:?}");
        let judges = effort.is_some() || temperature.is_some();
        assert_eq!(
            client.generation_refusal(&input),
            None,
            "{case}: nothing is known yet"
        );
        // The composition's verification lists the models first; that is what makes it known.
        client.list_models(&auth).await.unwrap();
        let asked = client.generation_refusal(&input);
        assert_eq!(asked.is_some(), refused && judges, "{case}");
        let sent = client.send(&auth, &input).await;
        let posts = models::received(&server, "POST").await.len();
        if let Some(reason) = asked {
            let Err(ProviderError::Request(text)) = sent else {
                panic!("{case}: the send must refuse too");
            };
            assert_eq!(reason, text, "{case}");
            assert_eq!(posts, 0, "{case}");
        } else {
            sent.unwrap_or_else(|error| panic!("{case}: {error}"));
            assert_eq!(posts, 1, "{case}");
        }
    }
}
