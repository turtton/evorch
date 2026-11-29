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
            "plain JSON body",
            ResponseTemplate::new(200).set_body_json(json!({"output_text": "no search"})),
        ),
        ("empty stream", stream(String::new())),
        (
            "ended before completion",
            stream(sse([json!({"type":"response.created","response":{"id":"r"}})])),
        ),
        (
            "incomplete response",
            stream(sse([json!({"type":"response.incomplete","response":{}})])),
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
    // A 400 too large to read whole is an ordinary rejection, not an unsupported tool.
    let mut cases = cases;
    cases.push((
        "400 too large to read",
        rejected(
            400,
            json!({"error":{"code":"unsupported_tool_type","message":"x".repeat(100_000)}}),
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

    let carried_by_success = [
        (
            "SSE error event",
            stream(sse([
                json!({"type":"error","error":{"code":"invalid_api_key","message":"bad key"}}),
            ])),
        ),
        (
            "JSON auth error body",
            ResponseTemplate::new(200).set_body_json(
                json!({"error":{"code":"invalid_api_key","message":"bad key","type":"authentication_error"}}),
            ),
        ),
        (
            "JSON model error body",
            ResponseTemplate::new(200).set_body_json(
                json!({"error":{"code":"model_not_found","message":"no model","type":"invalid_request_error"}}),
            ),
        ),
        (
            "typeless SSE error event",
            stream(sse([json!({"error":{"code":"invalid_api_key","message":"bad key"}})])),
        ),
        (
            "unsupported tool inside an SSE error event",
            stream(sse([
                json!({"type":"error","error":{"code":"unsupported_tool_type","message":"x"}}),
            ])),
        ),
        (
            "unsupported tool inside response.failed",
            stream(sse([json!({"type":"response.failed","response":{"error":{
                "code":"unsupported_tool_type","message":"x"}}})])),
        ),
        (
            "unsupported tool inside a typeless SSE event",
            stream(sse([json!({"error":{"code":"unsupported_tool_type","message":"x"}})])),
        ),
        (
            "unsupported tool inside a JSON body with a success status",
            ResponseTemplate::new(200).set_body_json(
                json!({"error":{"code":"unsupported_tool_type","message":"x","type":"invalid_request_error"}}),
            ),
        ),
        (
            "a response that did not complete and names its error",
            stream(sse([json!({"type":"response.completed","response":{"id":"r","status":"failed",
                "error":{"code":"invalid_api_key","message":"bad key"},"output":[],
                "usage":{"input_tokens":1,"output_tokens":0}}})])),
        ),
        (
            "an auth error too large to keep whole",
            ResponseTemplate::new(200).set_body_json(json!({"error":{"code":"invalid_api_key",
                "message":"bad key ".repeat(20_000),"type":"authentication_error"}})),
        ),
        (
            "a model error too large to keep whole",
            ResponseTemplate::new(200).set_body_json(json!({"error":{"code":"model_not_found",
                "message":"no model ".repeat(20_000)}})),
        ),
        (
            "unsupported tool in an error too large to keep whole",
            ResponseTemplate::new(200).set_body_json(json!({"error":{"code":"unsupported_tool_type",
                "message":"x".repeat(100_000)}})),
        ),
        (
            "a JSON body too large to judge",
            ResponseTemplate::new(200).set_body_json(json!({"output_text":"y".repeat(100_000)})),
        ),
        (
            "top-level unsupported code in an SSE event",
            stream(sse([
                json!({"type":"error","code":"unsupported_tool_type","message":"x"}),
            ])),
        ),
        (
            "top-level unsupported code in a JSON body",
            ResponseTemplate::new(200)
                .set_body_json(json!({"code":"unsupported_tool_type","message":"x"})),
        ),
    ];
    for (name, response) in carried_by_success {
        let (result, server) = search(response, None).await;
        assert!(
            matches!(result, Err(HostedWebSearchError::Provider(_))),
            "{name}: an explicit error carried by HTTP 200 stays an error: {result:?}"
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
