//! What a hosted gateway must not do with a key, a redirect, an error body or a missing
//! usage block. Loopback mocks only; no key is real.

use std::sync::Arc;
use std::time::Duration;

use event_bus::{DiagnosticEvent, EventBus, EventKind, ProviderEvent, UsageEvent};
use futures_util::StreamExt;
use providers::provider::openai_compatible::OpenAiCompatibleClient;
use providers::{
    AttemptLog, AttemptOutcome, ChatRequest, ContentBlock, FinishReason, Message,
    ObservationContext, ProviderAuth, ProviderClient, ProviderError, Role, StreamEvent,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "fixture-gateway-key";
const SECRET: &str = "SYNTHETIC-SECRET-d41d8cd98f00";

const NO_USAGE: &str = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
const ZERO_USAGE: &str = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":0,\"completion_tokens\":0,\"total_tokens\":0}}\n\ndata: [DONE]\n\n";

fn request() -> ChatRequest {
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
        observation: Some(ObservationContext {
            run_id: "run-a".into(),
            purpose: Default::default(),
            turn: None,
            attempts: None,
            cache_observation: None,
            reasoning_pin: None,
        }),
        access_program: None,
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

fn leaks(error: &ProviderError, server: &MockServer) -> Option<String> {
    let text = format!("{error} {error:?}");
    [SECRET, KEY, server.uri().as_str()]
        .into_iter()
        .find(|secret| text.contains(secret))
        .map(|secret| format!("{secret} in {text}"))
}

// Given: a chat that fails with a body, a stream error event or a malformed answer, each
//        carrying a secret and the gateway's URL
// When: each gateway sends it, once through send and once through stream
// Then: the failure keeps its status and its Retry-After, none of its text reaches the error
//       or any event on the bus, and the classes callers branch on survive: a context window
//       that is too small, an overloaded server, a rejected output format
#[tokio::test]
async fn a_failed_chat_keeps_its_meaning_but_never_its_text() {
    let body = |code: &str| {
        format!("{{\"error\":{{\"code\":\"{code}\",\"message\":\"{SECRET} {KEY}\"}}}}")
    };
    let failing: Vec<(&str, ResponseTemplate)> = vec![
        ("401", ResponseTemplate::new(401).set_body_string(SECRET)),
        ("500", ResponseTemplate::new(500).set_body_string(body("boom"))),
        (
            "400 context",
            ResponseTemplate::new(400).set_body_string(body("context_length_exceeded")),
        ),
        (
            "400 overloaded",
            ResponseTemplate::new(400).set_body_string(body("server_is_overloaded")),
        ),
        (
            "400 output format",
            ResponseTemplate::new(400).set_body_string(format!(
                "{{\"error\":{{\"code\":\"unsupported_parameter\",\"param\":\"response_format\",\"message\":\"{SECRET} is not supported\"}}}}"
            )),
        ),
        (
            "429",
            ResponseTemplate::new(429)
                .insert_header("retry-after", "7")
                .set_body_string(SECRET),
        ),
    ];
    for (case, response) in failing {
        let server = MockServer::start().await;
        let bus = Arc::new(EventBus::new(128));
        let mut events = bus.subscribe();
        for (_, _, route) in clients(&server, None) {
            Mock::given(method("POST"))
                .and(path(route))
                .respond_with(response.clone())
                .mount(&server)
                .await;
        }
        for (name, client, _) in clients(&server, Some(bus.clone())).into_iter().take(2) {
            let auth = ProviderAuth::new(KEY);
            let sent = client.send(&auth, &request()).await.unwrap_err();
            let streamed = client
                .stream(&auth, &request())
                .await
                .err()
                .expect("a refused stream is an error");
            for error in [&sent, &streamed] {
                assert_eq!(leaks(error, &server), None, "{name} {case}");
                match case {
                    "401" | "500" => assert!(matches!(
                        error,
                        ProviderError::Http { status, .. } if status.to_string() == case
                    )),
                    "400 context" => assert!(error.is_context_window_exceeded(), "{name}"),
                    "400 overloaded" => {
                        assert!(providers::retry::is_retryable(error), "{name}");
                    }
                    "400 output format" => {
                        assert!(error.is_structured_output_unsupported(), "{name}");
                    }
                    _ => assert!(matches!(
                        error,
                        ProviderError::RateLimited { retry_after: Some(wait) }
                            if *wait == Duration::from_secs(7)
                    )),
                }
            }
            for event in events.drain_pending_snapshot() {
                let text = format!("{:?}", event.kind);
                assert!(
                    ![SECRET, KEY, server.uri().as_str()]
                        .iter()
                        .any(|secret| text.contains(secret)),
                    "{name} {case}: {text}"
                );
            }
        }
    }
}

// Given: an answer that is not a chat response, a stream error event, a stream that is cut
//        off and a gateway that cannot be reached
// When: each gateway receives it
// Then: the error says only that, with no excerpt of the answer and no URL
#[tokio::test]
async fn a_malformed_or_broken_chat_answer_never_carries_its_excerpt_or_url() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = MockServer::start().await;
    let stream_error =
        format!("data: {{\"error\":{{\"message\":\"{SECRET} {KEY}\"}}}}\n\ndata: [DONE]\n\n");
    let cases: Vec<(&str, String, bool)> = vec![
        (
            "wrong shape",
            format!("{{\"id\":\"c\",\"choices\":\"{SECRET}\"}}"),
            false,
        ),
        ("not json", format!("<html>{SECRET}</html>"), false),
        ("stream error event", stream_error, true),
    ];
    for (case, answer, streaming) in cases {
        server.reset().await;
        for (_, _, route) in clients(&server, None) {
            Mock::given(method("POST"))
                .and(path(route))
                .respond_with(if streaming {
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(answer.clone())
                } else {
                    ResponseTemplate::new(200).set_body_string(answer.clone())
                })
                .mount(&server)
                .await;
        }
        for (name, client, _) in clients(&server, None).into_iter().take(2) {
            let auth = ProviderAuth::new(KEY);
            let error = if streaming {
                client
                    .stream(&auth, &request())
                    .await
                    .unwrap()
                    .collect::<Vec<_>>()
                    .await
                    .into_iter()
                    .find_map(Result::err)
                    .expect("the error event fails the stream")
            } else {
                client.send(&auth, &request()).await.unwrap_err()
            };
            assert_eq!(leaks(&error, &server), None, "{name} {case}");
        }
    }

    // A stream cut off in the body, and a gateway nobody listens on.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = vec![0; 16384];
            let _ = socket.read(&mut buffer).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 100000\r\n\r\ndata: {\"id\":",
                )
                .await;
            let _ = socket.shutdown().await;
        }
    });
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_address = closed.local_addr().unwrap();
    drop(closed);
    let timeout = Duration::from_secs(5);
    for (name, base, cut) in [
        ("cut", format!("http://{address}"), true),
        ("unreachable", format!("http://{closed_address}"), false),
    ] {
        for client in [
            OpenAiCompatibleClient::opencode_go(&base, timeout, None).unwrap(),
            OpenAiCompatibleClient::neuralwatt(&base, timeout, None).unwrap(),
        ] {
            let auth = ProviderAuth::new(KEY);
            let mut errors = vec![];
            if cut {
                let items = client
                    .stream(&auth, &request())
                    .await
                    .unwrap()
                    .collect::<Vec<_>>()
                    .await;
                errors.extend(items.into_iter().filter_map(Result::err));
                errors.push(client.send(&auth, &request()).await.unwrap_err());
            } else {
                errors.push(client.send(&auth, &request()).await.unwrap_err());
                errors.push(client.stream(&auth, &request()).await.err().unwrap());
            }
            assert!(!errors.is_empty(), "{name}");
            for error in errors {
                let text = format!("{error} {error:?}");
                assert!(!text.contains(&address.to_string()), "{name}: {text}");
                assert!(
                    !text.contains(&closed_address.to_string()),
                    "{name}: {text}"
                );
                assert!(!text.contains("127.0.0.1"), "{name}: {text}");
                assert!(!text.contains(KEY), "{name}: {text}");
            }
        }
    }
}

const JSON_NO_USAGE: &str = r#"{"id":"c1","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
const JSON_WITH_USAGE: &str = r#"{"id":"c1","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;

// Given: a non-streaming chat (as /btw sends) answered without a usage block, and one with it
// When: each gateway completes it
// Then: the gateway answer is a success whose usage is unreported (no Usage event, no cache
//       observation, a diagnostic), a reported usage is counted once, and a generic endpoint
//       still rejects a response without usage
#[tokio::test]
async fn a_gateway_chat_without_usage_succeeds_unreported_and_a_generic_endpoint_still_fails() {
    for (body, has_usage) in [(JSON_NO_USAGE, false), (JSON_WITH_USAGE, true)] {
        let server = MockServer::start().await;
        let bus = Arc::new(EventBus::new(64));
        let mut events = bus.subscribe();
        for (_, _, route) in clients(&server, None) {
            Mock::given(method("POST"))
                .and(path(route))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "application/json")
                        .set_body_string(body),
                )
                .mount(&server)
                .await;
        }
        for (name, client, _) in clients(&server, Some(bus.clone())) {
            let result = client.send(&ProviderAuth::new(KEY), &request()).await;
            let seen = events.drain_pending_snapshot();
            let count = |wanted: fn(&EventKind) -> bool| {
                seen.iter().filter(|event| wanted(&event.kind)).count()
            };
            if name == "generic" && !has_usage {
                assert!(
                    matches!(result, Err(ProviderError::InvalidJson { .. })),
                    "{name}: {result:?}"
                );
                continue;
            }
            let response = result.unwrap_or_else(|error| panic!("{name}: {error:?}"));
            assert_eq!(response.usage_reported, has_usage, "{name}");
            assert_eq!(
                response.usage.input_tokens,
                if has_usage { 5 } else { 0 },
                "{name}"
            );
            assert_eq!(
                count(|kind| matches!(kind, EventKind::Usage(UsageEvent::Usage { .. }))),
                usize::from(has_usage),
                "{name}: Usage events"
            );
            let completed: Vec<_> = seen
                .iter()
                .filter_map(|event| match &event.kind {
                    EventKind::Provider(ProviderEvent::RequestCompleted {
                        usage_reported, ..
                    }) => Some(*usage_reported),
                    _ => None,
                })
                .collect();
            assert_eq!(completed, [has_usage], "{name}: RequestCompleted");
            assert_eq!(
                count(
                    |kind| matches!(kind, EventKind::Diagnostic(DiagnosticEvent { code, .. })
                    if code == event_bus::event::diagnostic_codes::PROVIDER_USAGE_MISSING)
                ),
                usize::from(!has_usage),
                "{name}: missing diagnostic"
            );
        }
    }
}

// Sentinels are deliberately not key-shaped: a redactor cannot hide them, only a fixed label can.
const UPSTREAM_REASON: &str = "UPSTREAM_REASON_958";
const UPSTREAM_CALL: &str = "UPSTREAM_CALL_958";
const UPSTREAM_TOOL: &str = "UPSTREAM_TOOL_958";
const PRIVATE_ARGS: &str = "PRIVATE_ARG_958";

fn request_with_log(log: &AttemptLog) -> ChatRequest {
    let mut request = request();
    request.observation.as_mut().unwrap().attempts = Some(log.clone());
    request
}

/// The completed finish-reason label on the bus and in the attempt log for one request.
fn completed_labels(
    events: &mut event_bus::EventReceiver,
    log: &AttemptLog,
) -> (Vec<String>, Vec<String>) {
    let on_bus = events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted { finish_reason, .. }) => {
                Some(finish_reason)
            }
            _ => None,
        })
        .collect();
    let in_log = log
        .snapshot()
        .into_iter()
        .filter_map(|record| match record.outcome {
            AttemptOutcome::Completed { finish_reason } => Some(finish_reason),
            _ => None,
        })
        .collect();
    (on_bus, in_log)
}

fn sse_body(chunks: &[String]) -> String {
    let mut body: String = chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect();
    body.push_str("data: [DONE]\n\n");
    body
}

async fn mount_all(server: &MockServer, content_type: &str, body: &str) {
    for (_, _, route) in clients(server, None) {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", content_type)
                    .set_body_string(body),
            )
            .mount(server)
            .await;
    }
}

// Given: a gateway or generic endpoint that ends a send or a stream with an unknown finish reason
// When: the attempt completes
// Then: the event and the attempt log both say `other` and never the upstream text, while the
//       caller still receives the original reason
#[tokio::test]
async fn an_unknown_finish_reason_is_observed_as_other_but_returned_as_sent() {
    let json = format!(
        r#"{{"id":"c1","choices":[{{"index":0,"message":{{"role":"assistant","content":"ok"}},"finish_reason":"{UPSTREAM_REASON}"}}],"usage":{{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}}}"#
    );
    let sse = sse_body(&[
        format!(
            r#"{{"id":"c1","choices":[{{"index":0,"delta":{{"role":"assistant","content":"ok"}},"finish_reason":"{UPSTREAM_REASON}"}}]}}"#
        ),
        r#"{"id":"c1","choices":[],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#
            .to_string(),
    ]);
    for (streaming, content_type, body) in [
        (false, "application/json", json),
        (true, "text/event-stream", sse),
    ] {
        let server = MockServer::start().await;
        mount_all(&server, content_type, &body).await;
        let bus = Arc::new(EventBus::new(64));
        let mut events = bus.subscribe();
        for (name, client, _) in clients(&server, Some(bus.clone())) {
            let log = AttemptLog::default();
            let auth = ProviderAuth::new(KEY);
            let response = if streaming {
                let collected: Vec<_> = client
                    .stream(&auth, &request_with_log(&log))
                    .await
                    .unwrap()
                    .collect()
                    .await;
                collected
                    .into_iter()
                    .find_map(|event| match event.unwrap() {
                        StreamEvent::Completed { response } => Some(response),
                        _ => None,
                    })
                    .expect("the stream completes")
            } else {
                client.send(&auth, &request_with_log(&log)).await.unwrap()
            };
            assert_eq!(
                response.finish_reason,
                FinishReason::Other(UPSTREAM_REASON.into()),
                "{name} streaming={streaming}: the caller keeps the original reason"
            );
            let (on_bus, in_log) = completed_labels(&mut events, &log);
            assert_eq!(on_bus, ["other"], "{name} streaming={streaming}: event");
            assert_eq!(
                in_log,
                ["other"],
                "{name} streaming={streaming}: attempt log"
            );
        }
    }
}

// Given: a stream whose tool call has an upstream id and name and arguments that are not JSON
// When: a gateway or generic endpoint completes it
// Then: the single malformed-arguments diagnostic carries no id, name or arguments text but keeps
//       the length, digest and local request id, and the caller still gets the call and its id
#[tokio::test]
async fn a_malformed_tool_call_diagnostic_carries_no_upstream_identifier() {
    let call = serde_json::json!({
        "id": "c1",
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{
            "index": 0,
            "id": UPSTREAM_CALL,
            "type": "function",
            "function": {"name": UPSTREAM_TOOL, "arguments": format!("{{\"{PRIVATE_ARGS}\": ")},
        }]}, "finish_reason": "tool_calls"}],
    });
    let body = sse_body(&[
        call.to_string(),
        r#"{"id":"c1","choices":[],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#
            .to_string(),
    ]);
    let server = MockServer::start().await;
    mount_all(&server, "text/event-stream", &body).await;
    let bus = Arc::new(EventBus::new(64));
    let mut events = bus.subscribe();
    for (name, client, _) in clients(&server, Some(bus.clone())) {
        let response = drain(&client).await;
        assert!(
            matches!(
                &response.message.content[..],
                [ContentBlock::ToolUse { id, name: tool, .. }]
                    if id == UPSTREAM_CALL && tool == UPSTREAM_TOOL
            ),
            "{name}: the caller keeps the call: {:?}",
            response.message.content
        );
        let diagnostics: Vec<DiagnosticEvent> = events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Diagnostic(diagnostic)
                    if diagnostic.code
                        == event_bus::event::diagnostic_codes::TOOL_ARGUMENTS_MALFORMED =>
                {
                    Some(diagnostic)
                }
                _ => None,
            })
            .collect();
        assert_eq!(diagnostics.len(), 1, "{name}");
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.call_id, None, "{name}");
        for sentinel in [UPSTREAM_CALL, UPSTREAM_TOOL, PRIVATE_ARGS] {
            assert!(
                !format!("{diagnostic:?}").contains(sentinel),
                "{name}: {sentinel} leaked: {diagnostic:?}"
            );
        }
        for kept in ["request_id=", "arguments_len=", "arguments_sha256="] {
            assert!(
                diagnostic.detail.contains(kept),
                "{name}: {}",
                diagnostic.detail
            );
        }
    }
}
