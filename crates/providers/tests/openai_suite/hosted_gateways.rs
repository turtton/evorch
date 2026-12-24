//! OpenCode Go and Neuralwatt over the shared Chat Completions client: routes, headers
//! and authenticated model discovery, against a loopback mock only.

use std::time::Duration;

use futures_util::StreamExt;
use providers::provider::openai_compatible::OpenAiCompatibleClient;
use providers::{
    ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient,
    ProviderError, Role,
};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const KEY: &str = "fixture-gateway-key";
const COMPLETION: &str = r#"{"id":"c1","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;
const STREAM: &str = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1,\"total_tokens\":4}}\n\ndata: [DONE]\n\n";

fn request(run_id: Option<&str>) -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: "gateway-model".into(),
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }],
        tools: Vec::new(),
        temperature: None,
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: run_id.map(|run_id| ObservationContext {
            run_id: run_id.into(),
            purpose: Default::default(),
            turn: None,
            attempts: None,
            cache_observation: None,
            reasoning_pin: None,
        }),
        access_program: None,
    }
}

fn header(request: &Request, name: &str) -> Option<String> {
    request
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

async fn chat_server(route: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(COMPLETION),
        )
        .mount(&server)
        .await;
    server
}

fn go(server: &MockServer) -> OpenAiCompatibleClient {
    OpenAiCompatibleClient::opencode_go(
        &format!("{}/inference/go/", server.uri()),
        Duration::from_secs(5),
        None,
    )
    .unwrap()
}

fn neuralwatt(server: &MockServer) -> OpenAiCompatibleClient {
    OpenAiCompatibleClient::neuralwatt(
        &format!("{}/v1/", server.uri()),
        Duration::from_secs(5),
        None,
    )
    .unwrap()
}

#[tokio::test]
async fn opencode_go_chat_uses_the_gateway_route_and_a_session_per_run() {
    let server = chat_server("/inference/go/openai/v1/chat/completions").await;
    let client = go(&server);
    let auth = ProviderAuth::new(KEY);

    for run in [Some("run-a"), Some("run-a"), Some("run-b"), None, Some("")] {
        client.send(&auth, &request(run)).await.unwrap();
    }

    let requests = server.received_requests().await.unwrap();
    let sessions: Vec<_> = requests
        .iter()
        .map(|request| header(request, "x-opencode-session"))
        .collect();
    assert_eq!(sessions[0], sessions[1], "one run keeps one session");
    assert!(sessions[0].is_some());
    assert_ne!(sessions[0], sessions[2], "another run has its own session");
    assert_eq!(sessions[3], None, "no run, no session");
    assert_eq!(sessions[4], None, "an empty run ID names no run");
    for request in &requests {
        assert_eq!(
            header(request, "authorization").as_deref(),
            Some("Bearer fixture-gateway-key")
        );
        assert!(
            header(request, "user-agent").is_some_and(|agent| agent.starts_with("evorch/")),
            "Go asks external harnesses to identify themselves"
        );
        assert_eq!(header(request, "x-nw-tools-opt-out"), None);
    }
}

#[tokio::test]
async fn opencode_go_stream_carries_the_same_headers() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/inference/go/openai/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(STREAM),
        )
        .mount(&server)
        .await;
    let client = go(&server);

    let mut stream = client
        .stream(&ProviderAuth::new(KEY), &request(Some("run-a")))
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(header(&requests[0], "x-opencode-session").is_some());
    assert!(header(&requests[0], "user-agent").is_some_and(|agent| agent.starts_with("evorch/")));
}

#[tokio::test]
async fn neuralwatt_chat_opts_out_of_hosted_tools_only_for_chat() {
    let server = chat_server("/v1/chat/completions").await;
    let client = neuralwatt(&server);

    client
        .send(&ProviderAuth::new(KEY), &request(Some("run-a")))
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        header(&requests[0], "x-nw-tools-opt-out").as_deref(),
        Some("true")
    );
    assert_eq!(header(&requests[0], "x-opencode-session"), None);
    assert_eq!(
        header(&requests[0], "authorization").as_deref(),
        Some("Bearer fixture-gateway-key")
    );
}

#[tokio::test]
async fn neuralwatt_stream_opts_out_and_other_providers_never_see_either_header() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(STREAM),
        )
        .mount(&server)
        .await;
    let auth = ProviderAuth::new(KEY);
    let generic = OpenAiCompatibleClient::new(
        server.uri(),
        "openai-compatible",
        Duration::from_secs(5),
        None,
    )
    .unwrap();
    for client in [neuralwatt(&server), generic] {
        let mut stream = client.stream(&auth, &request(Some("run-a"))).await.unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }

    let requests = server.received_requests().await.unwrap();
    let opt_out: Vec<_> = requests
        .iter()
        .map(|request| header(request, "x-nw-tools-opt-out"))
        .collect();
    assert_eq!(opt_out, [Some("true".to_owned()), None]);
    assert!(
        requests
            .iter()
            .all(|request| header(request, "x-opencode-session").is_none())
    );
}

#[tokio::test]
async fn opencode_go_lists_only_chat_models_and_tolerates_bare_entries() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/inference/go/v1/models"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"object": "list", "data": [
                {"id": "kimi-k3", "type": "chat"},
                {"id": "text-embedding-3-small", "type": "embedding"},
                {"id": "gpt-6-luna-decision", "type": "decision"},
                {"id": "bare-entry"}
            ]})),
        )
        .mount(&server)
        .await;

    let models = go(&server).list_models(&ProviderAuth::new(KEY)).await;

    assert_eq!(
        models.unwrap(),
        Some(vec!["kimi-k3".to_owned(), "bare-entry".to_owned()])
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        header(&requests[0], "authorization").as_deref(),
        Some("Bearer fixture-gateway-key")
    );
}

#[tokio::test]
async fn neuralwatt_lists_only_text_models() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list", "scope": "customer",
            "data": [
                {"id": "nw-small", "metadata": {"capabilities": {"tools": true}}},
                {"id": "embed-1", "metadata": {"capabilities": {"task": "embed"}}},
                {"id": "decide-1", "metadata": {"capabilities": {"task": "decision"}}},
                {"id": "no-metadata"}
            ]
        })))
        .mount(&server)
        .await;

    let models = neuralwatt(&server)
        .list_models(&ProviderAuth::new(KEY))
        .await;

    assert_eq!(
        models.unwrap(),
        Some(vec!["nw-small".to_owned(), "no-metadata".to_owned()])
    );
}

#[tokio::test]
async fn a_rejected_listing_is_reported_and_never_retried_elsewhere() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401).set_body_string("secret-body"))
        .mount(&server)
        .await;

    let error = go(&server)
        .list_models(&ProviderAuth::new(KEY))
        .await
        .unwrap_err();

    assert!(matches!(error, ProviderError::Http { status: 401, .. }));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn only_the_neuralwatt_client_offers_hosted_web_search() {
    let server = MockServer::start().await;
    let generic = OpenAiCompatibleClient::new(
        server.uri(),
        "openai-compatible",
        Duration::from_secs(5),
        None,
    )
    .unwrap();

    assert!(neuralwatt(&server).hosted_web_search().is_some());
    assert!(go(&server).hosted_web_search().is_none());
    assert!(generic.hosted_web_search().is_none());
    assert_eq!(
        generic.list_models(&ProviderAuth::new(KEY)).await.unwrap(),
        None,
        "a generic endpoint keeps the legacy catalog adapter"
    );
}

#[tokio::test]
async fn neuralwatt_energy_comments_are_not_counted_as_token_usage() {
    let body = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n: energy {\"energy_joules\":1234,\"prompt_tokens\":999,\"completion_tokens\":999}\n\ndata: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1,\"total_tokens\":4}}\n\n: cost {\"cost_usd\":0.5}\n\ndata: [DONE]\n\n";
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let events: Vec<_> = neuralwatt(&server)
        .stream(&ProviderAuth::new(KEY), &request(Some("run-a")))
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();

    let completed: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            providers::StreamEvent::Completed { response } => Some(response.usage),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 1);
    assert_eq!(
        (completed[0].input_tokens, completed[0].output_tokens),
        (3, 1)
    );
}
