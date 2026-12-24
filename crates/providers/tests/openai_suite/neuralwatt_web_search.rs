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
            cache_observation: None,
            reasoning_pin: None,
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
        (
            "an incomplete status with a valid usage",
            json!({"type":"response.completed","response":{"id":"r","status":"incomplete",
                "output":[search_call(), message()],
                "usage":{"input_tokens":42,"output_tokens":7}}}),
            false,
        ),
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
        if name.starts_with("an incomplete status") {
            // Row 5: no fallback, though the cost was recorded.
            assert_eq!(outcome(&result), Outcome::Failed, "{name}: {result:?}");
        }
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
        // The client may stop reading (a body over its limit): that is not a test failure.
        let _ = socket.write_all(&reply).await;
        let _ = socket.flush().await;
        if let Some(sent) = sent {
            let _ = sent.send(());
        }
        if stall {
            while matches!(socket.read(&mut buffer).await, Ok(n) if n > 0) {}
        } else {
            let _ = socket.shutdown().await;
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

#[derive(Debug, Clone, Copy, PartialEq)]
enum Outcome {
    Success,
    /// Asks for the caller's single hosted fallback (row 2 or 3).
    Fallback,
    /// A 429, 5xx or timeout (row 4).
    Retryable,
    /// Never falls back (row 5).
    Failed,
}

fn outcome(result: &Result<HostedWebSearchResponse, HostedWebSearchError>) -> Outcome {
    match result {
        Ok(_) => Outcome::Success,
        Err(HostedWebSearchError::Unsupported) => Outcome::Fallback,
        Err(HostedWebSearchError::Provider(
            ProviderError::RateLimited { .. } | ProviderError::Timeout,
        )) => Outcome::Retryable,
        Err(HostedWebSearchError::Provider(ProviderError::Http { status, .. }))
            if *status >= 500 =>
        {
            Outcome::Retryable
        }
        Err(HostedWebSearchError::Provider(_) | HostedWebSearchError::Refused(_)) => {
            Outcome::Failed
        }
    }
}

type Case = (String, Vec<u8>);

fn case(name: impl Into<String>, reply: Vec<u8>) -> Case {
    (name.into(), reply)
}

fn sse_reply(body: &str) -> Vec<u8> {
    http_reply("200 OK", &["content-type: text/event-stream"], body)
}

fn json_reply(status: &str, body: &Value) -> Vec<u8> {
    http_reply(
        status,
        &["content-type: application/json"],
        &body.to_string(),
    )
}

fn sse_event(name: &str, data: &Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

/// Runs each case against its own loopback server and checks the row's outcome.
async fn table(row: &str, expected: Outcome, cases: Vec<Case>) {
    for (name, reply) in cases {
        let (base, server) = serve_once(reply, false, None).await;
        let result = search_at(&base).await;
        server.await.unwrap();
        assert_eq!(outcome(&result), expected, "row {row}: {name}: {result:?}");
    }
}

fn call(id: Value, status: &str, urls: &[&str]) -> Value {
    json!({"type":"web_search_call","id":id,"status":status,"action":{
        "type":"search","sources": urls.iter().map(|url| json!({"type":"url","url":url}))
            .collect::<Vec<_>>()}})
}

fn answer(urls: &[&str]) -> Value {
    json!({"type":"message","id":"m","role":"assistant","status":"completed","content":[
        {"type":"output_text","text":"Answer.","annotations": urls.iter()
            .map(|url| json!({"type":"url_citation","url":url,"title":"t"}))
            .collect::<Vec<_>>()}]})
}

fn completed_with(response: Value) -> Value {
    json!({"type":"response.completed","response":response})
}

fn usage_block() -> Value {
    json!({"input_tokens":1,"output_tokens":1})
}

// Row 1: an error-free response.completed (status completed or absent) of a text/event-stream
// holds a completed web_search_call with an ID and at least one safe citation.
// Boundary: a call that is not qualified, or an unsafe citation, beside a qualified call and a
// safe citation does not spoil the success; the stream is judged at its completed frame.
#[tokio::test]
async fn row_1_a_confirmed_search_succeeds() {
    let ok = || json!([search_call(), message()]);
    let good = "https://good.example/a";
    let unsafe_urls = [
        "javascript:alert(1)",
        "ftp://example.com/f",
        "https://u:p@example.com/",
    ];
    let mixed_calls = |other: Value, first: bool| {
        let mut output = vec![call(json!("ws-1"), "completed", &[good]), answer(&[good])];
        output.insert(if first { 0 } else { 1 }, other);
        completed(Value::Array(output))
    };
    let cases = vec![
        case("completed output", sse_reply(&sse([completed(ok())]))),
        case(
            "status omitted",
            sse_reply(&sse([completed_with(
                json!({"id":"r","output":ok(),"usage":usage_block()}),
            )])),
        ),
        case(
            "event line names the event",
            sse_reply(&sse_event("response.completed", &completed(ok()))),
        ),
        case(
            "other frames before completion",
            sse_reply(&sse([
                json!({"type":"response.in_progress","response":{"id":"r"}}),
                json!({"type":"response.output_text.delta","delta":"x"}),
                json!({"type":"response.reasoning_summary_text.delta","delta":"y"}),
                completed(ok()),
            ])),
        ),
        case(
            "content type with a parameter",
            http_reply(
                "200 OK",
                &["content-type: Text/Event-Stream; charset=utf-8"],
                &sse([completed(ok())]),
            ),
        ),
        case(
            "frames after completion are not read",
            sse_reply(&format!(
                "{}{}",
                sse([completed(ok())]),
                sse([json!({"error":{"code":"x","message":"late"}})])
            )),
        ),
        case(
            "an unfinished call beside a qualified one (before)",
            sse_reply(&sse([mixed_calls(
                call(json!("ws-2"), "in_progress", &["https://x.example/"]),
                true,
            )])),
        ),
        case(
            "an unfinished call beside a qualified one (after)",
            sse_reply(&sse([mixed_calls(
                call(json!("ws-2"), "in_progress", &["https://x.example/"]),
                false,
            )])),
        ),
        case(
            "a call with a blank ID beside a qualified one",
            sse_reply(&sse([mixed_calls(
                call(json!(" \t"), "completed", &["https://x.example/"]),
                true,
            )])),
        ),
        case(
            "a call without an ID beside a qualified one",
            sse_reply(&sse([mixed_calls(
                json!({"type":"web_search_call","status":"completed","action":{"type":"search"}}),
                false,
            )])),
        ),
        case(
            "unsafe citations beside a safe one",
            sse_reply(&sse([completed(json!([
                call(
                    json!("ws-1"),
                    "completed",
                    &[unsafe_urls[0], good, unsafe_urls[1]]
                ),
                answer(&[unsafe_urls[2], good]),
            ]))])),
        ),
    ];
    table("1", Outcome::Success, cases).await;
}

// Row 1 (details): the unfinished call's sources are not citations of the answer.
// (see also the call and citation cases below)

// Row 2: an error-free response.completed arrived but the search cannot be confirmed.
// Boundary: citations without a qualified call, a qualified call without a citation.
#[tokio::test]
async fn row_2_a_completed_response_without_a_confirmed_search_asks_for_the_fallback() {
    let unsafe_urls = [
        "javascript:alert(1)",
        "ftp://example.com/f",
        "not a url",
        "",
    ];
    let cases = vec![
        case(
            "text only",
            sse_reply(&sse([completed(json!([plain_message()]))])),
        ),
        // Only the completed frame is judged: items that were streamed earlier are not kept.
        case(
            "streamed items only",
            sse_reply(&sse([
                json!({"type":"response.created","response":{"id":"r"}}),
                json!({"type":"response.output_item.done","output_index":0,"item":search_call()}),
                json!({"type":"response.output_item.done","output_index":1,"item":message()}),
                completed(json!([])),
            ])),
        ),
        case(
            "terminal output omits a streamed call",
            sse_reply(&sse([
                json!({"type":"response.output_item.done","output_index":0,"item":search_call()}),
                completed(json!([message()])),
            ])),
        ),
        case(
            "no output at all",
            sse_reply(&sse([completed_with(
                json!({"id":"r","status":"completed","usage":usage_block()}),
            )])),
        ),
        case(
            "a qualified call without any citation",
            sse_reply(&sse([completed(json!([
                call(json!("ws-1"), "completed", &[]),
                plain_message()
            ]))])),
        ),
        case(
            "citations without a call",
            sse_reply(&sse([completed(json!([answer(&[
                "https://good.example/a"
            ])]))])),
        ),
        case(
            "an unfinished call",
            sse_reply(&sse([completed(json!([
                call(json!("ws-1"), "in_progress", &["https://x.example/"]),
                answer(&["https://good.example/a"])
            ]))])),
        ),
        case(
            "a blank call ID",
            sse_reply(&sse([completed(json!([
                call(json!("  \t"), "completed", &["https://x.example/"]),
                answer(&["https://good.example/a"])
            ]))])),
        ),
        case(
            "a missing call ID",
            sse_reply(&sse([completed(json!([
                json!({"type":"web_search_call","status":"completed","action":{"type":"search"}}),
                answer(&["https://good.example/a"])
            ]))])),
        ),
        case(
            "only unsafe citations",
            sse_reply(&sse([completed(json!([
                call(json!("ws-1"), "completed", &unsafe_urls),
                answer(&unsafe_urls)
            ]))])),
        ),
        case(
            "output that is not a list",
            sse_reply(&sse([completed_with(
                json!({"id":"r","status":"completed","output":"x","usage":usage_block()}),
            )])),
        ),
        case(
            "only an unrelated tool call",
            sse_reply(&sse([completed(json!([
                json!({"type":"function_call","id":"fc","name":"other"}),
                answer(&["https://good.example/a"])
            ]))])),
        ),
        case(
            "a very long text-only answer",
            sse_reply(&sse([completed(json!([
                json!({"type":"message","id":"m",
                "role":"assistant","status":"completed","content":[
                {"type":"output_text","text":"x".repeat(100_000)}]})
            ]))])),
        ),
    ];
    table("2", Outcome::Fallback, cases).await;
}

// Row 3: HTTP 400 whose body, read to the end within 1 MiB, has error.code ==
// "unsupported_tool_type". Only that field is read.
// Given: a confirmed search behind far more than the held limit of deltas, and more bytes after
//        its completed frame
// When: the stream is judged
// Then: it is a success: the length of the stream is not a condition, only what is held is
#[tokio::test]
async fn row_1_the_length_of_the_stream_does_not_change_the_result() {
    let delta = format!(
        "data: {}\n\n",
        json!({"type":"response.output_text.delta","delta":"y".repeat(1000)})
    );
    let comment = format!(": {}\n\n", "c".repeat(1000));
    let padding = || format!("{delta}{comment}").repeat(9000); // ~18 MiB
    let completed = format!("data: {}\n\n", completed(json!([search_call(), message()])));
    let body = format!("{}{completed}{}", padding(), padding());
    assert!(body.len() > 32 * 1024 * 1024);
    let (base, server) = serve_once(sse_reply(&body), false, None).await;
    let result = search_at(&base).await;
    server.await.unwrap();
    assert_eq!(outcome(&result), Outcome::Success, "{result:?}");
}

/// A search against a mock that answers `reply`, with the usage sink attached.
async fn search_counting_usage(
    reply: Vec<u8>,
    stall: bool,
) -> (Result<HostedWebSearchResponse, HostedWebSearchError>, usize) {
    let (base, server) = serve_once(reply, stall, None).await;
    let sunk = Arc::new(Mutex::new(Vec::new()));
    let client = OpenAiCompatibleClient::neuralwatt(&base, Duration::from_secs(5), None).unwrap();
    let result = client
        .hosted_web_search()
        .unwrap()
        .search(
            &ProviderAuth::new("fixture-nw-key"),
            &request(Some(sunk.clone())),
        )
        .await;
    server.abort();
    let recorded = sunk.lock().unwrap().len();
    (result, recorded)
}

/// A response head with no `content-length`: the body goes on until the connection closes.
fn open_ended_sse(body: &str) -> Vec<u8> {
    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n{body}").into_bytes()
}

fn good_completed() -> String {
    format!("data: {}\n\n", completed(json!([search_call(), message()])))
}

// Given: comment-only blocks that add up to more than 16 MiB before a correct completed frame
// When: the stream is judged
// Then: it succeeds and the usage is recorded once; a block is counted from one blank line to
//       the next, whether or not it became a frame, so the total is not a condition
#[tokio::test]
async fn row_1_comment_blocks_beyond_the_frame_limit_in_total_do_not_fail_a_completion() {
    let comment = format!(": {}\n\n", "c".repeat(1000));
    let body = format!("{}{}", comment.repeat(18_000), good_completed());
    assert!(body.len() > 16 * 1024 * 1024);
    let (result, recorded) = search_counting_usage(open_ended_sse(&body), false).await;
    assert_eq!(outcome(&result), Outcome::Success, "{result:?}");
    assert_eq!(recorded, 1, "usage is recorded once");
}

// Given: one comment block of exactly 16 MiB (or one byte more) ended by a CRLF blank line,
//        and then a correct completed frame
// When: the stream is judged
// Then: the block at the limit is accepted and one byte more is not
#[tokio::test]
async fn row_1_a_block_of_exactly_the_frame_limit_is_accepted() {
    let limit = 16 * 1024 * 1024;
    let block = |len: usize| format!(":{}\r\n\r\n{}", "c".repeat(len - 3), good_completed());
    let (result, _) = search_counting_usage(open_ended_sse(&block(limit)), false).await;
    assert_eq!(outcome(&result), Outcome::Success, "{result:?}");
    let (result, _) = search_counting_usage(open_ended_sse(&block(limit + 1)), false).await;
    assert_eq!(outcome(&result), Outcome::Failed, "{result:?}");
}

// Given: a very large number of small events before the completed frame
// When: the stream is judged
// Then: it succeeds; nothing is held between frames, so the count of events is not a condition
#[tokio::test]
async fn row_1_a_long_run_of_small_events_does_not_fail_a_completion() {
    let event = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"d\"}\n\n";
    let body = format!("{}{}", event.repeat(400_000), good_completed());
    let (result, recorded) = search_counting_usage(open_ended_sse(&body), false).await;
    assert_eq!(outcome(&result), Outcome::Success, "{result:?}");
    assert_eq!(recorded, 1);
}

// Given: a completed frame after which the connection stays open
// When: the stream is judged
// Then: the result and its usage come back without waiting for the connection to close
#[tokio::test]
async fn row_1_a_completed_frame_decides_while_the_connection_stays_open() {
    let (result, recorded) = search_counting_usage(open_ended_sse(&good_completed()), true).await;
    assert_eq!(outcome(&result), Outcome::Success, "{result:?}");
    assert_eq!(recorded, 1);
}

// Row 3 boundary: the 400 body is read up to exactly 1 MiB.
#[tokio::test]
async fn row_3_the_body_limit_is_exactly_one_mebibyte() {
    let of_len = |len: usize| {
        let empty = json!({"error":{"code":"unsupported_tool_type","message":""}}).to_string();
        let body = json!({"error":{"code":"unsupported_tool_type",
            "message":"x".repeat(len - empty.len())}});
        assert_eq!(body.to_string().len(), len);
        json_reply("400 Bad Request", &body)
    };
    let mib = 1024 * 1024;
    table(
        "3",
        Outcome::Fallback,
        vec![case("exactly 1 MiB", of_len(mib))],
    )
    .await;
    table(
        "5",
        Outcome::Failed,
        vec![case("1 MiB and one byte", of_len(mib + 1))],
    )
    .await;
}

// Row 4: a request that gets no HTTP response before its read timeout is retryable, like a
// timeout while reading a body.
#[tokio::test]
async fn row_4_a_timeout_before_any_response_is_retryable() {
    let (sent, request_taken) = tokio::sync::oneshot::channel();
    let (base, server) = serve_once(Vec::new(), true, Some(sent)).await;
    let mut pending = Box::pin(search_at(&base));
    tokio::select! {
        result = &mut pending => panic!("the server never answers: {result:?}"),
        _ = request_taken => {}
    }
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
    let result = result.expect("the search timed out");
    assert_eq!(outcome(&result), Outcome::Retryable, "{result:?}");
    assert!(matches!(
        result,
        Err(HostedWebSearchError::Provider(ProviderError::Timeout))
    ));
}

#[tokio::test]
async fn row_3_an_unsupported_tool_type_400_asks_for_the_fallback() {
    let with = |error: Value| json_reply("400 Bad Request", &json!({"error": error}));
    let cases = vec![
        case(
            "plain",
            with(json!({"code":"unsupported_tool_type","message":"anything"})),
        ),
        case(
            "a very long diagnostic",
            with(json!({"code":"unsupported_tool_type","message":"x".repeat(100_000)})),
        ),
        case(
            "other fields of any shape",
            with(
                json!({"code":"unsupported_tool_type","type":"invalid_request_error",
                "message":"bad key","detail":{"a":[1,2]},"param":null}),
            ),
        ),
        case(
            "a body just inside the limit",
            with(json!({"code":"unsupported_tool_type","message":"x".repeat(1024 * 1024 - 200)})),
        ),
    ];
    table("3", Outcome::Fallback, cases).await;
}

// Row 4: 429, 5xx, and timeouts (a timeout while reading a 400 body is in its own test).
#[tokio::test]
async fn row_4_rate_limits_and_server_errors_are_retryable() {
    let status = |line: &str, headers: &[&str]| http_reply(line, headers, "");
    let cases = vec![
        case("429", status("429 Too Many Requests", &[])),
        case(
            "429 with Retry-After",
            status("429 Too Many Requests", &["retry-after: 7"]),
        ),
        case("500", status("500 Internal Server Error", &[])),
        case("502", status("502 Bad Gateway", &[])),
        case("503", status("503 Service Unavailable", &[])),
        case("504", status("504 Gateway Timeout", &[])),
    ];
    table("4", Outcome::Retryable, cases).await;
}

/// Every way a provider can deliver an error object, for each of several error contents.
fn wrapped_errors() -> Vec<Case> {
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
        let compatible = completed(json!([search_call(), message()]));
        let bodies: Vec<(&str, Vec<u8>)> = vec![
            ("JSON body", json_reply("200 OK", &json!({"error":error}))),
            (
                "JSON body labelled as a stream",
                sse_reply(&json!({"error":error}).to_string()),
            ),
            (
                "event: error",
                sse_reply(&sse_event("error", &json!({"error":error}))),
            ),
            ("flat error event", sse_reply(&sse([flat]))),
            (
                "event: message",
                sse_reply(&sse_event("message", &json!({"error":error}))),
            ),
            ("untyped frame", sse_reply(&sse([json!({"error":error})]))),
            (
                "unknown frame",
                sse_reply(&sse([json!({"type":"response.mystery","error":error})])),
            ),
            (
                "response.failed",
                sse_reply(&sse([
                    json!({"type":"response.failed","response":{"error":error}}),
                ])),
            ),
            (
                "a completed response that carries an error",
                sse_reply(&sse([completed_with(
                    json!({"id":"r","status":"completed",
                    "error":error,"output":[search_call(), message()],"usage":usage_block()}),
                )])),
            ),
            (
                "a response that failed inside completed",
                sse_reply(&sse([completed_with(json!({"id":"r","status":"failed",
                    "error":error,"output":[],"usage":usage_block()}))])),
            ),
            (
                "an output item with an error",
                sse_reply(&sse([completed(json!([
                    search_call(),
                    message(),
                    json!({"type":"message","id":"m2","error":error,"content":[]})
                ]))])),
            ),
            (
                "an output item event with an error",
                sse_reply(&sse([
                    json!({"type":"response.output_item.done","output_index":0,
                        "item":{"type":"web_search_call","id":"ws","error":error}}),
                    compatible.clone(),
                ])),
            ),
            (
                "an error frame before a compatible completion",
                sse_reply(&sse([json!({"error":error}), compatible])),
            ),
        ];
        for (wrapping, reply) in bodies {
            cases.push(case(format!("{name} error as {wrapping}"), reply));
        }
    }
    cases
}

// Row 5: everything else never falls back.
#[tokio::test]
async fn row_5_an_error_in_any_frame_fails_without_the_fallback() {
    table("5 (errors)", Outcome::Failed, wrapped_errors()).await;
}

#[tokio::test]
async fn row_5_responses_that_never_complete_cleanly_fail_without_the_fallback() {
    let compatible = completed(json!([search_call(), message()]));
    let sse_lines = format!("data: {}\n\n", completed(json!([plain_message()])));
    let truncated_head = "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 4096\r\n\r\n{\"error\":{\"code\":\"unsupported_tool_type\"";
    let too_large =
        json!({"error":{"code":"unsupported_tool_type","message":"x".repeat(1024 * 1024 + 1)}});
    let rejected = |status: &str, error: Value| json_reply(status, &json!({"error": error}));
    let cases = vec![
        // Statuses and 400 bodies that do not say "unsupported_tool_type" in error.code.
        case("401", rejected("401 Unauthorized", json!({"code":"invalid_api_key","message":"bad key"}))),
        case("403", rejected("403 Forbidden", json!({"code":"forbidden","message":"no"}))),
        case("404", rejected("404 Not Found", json!({"code":"model_not_found","message":"no model"}))),
        case("a plain 400", rejected("400 Bad Request", json!({"code":"invalid_request","message":"web_search is not supported"}))),
        case(
            "a 400 with the code only at the top level",
            json_reply("400 Bad Request", &json!({"code":"unsupported_tool_type","message":"x"})),
        ),
        case(
            "a 400 that names the code in its message only",
            rejected("400 Bad Request", json!({"code":"invalid","message":"unsupported_tool_type"})),
        ),
        case("a 400 whose error is a string", json_reply("400 Bad Request", &json!({"error":"unsupported_tool_type"}))),
        case("a 400 that is not JSON", http_reply("400 Bad Request", &["content-type: text/html"], "<html>bad</html>")),
        case("a 400 beyond the 1 MiB limit", json_reply("400 Bad Request", &too_large)),
        case("a 400 cut off in the middle of its body", truncated_head.as_bytes().to_vec()),
        // 2xx responses that are not a clean, error-free completion of an event stream.
        case("an empty stream", sse_reply("")),
        case("a stream of [DONE] only", sse_reply("data: [DONE]\n\n")),
        case(
            "a stream that ends before completion",
            sse_reply(&sse([json!({"type":"response.created","response":{"id":"r"}})])),
        ),
        case(
            "text deltas without completion",
            sse_reply(&sse([
                json!({"type":"response.output_text.delta","delta":"hello"}),
                json!({"type":"response.output_item.done","output_index":0,"item":message()}),
            ])),
        ),
        case(
            "response.incomplete",
            sse_reply(&sse([json!({"type":"response.incomplete","response":{}})])),
        ),
        case(
            "completed with a null status",
            sse_reply(&sse([completed_with(json!({"id":"r","status":null,
                "output":[search_call(), message()],"usage":usage_block()}))])),
        ),
        case(
            "completed with a status that is not a string",
            sse_reply(&sse([completed_with(json!({"id":"r","status":true,
                "output":[search_call(), message()],"usage":usage_block()}))])),
        ),
        // A valid completion follows, so it is the limit that fails these.
        case(
            "one block beyond the frame limit",
            sse_reply(&format!(
                "data: {{\"type\":\"response.mystery\",\"pad\":\"{}\"}}\n\n{}",
                "z".repeat(17 * 1024 * 1024),
                good_completed()
            )),
        ),
        case(
            "lines of two carriage returns never end a block",
            sse_reply(&format!("{}\n{}", "\r\r\n".repeat(6 * 1024 * 1024), good_completed())),
        ),
        case(
            "completed with a status other than completed",
            sse_reply(&sse([completed_with(json!({"id":"r","status":"incomplete",
                "output":[search_call(), message()],"usage":usage_block()}))])),
        ),
        case(
            "a frame that is not JSON",
            sse_reply("data: not json\n\n"),
        ),
        case("a frame without a type", sse_reply(&sse([json!({"note":"x"})]))),
        case(
            "many frames that are not a search",
            sse_reply(&sse((0..200).map(|n| json!({"type":"response.mystery","n":n,"pad":"z".repeat(1000)})))),
        ),
        case(
            "a connection that ends in the middle of the body",
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 4096\r\n\r\ndata: {}\n\n",
                json!({"type":"response.created","response":{"id":"r"}})
            )
            .into_bytes(),
        ),
        // The last frame was never closed with a blank line, so it was never confirmed.
        case("compatible completed, no blank line", sse_reply(&format!("data: {compatible}\n"))),
        case("compatible completed, no newline", sse_reply(&format!("data: {compatible}"))),
        case(
            "text-only completed, no blank line",
            sse_reply(&format!("data: {}\n", completed(json!([plain_message()])))),
        ),
        // Only a text/event-stream is read as a stream.
        case("a valid stream without a Content-Type", http_reply("200 OK", &[], &sse([compatible.clone()]))),
        case(
            "a valid stream with another Content-Type",
            http_reply("200 OK", &["content-type: text/plain"], &sse([compatible.clone()])),
        ),
        case(
            "HTML with a stream example in <pre>",
            http_reply(
                "200 OK",
                &["content-type: text/html; charset=utf-8"],
                &format!("<html><body><pre>\n{sse_lines}</pre></body></html>"),
            ),
        ),
        case(
            "HTML with a stream example and no Content-Type",
            http_reply("200 OK", &[], &format!("<html><body><pre>\n{sse_lines}</pre></body></html>")),
        ),
        case(
            "HTML after blank lines and no Content-Type",
            http_reply("200 OK", &[], &format!("\r\n \n<!doctype html>\n<pre>\n{sse_lines}</pre>")),
        ),
        case(
            "JSON with a stream example and no Content-Type",
            http_reply("200 OK", &[], &format!("{{\"note\":\"x\"}}\n{sse_lines}")),
        ),
        case(
            "a JSON body",
            json_reply("200 OK", &json!({"output_text":"no search"})),
        ),
        case(
            "a JSON body with stream lines",
            http_reply("200 OK", &["content-type: application/json"], &sse_lines),
        ),
        case(
            "NDJSON with stream lines",
            http_reply("200 OK", &["content-type: application/x-ndjson"], &sse_lines),
        ),
    ];
    table("5", Outcome::Failed, cases).await;
}

// Given: a completed, confirmed search whose response carries no usage block
// When: it is observed
// Then: the response reports no usage (not a zero), the sink and usage events are empty, and
//       the request is recorded as completed with its usage missing
#[tokio::test]
async fn a_confirmed_search_without_a_usage_block_reports_no_usage() {
    use event_bus::{EventBus, EventKind, ProviderEvent, UsageEvent};
    let terminal = completed_with(json!({"id":"r","status":"completed",
        "output":[search_call(), message()]}));
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(stream(sse([terminal])))
        .mount(&server)
        .await;
    let bus = Arc::new(EventBus::new(64));
    let mut events = bus.subscribe();
    let client = OpenAiCompatibleClient::neuralwatt(
        &format!("{}/v1", server.uri()),
        Duration::from_secs(5),
        Some(bus),
    )
    .unwrap();
    let sunk = Arc::new(Mutex::new(Vec::new()));

    let response = client
        .hosted_web_search()
        .unwrap()
        .search(
            &ProviderAuth::new("fixture-nw-key"),
            &request(Some(sunk.clone())),
        )
        .await
        .unwrap();

    assert_eq!(response.usage, None);
    assert!(sunk.lock().unwrap().is_empty());
    let seen = events.drain_pending_snapshot();
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e.kind, EventKind::Usage(UsageEvent::Usage { .. })))
    );
    assert!(seen.iter().any(|e| matches!(
        &e.kind,
        EventKind::Provider(ProviderEvent::RequestCompleted {
            usage_reported: false,
            ..
        })
    )));
}
