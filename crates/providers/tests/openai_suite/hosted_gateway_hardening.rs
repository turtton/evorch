//! What a hosted gateway must not do with a key, a redirect, an error body or a missing
//! usage block. Loopback mocks only; no key is real.

use std::sync::Arc;
use std::time::Duration;

use event_bus::{DiagnosticEvent, EventBus, EventKind, ProviderEvent, UsageEvent};
use futures_util::StreamExt;
use providers::provider::openai_compatible::OpenAiCompatibleClient;
use providers::{
    ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient,
    ProviderError, Role, StreamEvent,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "fixture-gateway-key";
const SECRET: &str = "SYNTHETIC-SECRET-d41d8cd98f00";

const NO_USAGE: &str = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
const ZERO_USAGE: &str = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":0,\"completion_tokens\":0,\"total_tokens\":0}}\n\ndata: [DONE]\n\n";

fn request() -> ChatRequest {
    ChatRequest {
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
        observation: Some(ObservationContext {
            run_id: "run-a".into(),
            purpose: Default::default(),
            turn: None,
            attempts: None,
        }),
    }
}

/// The three clients the shared Chat Completions code serves, over one mock server.
fn clients(
    server: &MockServer,
    bus: Option<Arc<EventBus>>,
) -> Vec<(&'static str, OpenAiCompatibleClient, String)> {
    let timeout = Duration::from_secs(5);
    vec![
        (
            "opencode-go",
            OpenAiCompatibleClient::opencode_go(
                &format!("{}/inference/go", server.uri()),
                timeout,
                bus.clone(),
            )
            .unwrap(),
            "/inference/go/openai/v1/chat/completions".into(),
        ),
        (
            "neuralwatt",
            OpenAiCompatibleClient::neuralwatt(
                &format!("{}/v1", server.uri()),
                timeout,
                bus.clone(),
            )
            .unwrap(),
            "/v1/chat/completions".into(),
        ),
        (
            "generic",
            OpenAiCompatibleClient::new(
                format!("{}/generic", server.uri()),
                "generic",
                timeout,
                bus,
            )
            .unwrap(),
            "/generic/chat/completions".into(),
        ),
    ]
}

async fn drain(client: &OpenAiCompatibleClient) -> providers::ChatResponse {
    let events: Vec<_> = client
        .stream(&ProviderAuth::new(KEY), &request())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    events
        .into_iter()
        .find_map(|event| match event.unwrap() {
            StreamEvent::Completed { response } => Some(response),
            _ => None,
        })
        .expect("the stream completes")
}

// Given: a stream that ends without any usage chunk, and one that reports an explicit zero
// When: each gateway completes it
// Then: only the missing one is unreported (no Usage event, no cache observation, a
//       diagnostic), the explicit zero is a reported zero, and a generic endpoint is unchanged
#[tokio::test]
async fn a_gateway_stream_without_usage_is_unreported_and_an_explicit_zero_is_not() {
    for (body, reported_by_gateway) in [(NO_USAGE, false), (ZERO_USAGE, true)] {
        let server = MockServer::start().await;
        let bus = Arc::new(EventBus::new(64));
        let mut events = bus.subscribe();
        for (_, _, route) in clients(&server, None) {
            Mock::given(method("POST"))
                .and(path(route))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(body),
                )
                .mount(&server)
                .await;
        }
        for (name, client, _) in clients(&server, Some(bus.clone())) {
            let response = drain(&client).await;
            let expected = reported_by_gateway || name == "generic";
            assert_eq!(response.usage_reported, expected, "{name} {body}");
            assert_eq!(response.usage.input_tokens, 0, "{name}");
            let seen: Vec<_> = events.drain_pending_snapshot();
            let usage_events = seen
                .iter()
                .filter(|event| matches!(event.kind, EventKind::Usage(UsageEvent::Usage { .. })))
                .count();
            assert_eq!(usage_events, usize::from(expected), "{name}: Usage events");
            let completed: Vec<_> = seen
                .iter()
                .filter_map(|event| match &event.kind {
                    EventKind::Provider(ProviderEvent::RequestCompleted {
                        usage_reported, ..
                    }) => Some(*usage_reported),
                    _ => None,
                })
                .collect();
            assert_eq!(completed, [expected], "{name}: RequestCompleted");
            let missing = seen
                .iter()
                .filter(|event| {
                    matches!(&event.kind, EventKind::Diagnostic(DiagnosticEvent { code, .. })
                        if code == event_bus::event::diagnostic_codes::PROVIDER_USAGE_MISSING)
                })
                .count();
            assert_eq!(
                missing,
                usize::from(!expected),
                "{name}: missing diagnostic"
            );
        }
    }
}

// Given: a gateway that answers every route with a redirect to another server
// When: a chat, a stream and a listing are sent with a key
// Then: the redirect is an error and the target never receives a single request
#[tokio::test]
async fn a_gateway_never_follows_a_redirect_with_its_key() {
    let target = MockServer::start().await;
    let gateway = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("location", format!("{}/stolen", target.uri())),
        )
        .mount(&gateway)
        .await;
    let auth = ProviderAuth::new(KEY);

    for (name, client, _) in clients(&gateway, None).into_iter().take(2) {
        let sent = client.send(&auth, &request()).await.unwrap_err();
        assert!(
            matches!(sent, ProviderError::Http { status: 307, .. }),
            "{name}: {sent:?}"
        );
        let streamed = client
            .stream(&auth, &request())
            .await
            .err()
            .expect("stream is refused");
        assert!(
            matches!(streamed, ProviderError::Http { status: 307, .. }),
            "{name}: {streamed:?}"
        );
        assert!(client.list_models(&auth).await.is_err(), "{name}");
    }

    assert_eq!(target.received_requests().await.unwrap().len(), 0);
}

// Given: a model listing that fails with a body, a URL or a parser excerpt carrying a secret
// When: each gateway lists models
// Then: the error keeps the status and kind but none of the text, so no diagnostic can carry it
#[tokio::test]
async fn a_failed_listing_never_carries_response_text() {
    let cases: Vec<(&str, ResponseTemplate)> = vec![
        (
            "401 body",
            ResponseTemplate::new(401).set_body_string(SECRET),
        ),
        (
            "500 body",
            ResponseTemplate::new(500).set_body_string(format!("{{\"error\":\"{SECRET}\"}}")),
        ),
        (
            "wrong shape",
            ResponseTemplate::new(200).set_body_string(format!("{{\"data\":\"{SECRET}\"}}")),
        ),
        (
            "not json",
            ResponseTemplate::new(200).set_body_string(SECRET),
        ),
    ];
    for (case, response) in cases {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(response)
            .mount(&server)
            .await;
        for (name, client, _) in clients(&server, None).into_iter().take(2) {
            let error = client
                .list_models(&ProviderAuth::new(KEY))
                .await
                .expect_err(case);
            let text = format!("{error} {error:?}");
            assert!(!text.contains(SECRET), "{name} {case}: {text}");
            assert!(!text.contains(&server.uri()), "{name} {case}: {text}");
            assert!(!text.contains(KEY), "{name} {case}: {text}");
        }
    }
}
