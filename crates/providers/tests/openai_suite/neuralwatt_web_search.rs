//! Neuralwatt hosted web search (`POST {base}/responses`): what counts as a completed
//! search, which responses ask for the caller's single fallback, and which stay errors.

use std::sync::{Arc, Mutex};

use providers::provider::openai_compatible::OpenAiCompatibleClient;
use providers::{
    HostedWebSearchError, HostedWebSearchRequest, HostedWebSearchResponse, ObservationContext,
    ProviderAuth, ProviderClient, ProviderError, Usage,
};
use serde_json::{Value, json};
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sse(events: impl IntoIterator<Item = Value>) -> String {
    events
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

fn search_call() -> Value {
    json!({"type":"web_search_call", "id":"ws-1", "status":"completed",
    "action":{"type":"search", "query":"latest Rust release", "sources":[
        {"type":"url", "url":"https://rust-lang.org/release"}
    ]}})
}

fn message() -> Value {
    json!({"type":"message", "id":"msg-1", "role":"assistant", "status":"completed", "content":[
        {"type":"output_text", "text":"Rust release details.", "annotations":[
            {"type":"url_citation", "url":"https://docs.rs", "title":"Rust docs"}
        ]}
    ]})
}

fn plain_message() -> Value {
    json!({"type":"message", "id":"msg-1", "role":"assistant", "status":"completed", "content":[
        {"type":"output_text", "text":"See https://example.com for details."}
    ]})
}

fn completed(output: Value) -> Value {
    json!({"type":"response.completed", "response":{
        "id":"resp-nw", "status":"completed", "output":output,
        "usage":{"input_tokens":42,"output_tokens":7,"input_tokens_details":{"cached_tokens":30}}
    }})
}

fn request(usage: Option<Arc<Mutex<Vec<Usage>>>>) -> HostedWebSearchRequest {
    HostedWebSearchRequest {
        model: "nw-small".into(),
        query: "latest Rust release".into(),
        max_results: None,
        reasoning_effort: Some("low".into()),
        observation: Some(ObservationContext {
            attempts: None,
            turn: None,
            run_id: "search-run".into(),
            purpose: event_bus::RequestPurpose::WebSearch,
        }),
        usage_sink: usage.map(|calls| {
            Arc::new(move |usage| calls.lock().unwrap().push(usage))
                as Arc<dyn Fn(Usage) + Send + Sync>
        }),
    }
}

async fn search(
    response: ResponseTemplate,
    usage: Option<Arc<Mutex<Vec<Usage>>>>,
) -> (
    Result<HostedWebSearchResponse, HostedWebSearchError>,
    MockServer,
) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(response)
        .mount(&server)
        .await;
    let client = OpenAiCompatibleClient::neuralwatt(
        &format!("{}/v1", server.uri()),
        Duration::from_secs(5),
        None,
    )
    .unwrap();
    let capability = client.hosted_web_search().expect("Neuralwatt searches");
    assert_eq!(capability.provider_name(), "neuralwatt");
    let result = capability
        .search(&ProviderAuth::new("fixture-nw-key"), &request(usage))
        .await;
    (result, server)
}

fn stream(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

#[tokio::test]
async fn a_completed_search_with_citations_succeeds_with_a_search_only_request() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let events = [
        json!({"type":"response.created","response":{"id":"resp-nw"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":search_call()}),
        json!({"type":"response.output_item.done","output_index":1,"item":message()}),
        completed(json!([search_call(), message()])),
    ];

    let (result, server) = search(stream(sse(events)), Some(calls.clone())).await;

    let response = result.unwrap();
    assert_eq!(response.response_id.as_deref(), Some("resp-nw"));
    assert_eq!(response.text, "Rust release details.");
    assert_eq!(
        response
            .citations
            .iter()
            .map(|c| c.url.as_str())
            .collect::<Vec<_>>(),
        ["https://docs.rs", "https://rust-lang.org/release"]
    );
    assert_eq!(calls.lock().unwrap().len(), 1, "usage is reported once");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(
        request.headers.get("authorization").unwrap(),
        "Bearer fixture-nw-key"
    );
    assert!(request.headers.get("x-nw-tools-opt-out").is_none());
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["model"], "nw-small");
    assert_eq!(body["tools"], json!([{"type": "web_search"}]));
    assert_eq!(body["tool_choice"], "required");
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert!(body.get("previous_response_id").is_none());
    assert_eq!(
        body["input"][0]["content"][0]["text"],
        "latest Rust release"
    );
    assert_eq!(body["input"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn responses_that_are_not_a_compatible_completed_search_ask_for_the_fallback() {
    let incomplete_call = json!({"type":"web_search_call","id":"ws-1","status":"in_progress"});
    let cases: Vec<(&str, ResponseTemplate)> = vec![
        (
            "text only",
            stream(sse([completed(json!([plain_message()]))])),
        ),
        (
            "citation-free search",
            stream(sse([completed(json!([
                json!({"type":"web_search_call","id":"ws-1","status":"completed","action":{"type":"search"}}),
                plain_message()
            ]))])),
        ),
        (
            "unfinished call",
            stream(sse([completed(json!([incomplete_call, message()]))])),
        ),
        (
            "output that cannot be read",
            stream(sse([json!({"type":"response.completed","response":{
                "id":"r","status":"completed","output":"not a list",
                "usage":{"input_tokens":1,"output_tokens":1}}})])),
        ),
        (
            "an unrelated tool call",
            stream(sse([completed(json!([
                json!({"type":"function_call","id":"fc","name":"other"}), message()
            ]))])),
        ),
        (
            "completed without a status",
            stream(sse([json!({"type":"response.completed","response":{
                "id":"r","output":[plain_message()],
                "usage":{"input_tokens":1,"output_tokens":1}}})])),
        ),
        (
            "blank call id",
            stream(sse([completed(json!([
                json!({"type":"web_search_call","id":"  \t","status":"completed","action":{"type":"search"}}),
                message()
            ]))])),
        ),
        (
            "missing call id",
            stream(sse([completed(json!([
                json!({"type":"web_search_call","status":"completed","action":{"type":"search"}}),
                message()
            ]))])),
        ),
        (
            "a long text-only stream",
            stream(sse([completed(json!([json!({"type":"message","id":"m","role":"assistant",
                "status":"completed","content":[{"type":"output_text","text":"x".repeat(100_000)}]})]))])),
        ),
        (
            "unsupported tool status",
            ResponseTemplate::new(400).set_body_json(
                json!({"error":{"code":"unsupported_tool_type","message":"anything","type":"invalid_request_error"}}),
            ),
        ),
        (
            "unsupported tool status with a very long diagnostic",
            ResponseTemplate::new(400).set_body_json(
                json!({"error":{"code":"unsupported_tool_type","message":"x".repeat(100_000)}}),
            ),
        ),
        (
            "unsupported tool status with an unrelated diagnostic",
            ResponseTemplate::new(400).set_body_json(
                json!({"error":{"code":"unsupported_tool_type","message":"bad key","detail":{"a":1}}}),
            ),
        ),
    ];
    for (name, response) in cases {
        let (result, server) = search(response, None).await;
        assert!(
            matches!(result, Err(HostedWebSearchError::Unsupported)),
            "{name}: {result:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1, "{name}");
    }
}

#[tokio::test]
async fn usage_of_a_completed_response_is_kept_when_citations_are_missing() {
    let calls = Arc::new(Mutex::new(Vec::new()));

    let (result, _server) = search(
        stream(sse([completed(json!([plain_message()]))])),
        Some(calls.clone()),
    )
    .await;

    assert!(matches!(result, Err(HostedWebSearchError::Unsupported)));
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn explicit_provider_errors_never_ask_for_the_fallback() {
    let rejected = |status: u16, body: Value| ResponseTemplate::new(status).set_body_json(body);
    let cases: Vec<(&str, ResponseTemplate, u16)> = vec![
        (
            "401",
            rejected(
                401,
                json!({"error":{"code":"invalid_api_key","message":"bad key"}}),
            ),
            401,
        ),
        (
            "403",
            rejected(403, json!({"error":{"code":"forbidden","message":"no"}})),
            403,
        ),
        (
            "model not found",
            rejected(
                404,
                json!({"error":{"code":"model_not_found","message":"no model"}}),
            ),
            404,
        ),
        (
            "400 with the unsupported code only at the top level",
            rejected(
                400,
                json!({"code":"unsupported_tool_type","message":"web_search is not supported"}),
            ),
            400,
        ),
        (
            "other 400 mentioning the tool",
            rejected(
                400,
                json!({"error":{"code":"invalid_request","message":"web_search is not supported"}}),
            ),
            400,
        ),
    ];
    // A 400 beyond the 1 MiB read limit is an ordinary rejection, not an unsupported tool.
    let mut cases = cases;
    cases.push((
        "400 beyond the read limit",
        rejected(
            400,
            json!({"error":{"code":"unsupported_tool_type","message":"x".repeat(1024 * 1024 + 1)}}),
        ),
        400,
    ));
    for (name, response, status) in cases {
        let (result, server) = search(response, None).await;
        match result {
            Err(HostedWebSearchError::Provider(ProviderError::Http { status: seen, body })) => {
                assert_eq!(seen, status, "{name}");
                assert!(!body.contains("bad key"), "{name}: upstream text leaked");
            }
            other => panic!("{name}: {other:?}"),
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1, "{name}");
    }
}

fn sse_event(name: &str, data: &Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

/// Every way a provider can deliver an error object, for each of several error contents.
fn wrapped_errors() -> Vec<(String, ResponseTemplate)> {
    let contents = [
        (
            "auth",
            json!({"code":"invalid_api_key","message":"bad key"}),
        ),
        (
            "model",
            json!({"code":"model_not_found","message":"no model"}),
        ),
        (
            "unsupported tool",
            json!({"code":"unsupported_tool_type","message":"x"}),
        ),
        ("plain", json!({"message":"something broke"})),
        (
            "long",
            json!({"code":"invalid_api_key","message":"y".repeat(100_000)}),
        ),
    ];
    let mut cases = Vec::new();
    for (name, error) in contents {
        let flat = json!({"type":"error","code":error["code"],"message":error["message"]});
        let compatible_completed = completed(json!([search_call(), message()]));
        let wrappings: Vec<(&str, ResponseTemplate)> = vec![
            (
                "JSON body",
                ResponseTemplate::new(200).set_body_json(json!({"error":error})),
            ),
            (
                "event: error",
                stream(sse_event("error", &json!({"error":error}))),
            ),
            ("flat error event", stream(sse([flat]))),
            (
                "event: message",
                stream(sse_event("message", &json!({"error":error}))),
            ),
            ("untyped frame", stream(sse([json!({"error":error})]))),
            (
                "unknown frame",
                stream(sse([json!({"type":"response.mystery","error":error})])),
            ),
            (
                "response.failed",
                stream(sse([
                    json!({"type":"response.failed","response":{"error":error}}),
                ])),
            ),
            (
                "a response that completed with an error",
                stream(sse([json!({"type":"response.completed","response":{
                    "id":"r","status":"completed","error":error,
                    "output":[search_call(), message()],
                    "usage":{"input_tokens":1,"output_tokens":1}}})])),
            ),
            (
                "a response that failed inside completed",
                stream(sse([json!({"type":"response.completed","response":{
                    "id":"r","status":"failed","error":error,"output":[],
                    "usage":{"input_tokens":1,"output_tokens":1}}})])),
            ),
            (
                "an output item with an error",
                stream(sse([completed(json!([
                    search_call(),
                    message(),
                    json!({"type":"message","id":"m2","error":error,"content":[]})
                ]))])),
            ),
            (
                "an output item event with an error",
                stream(sse([
                    json!({"type":"response.output_item.done","output_index":0,
                        "item":{"type":"web_search_call","id":"ws","error":error}}),
                    compatible_completed.clone(),
                ])),
            ),
            (
                "an error frame before a compatible completion",
                stream(sse([json!({"error":error}), compatible_completed])),
            ),
        ];
        for (wrapping, response) in wrappings {
            cases.push((format!("{name} error as {wrapping}"), response));
        }
    }
    cases
}

// Given: an error object of any content, in any shape a provider can deliver one with
//        HTTP 200
// When: the search reads the response
// Then: the search fails as a provider error at once and never asks for the fallback
#[tokio::test]
async fn an_error_in_any_frame_fails_the_search_without_the_fallback() {
    for (name, response) in wrapped_errors() {
        let (result, server) = search(response, None).await;
        assert!(
            matches!(result, Err(HostedWebSearchError::Provider(_))),
            "{name}: {result:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1, "{name}");
    }
}

// Given: successful responses that never deliver an error-free response.completed
// When: the search reads them
// Then: none is the unsupported case, so none reaches the fallback
#[tokio::test]
async fn a_response_without_an_error_free_completion_never_asks_for_the_fallback() {
    let cases: Vec<(&str, ResponseTemplate)> = vec![
        ("empty stream", stream(String::new())),
        (
            "plain JSON body",
            ResponseTemplate::new(200).set_body_json(json!({"output_text": "no search"})),
        ),
        (
            "HTML",
            ResponseTemplate::new(200).set_body_raw("<html>gateway</html>", "text/html"),
        ),
        (
            "ended before completion",
            stream(sse([
                json!({"type":"response.created","response":{"id":"r"}}),
            ])),
        ),
        ("done marker only", stream("data: [DONE]\n\n".into())),
        (
            "incomplete response",
            stream(sse([json!({"type":"response.incomplete","response":{}})])),
        ),
        (
            "text-only deltas without completion",
            stream(sse([
                json!({"type":"response.output_text.delta","delta":"hello"}),
                json!({"type":"response.output_item.done","output_index":0,"item":message()}),
            ])),
        ),
        (
            "completed with a non-completed status",
            stream(sse([json!({"type":"response.completed","response":{
                "id":"r","status":"incomplete","output":[plain_message()],
                "usage":{"input_tokens":1,"output_tokens":1}}})])),
        ),
        (
            "a long body of events that are not a search",
            stream(sse((0..200).map(
                |n| json!({"type":"response.mystery","n":n,"pad":"z".repeat(1000)}),
            ))),
        ),
    ];
    for (name, response) in cases {
        let (result, server) = search(response, None).await;
        assert!(
            matches!(result, Err(HostedWebSearchError::Provider(_))),
            "{name}: {result:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1, "{name}");
    }
}

#[tokio::test]
async fn rate_limits_and_server_errors_surface_as_the_retryable_provider_errors() {
    let (limited, _) = search(ResponseTemplate::new(429), None).await;
    assert!(matches!(
        limited,
        Err(HostedWebSearchError::Provider(
            ProviderError::RateLimited { .. }
        ))
    ));
    let (failed, _) = search(ResponseTemplate::new(503), None).await;
    assert!(matches!(
        failed,
        Err(HostedWebSearchError::Provider(ProviderError::Http {
            status: 503,
            ..
        }))
    ));
}

// Given: a connection that dies after the headers and part of the body
// When: the search is read
// Then: the response was never fully read, so it is a transport error and not a request
//       for the fallback
#[tokio::test]
async fn a_body_that_cannot_be_read_to_the_end_is_not_a_fallback_trigger() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0; 8192];
        let _ = socket.read(&mut buffer).await.unwrap();
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 4096\r\n\r\ndata: {\"type\":\"response.created\"",
            )
            .await
            .unwrap();
        socket.shutdown().await.unwrap();
    });
    let client = OpenAiCompatibleClient::neuralwatt(
        &format!("http://{address}/v1"),
        Duration::from_secs(5),
        None,
    )
    .unwrap();

    let result = client
        .hosted_web_search()
        .unwrap()
        .search(&ProviderAuth::new("fixture-nw-key"), &request(None))
        .await;

    server.await.unwrap();
    assert!(
        matches!(result, Err(HostedWebSearchError::Provider(_))),
        "{result:?}"
    );
}

// Given: a search whose content is rejected after a valid completed usage block
// When: it is observed on the event bus
// Then: the cost is counted once and the failure is recorded as a failure, never as a
//       completed request; a good search is recorded once as completed
#[tokio::test]
async fn usage_is_counted_once_while_a_rejected_search_is_recorded_as_failed() {
    use event_bus::{EventBus, EventKind, ProviderEvent, RequestPurpose, UsageEvent};
    let cases = [
        ("no citations", completed(json!([plain_message()])), false),
        (
            "blank call id",
            completed(json!([
                json!({"type":"web_search_call","id":" ","status":"completed","action":{"type":"search"}}),
                message()
            ])),
            false,
        ),
        (
            "compatible",
            completed(json!([search_call(), message()])),
            true,
        ),
    ];
    for (name, terminal, succeeds) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(stream(sse([terminal])))
            .mount(&server)
            .await;
        let bus = std::sync::Arc::new(EventBus::new(64));
        let mut events = bus.subscribe();
        let client = OpenAiCompatibleClient::neuralwatt(
            &format!("{}/v1", server.uri()),
            Duration::from_secs(5),
            Some(bus),
        )
        .unwrap();
        let sunk = Arc::new(Mutex::new(Vec::new()));

        let result = client
            .hosted_web_search()
            .unwrap()
            .search(
                &ProviderAuth::new("fixture-nw-key"),
                &request(Some(sunk.clone())),
            )
            .await;

        assert_eq!(result.is_ok(), succeeds, "{name}: {result:?}");
        assert_eq!(sunk.lock().unwrap().len(), 1, "{name}: sink");
        let seen = events.drain_pending_snapshot();
        let count =
            |wanted: fn(&EventKind) -> bool| seen.iter().filter(|e| wanted(&e.kind)).count();
        assert_eq!(
            count(|kind| matches!(kind, EventKind::Usage(UsageEvent::Usage { .. }))),
            1,
            "{name}: usage events"
        );
        assert_eq!(
            count(|kind| matches!(
                kind,
                EventKind::Provider(ProviderEvent::RequestCompleted { .. })
            )),
            usize::from(succeeds),
            "{name}: completed"
        );
        assert_eq!(
            count(|kind| matches!(
                kind,
                EventKind::Provider(ProviderEvent::RequestFailed { .. })
            )),
            usize::from(!succeeds),
            "{name}: failed"
        );
        assert!(seen.iter().all(|event| match &event.kind {
            EventKind::Provider(
                ProviderEvent::RequestCompleted { purpose, .. }
                | ProviderEvent::RequestFailed { purpose, .. },
            ) => *purpose == Some(RequestPurpose::WebSearch),
            _ => true,
        }));
    }
}

/// Answers one loopback connection with `reply`, then either holds the connection open
/// (`stall`) or closes it. `sent` fires once the reply has been written and flushed.
async fn serve_once(
    reply: Vec<u8>,
    stall: bool,
    sent: Option<tokio::sync::oneshot::Sender<()>>,
) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0; 8192];
        let _ = socket.read(&mut buffer).await.unwrap();
        socket.write_all(&reply).await.unwrap();
        socket.flush().await.unwrap();
        if let Some(sent) = sent {
            let _ = sent.send(());
        }
        if stall {
            while matches!(socket.read(&mut buffer).await, Ok(n) if n > 0) {}
        } else {
            socket.shutdown().await.unwrap();
        }
    });
    (base, task)
}

async fn search_at(base: &str) -> Result<HostedWebSearchResponse, HostedWebSearchError> {
    let client = OpenAiCompatibleClient::neuralwatt(base, Duration::from_secs(5), None).unwrap();
    client
        .hosted_web_search()
        .unwrap()
        .search(&ProviderAuth::new("fixture-nw-key"), &request(None))
        .await
}

fn http_reply(status: &str, headers: &[&str], body: &str) -> Vec<u8> {
    let mut reply = format!("HTTP/1.1 {status}\r\n");
    for header in headers {
        reply.push_str(header);
        reply.push_str("\r\n");
    }
    reply.push_str(&format!("content-length: {}\r\n\r\n{body}", body.len()));
    reply.into_bytes()
}

// Given: a stream whose last frame is not closed by a blank line, or by a newline at all
// When: the search reads it to the end of the connection
// Then: only frames the stream terminated count, so the response ended without a
//       completion: a provider error, never the fallback (and not a success either)
#[tokio::test]
async fn a_final_frame_without_its_blank_line_was_never_confirmed() {
    let unconfirmed = |output: Value| completed(output).to_string();
    let cases = [
        (
            "text-only completed, newline but no blank line",
            format!("data: {}\n", unconfirmed(json!([plain_message()]))),
        ),
        (
            "text-only completed, no newline",
            format!("data: {}", unconfirmed(json!([plain_message()]))),
        ),
        (
            "compatible completed, newline but no blank line",
            format!("data: {}\n", unconfirmed(json!([search_call(), message()]))),
        ),
        (
            "compatible completed, no newline",
            format!("data: {}", unconfirmed(json!([search_call(), message()]))),
        ),
    ];
    for (name, body) in cases {
        let reply = http_reply("200 OK", &["content-type: text/event-stream"], &body);
        let (base, server) = serve_once(reply, false, None).await;
        let result = search_at(&base).await;
        server.await.unwrap();
        assert!(
            matches!(result, Err(HostedWebSearchError::Provider(_))),
            "{name}: {result:?}"
        );
    }
}

// Given: successful responses whose Content-Type says they are not an event stream, with
//        SSE-looking lines in the body that would otherwise be a text-only completion
// When: the search reads them
// Then: the body is not judged as a stream: a provider error and no fallback; a stream
//       declared as text/event-stream (with a parameter), or with no Content-Type, is read
#[tokio::test]
async fn only_an_event_stream_is_judged_as_one() {
    let looks_like_sse = format!("data: {}\n\n", completed(json!([plain_message()])));
    for content_type in [
        "text/html; charset=utf-8",
        "application/json",
        "text/plain",
        "application/x-ndjson",
    ] {
        let reply = http_reply(
            "200 OK",
            &[&format!("content-type: {content_type}")],
            &looks_like_sse,
        );
        let (base, server) = serve_once(reply, false, None).await;
        let result = search_at(&base).await;
        server.await.unwrap();
        assert!(
            matches!(result, Err(HostedWebSearchError::Provider(_))),
            "{content_type}: {result:?}"
        );
    }

    let compatible = format!("data: {}\n\n", completed(json!([search_call(), message()])));
    for (name, headers) in [
        (
            "event stream with a parameter",
            vec!["content-type: Text/Event-Stream; charset=utf-8"],
        ),
        ("no Content-Type", vec![]),
    ] {
        let reply = http_reply("200 OK", &headers, &compatible);
        let (base, server) = serve_once(reply, false, None).await;
        let result = search_at(&base).await;
        server.await.unwrap();
        assert_eq!(result.unwrap().citations.len(), 2, "{name}");
    }
}

// Given: a completed search whose citations include unsafe URLs, among safe ones or alone
// When: the search is judged
// Then: unsafe citations are dropped and a safe one keeps the search a success; with no
//       safe citation left the search is not confirmed (the fallback)
#[tokio::test]
async fn unsafe_citations_are_dropped_and_a_safe_one_keeps_the_search_successful() {
    let call_with = |urls: &[&str]| {
        json!({"type":"web_search_call","id":"ws-1","status":"completed","action":{
            "type":"search","sources": urls.iter()
                .map(|url| json!({"type":"url","url":url})).collect::<Vec<_>>()}})
    };
    let message_with = |urls: &[&str]| {
        json!({"type":"message","id":"m","role":"assistant","status":"completed","content":[
            {"type":"output_text","text":"Answer.","annotations": urls.iter()
                .map(|url| json!({"type":"url_citation","url":url,"title":"t"}))
                .collect::<Vec<_>>()}]})
    };
    let unsafe_urls = [
        "javascript:alert(1)",
        "ftp://example.com/file",
        "https://user:secret@example.com/",
        "not a url",
        "",
    ];
    let mixed: Vec<&str> = unsafe_urls
        .iter()
        .copied()
        .chain(["https://good.example/a"])
        .collect();
    let (result, _) = search(
        stream(sse([completed(json!([
            call_with(&mixed),
            message_with(&mixed)
        ]))])),
        None,
    )
    .await;
    let response = result.unwrap();
    assert_eq!(
        response
            .citations
            .iter()
            .map(|c| c.url.as_str())
            .collect::<Vec<_>>(),
        ["https://good.example/a"]
    );

    let (result, server) = search(
        stream(sse([completed(json!([
            call_with(&unsafe_urls),
            message_with(&unsafe_urls)
        ]))])),
        None,
    )
    .await;
    assert!(
        matches!(result, Err(HostedWebSearchError::Unsupported)),
        "{result:?}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

// Given: HTTP 400 responses whose body read does not finish normally
// When: the rejection is classified
// Then: a read that times out keeps the timeout (a retryable error for the caller's single
//       fallback), while a body that ends early or is cut off is an ordinary 400
#[tokio::test]
async fn a_timeout_while_reading_a_400_body_is_a_timeout() {
    let head = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 4096\r\n\r\n{\"error\":{";

    let (sent, head_sent) = tokio::sync::oneshot::channel();
    let (base, server) = serve_once(head.as_bytes().to_vec(), true, Some(sent)).await;
    let mut pending = Box::pin(search_at(&base));
    tokio::select! {
        result = &mut pending => panic!("the body is unfinished: {result:?}"),
        _ = head_sent => {}
    }
    // Let the client take the head and wait on the body before time is moved. Yielding
    // is not waiting for a duration: the connection is local and already readable.
    for _ in 0..64 {
        assert!(futures_util::poll!(&mut pending).is_pending());
        tokio::task::yield_now().await;
    }
    tokio::time::pause();
    let mut result = None;
    for _ in 0..8 {
        tokio::time::advance(Duration::from_secs(100)).await;
        if let std::task::Poll::Ready(done) = futures_util::poll!(&mut pending) {
            result = Some(done);
            break;
        }
    }
    tokio::time::resume();
    drop(pending);
    server.abort();
    assert!(
        matches!(
            result.expect("the search timed out"),
            Err(HostedWebSearchError::Provider(ProviderError::Timeout))
        ),
        "the body read timed out"
    );

    // A connection closed in the middle of the body is not a timeout.
    let (base, server) = serve_once(head.as_bytes().to_vec(), false, None).await;
    let result = search_at(&base).await;
    server.await.unwrap();
    assert!(
        matches!(
            result,
            Err(HostedWebSearchError::Provider(ProviderError::Http {
                status: 400,
                ..
            }))
        ),
        "{result:?}"
    );
}

// Given: 2xx responses that declare no Content-Type, with SSE-looking lines inside markup or
//        a JSON value that the SSE parser would otherwise find frames in
// When: the search reads them
// Then: a document is refused before any frame is judged (a provider error, no fallback),
//       while a real stream without the header is still read, whatever blank lines or
//       comments come first
#[tokio::test]
async fn a_body_without_a_content_type_is_refused_only_when_it_is_a_document() {
    let text_only = completed(json!([plain_message()]));
    let sse_lines = format!("data: {text_only}\n\n");
    let documents = [
        (
            "HTML with an example in <pre>",
            format!("<html><body><pre>\n{sse_lines}</pre></body></html>"),
        ),
        (
            "doctype after blank lines",
            format!("\r\n \n<!doctype html>\n<pre>\n{sse_lines}</pre>"),
        ),
        ("JSON object", format!("{{\"note\":\"x\"}}\n{sse_lines}")),
        ("JSON array", format!("[\n\"x\"\n]\n{sse_lines}")),
    ];
    for (name, body) in documents {
        let (base, server) = serve_once(http_reply("200 OK", &[], &body), false, None).await;
        let result = search_at(&base).await;
        server.await.unwrap();
        assert!(
            matches!(result, Err(HostedWebSearchError::Provider(_))),
            "{name}: {result:?}"
        );
    }

    let compatible = completed(json!([search_call(), message()]));
    let streams = [
        ("plain stream", format!("data: {compatible}\n\n")),
        (
            "leading blank lines",
            format!("\n\r\ndata: {compatible}\n\n"),
        ),
        (
            "leading comment",
            format!(": keep-alive\n\ndata: {compatible}\n\n"),
        ),
        (
            "event field first",
            format!("event: response.completed\ndata: {compatible}\n\n"),
        ),
    ];
    for (name, body) in streams {
        let (base, server) = serve_once(http_reply("200 OK", &[], &body), false, None).await;
        let result = search_at(&base).await;
        server.await.unwrap();
        assert_eq!(result.unwrap().citations.len(), 2, "{name}");
    }
}

// Given: a response with a completed, named call and a safe citation, next to a call that
//        is unfinished or unnamed
// When: the search is judged
// Then: the unqualified call and its sources are left out and the search succeeds on the
//       qualified one; with no qualified call at all the search is unconfirmed
#[tokio::test]
async fn a_call_that_does_not_qualify_is_left_out_of_a_success() {
    let unfinished = json!({"type":"web_search_call","id":"ws-2","status":"in_progress",
        "action":{"type":"search","sources":[{"type":"url","url":"https://unfinished.example/x"}]}});
    let unnamed = json!({"type":"web_search_call","id":" ","status":"completed",
        "action":{"type":"search","sources":[{"type":"url","url":"https://unnamed.example/x"}]}});
    for (name, other) in [
        ("unfinished", unfinished.clone()),
        ("unnamed", unnamed.clone()),
    ] {
        for order in [0, 1] {
            let output = if order == 0 {
                json!([search_call(), other.clone(), message()])
            } else {
                json!([other.clone(), search_call(), message()])
            };
            let (result, _) = search(stream(sse([completed(output)])), None).await;
            let response = result.unwrap_or_else(|e| panic!("{name} {order}: {e:?}"));
            let urls: Vec<_> = response.citations.iter().map(|c| c.url.as_str()).collect();
            assert_eq!(
                urls,
                ["https://docs.rs", "https://rust-lang.org/release"],
                "{name}"
            );
        }
    }

    let (result, server) = search(
        stream(sse([completed(json!([unfinished, unnamed, message()]))])),
        None,
    )
    .await;
    assert!(
        matches!(result, Err(HostedWebSearchError::Unsupported)),
        "{result:?}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
