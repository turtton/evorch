//! OpenCode Go and Neuralwatt through the real runtime, routing and HTTP/SSE path.
//! Chat Completions turns interleave with Neuralwatt's `/v1/responses` search, and the
//! single hosted fallback is a counting stand-in so no public service is contacted.
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use event_bus::{
    AgentRunPhase, CacheComparison, Event, EventBus, EventKind, ProviderEvent, RequestPurpose,
};
use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
use runtime::{AgentRuntime, Role, RunConfig};
use serde_json::{Value, json};
use tools::{SearchError, SearchOptions, SearchProvider, SearchResults, ToolExecutor, WebSearch};
use wiremock::{
    Mock, MockServer, Request, Respond, ResponseTemplate,
    matchers::{header, method, path},
};

const FALLBACK_URL: &str = "https://fallback.example/answer";
const NEURALWATT_URL: &str = "https://neuralwatt.example/source";

/// Stands in for the hosted fallback (production: Exa) and for the legacy search chain.
struct Counting(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl SearchProvider for Counting {
    fn name(&self) -> &str {
        "counting-fallback"
    }
    async fn search(&self, _: &str, _: &SearchOptions) -> Result<SearchResults, SearchError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(SearchResults {
            content: format!("Title: Fallback\nURL: {FALLBACK_URL}\n"),
            result_count: 1,
            request_id: None,
            usage: None,
        })
    }
}

#[derive(Default)]
struct Trace {
    /// `(request, input bytes, cached bytes)` for every Chat Completions request.
    chats: Vec<(Value, u64, u64)>,
    /// `(Authorization, X-NW-Tools-Opt-Out, x-opencode-session, User-Agent)` per chat.
    chat_headers: Vec<[Option<String>; 4]>,
    searches: Vec<(Value, [Option<String>; 2])>,
    prompts: Vec<Vec<u8>>,
}

impl Trace {
    // Independent input-derived cache oracle: one synthetic token per byte, with the
    // request settings first and the messages in order after them.
    fn chat(&mut self, request: &Request) -> (Value, u64, u64) {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let mut settings = body.clone();
        let messages = settings
            .as_object_mut()
            .unwrap()
            .remove("messages")
            .unwrap();
        for key in ["stream", "stream_options"] {
            settings.as_object_mut().unwrap().remove(key);
        }
        let mut bytes = serde_json::to_vec(&settings).unwrap();
        bytes.push(b'\n');
        for message in messages.as_array().unwrap() {
            bytes.extend(serde_json::to_vec(message).unwrap());
            bytes.push(b'\n');
        }
        let cached = self
            .prompts
            .iter()
            .map(|old| old.iter().zip(&bytes).take_while(|(a, b)| a == b).count() as u64)
            .max()
            .unwrap_or(0);
        let input = bytes.len() as u64;
        self.prompts.push(bytes);
        self.chat_headers.push(
            [
                "authorization",
                "x-nw-tools-opt-out",
                "x-opencode-session",
                "user-agent",
            ]
            .map(|name| header_of(request, name)),
        );
        self.chats.push((body.clone(), input, cached));
        (body, input, cached)
    }
}

fn header_of(request: &Request, name: &str) -> Option<String> {
    request
        .headers
        .get(name)
        .map(|value| value.to_str().unwrap().to_owned())
}

fn data(frames: &[Value]) -> String {
    let mut body: String = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();
    body.push_str("data: [DONE]\n\n");
    body
}

/// Chat Completions answers chosen by how many tool results the conversation holds:
/// two `web_search` calls in a row, then a final answer.
struct Chat(Arc<Mutex<Trace>>);

impl Respond for Chat {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let (body, input, cached) = self.0.lock().unwrap().chat(request);
        let turn = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .count();
        let usage = json!({"id":"u", "choices":[], "usage":{
            "prompt_tokens":input, "completion_tokens":4, "total_tokens":input + 4,
            "prompt_tokens_details":{"cached_tokens":cached}}});
        let frames = if turn < 2 {
            let arguments = json!({"query":format!("query {turn}"), "max_results":1}).to_string();
            vec![
                json!({"id":"c", "choices":[{"index":0, "delta":{"role":"assistant", "tool_calls":[
                    {"index":0, "id":format!("call-{turn}"), "type":"function",
                     "function":{"name":"web_search", "arguments":arguments}}]},
                    "finish_reason":null}]}),
                json!({"id":"c", "choices":[{"index":0, "delta":{}, "finish_reason":"tool_calls"}]}),
                usage,
            ]
        } else {
            vec![
                json!({"id":"c", "choices":[{"index":0, "delta":{"role":"assistant",
                    "content":"Research complete"}, "finish_reason":null}]}),
                json!({"id":"c", "choices":[{"index":0, "delta":{}, "finish_reason":"stop"}]}),
                usage,
            ]
        };
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(data(&frames))
    }
}

/// `POST /v1/responses` for Neuralwatt's search, answered by `reply`.
struct Search {
    trace: Arc<Mutex<Trace>>,
    reply: Arc<dyn Fn() -> ResponseTemplate + Send + Sync>,
}

impl Respond for Search {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        self.trace.lock().unwrap().searches.push((
            body,
            ["authorization", "x-nw-tools-opt-out"].map(|name| header_of(request, name)),
        ));
        (self.reply)()
    }
}

fn completed_search() -> ResponseTemplate {
    let call = json!({"type":"web_search_call", "id":"ws", "status":"completed",
        "action":{"type":"search", "query":"query"}});
    let message = json!({"type":"message", "id":"m", "role":"assistant", "status":"completed",
        "content":[{"type":"output_text", "text":"A supported answer.", "annotations":[
            {"type":"url_citation", "url":NEURALWATT_URL, "title":"Source"}]}]});
    responses_stream(&[
        json!({"type":"response.output_item.done", "output_index":0, "item":call}),
        json!({"type":"response.output_item.done", "output_index":1, "item":message}),
        json!({"type":"response.completed", "response":{"id":"resp", "status":"completed",
            "output":[call, message],
            "usage":{"input_tokens":30, "output_tokens":5,
                     "input_tokens_details":{"cached_tokens":0}}}}),
    ])
}

fn blank_call_id() -> ResponseTemplate {
    let call = json!({"type":"web_search_call", "id":"   ", "status":"completed",
        "action":{"type":"search", "query":"query"}});
    let message = json!({"type":"message", "id":"m", "role":"assistant", "status":"completed",
        "content":[{"type":"output_text", "text":"A supported answer.", "annotations":[
            {"type":"url_citation", "url":NEURALWATT_URL, "title":"Source"}]}]});
    responses_stream(
        &[json!({"type":"response.completed", "response":{"id":"resp",
        "status":"completed", "output":[call, message],
        "usage":{"input_tokens":30, "output_tokens":5}}})],
    )
}

fn text_only() -> ResponseTemplate {
    let message = json!({"type":"message", "id":"m", "role":"assistant", "status":"completed",
        "content":[{"type":"output_text", "text":"See https://elsewhere.example for it."}]});
    responses_stream(&[
        json!({"type":"response.output_item.done", "output_index":0, "item":message}),
        json!({"type":"response.completed", "response":{"id":"resp", "status":"completed",
            "output":[message],
            "usage":{"input_tokens":30, "output_tokens":5}}}),
    ])
}

fn responses_stream(events: &[Value]) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(
        events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>(),
        "text/event-stream",
    )
}

fn failure(status: u16, code: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({"error":{
        "message":"provider text that must never decide anything",
        "type":"invalid_request_error", "code":code}}))
}

/// An error far larger than the part of a body the client keeps to judge it.
fn long_failure(code: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"error":{
        "message":"provider text that must never decide anything ".repeat(5_000),
        "type":"invalid_request_error", "code":code}}))
}

struct Outcome {
    trace: Trace,
    events: Vec<Event>,
    fallback_calls: usize,
    /// The content of every tool message in the final chat request.
    tool_results: Vec<String>,
}

fn model(
    kind: &str,
    base_url: String,
    bus: Arc<EventBus>,
) -> (Arc<dyn runtime::AgentModel>, tempfile::TempDir) {
    let (key_env, model) = if kind == "neuralwatt" {
        ("NEURALWATT_API_KEY", "nw-small")
    } else {
        ("OPENCODE_API_KEY", "kimi-k3")
    };
    let profile = serde_json::from_value(json!({"type":kind, "base_url":base_url})).unwrap();
    let config = config::Config {
        providers: BTreeMap::from([("gateway".into(), profile)]),
        routing: config::RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: BTreeMap::from([(
                "web_researcher".into(),
                vec![config::RouteCandidateConfig {
                    profile: "gateway".into(),
                    model: Some(model.into()),
                    auto: false,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }],
            )]),
        },
        agents: config::AgentsConfig {
            roles: config::types::agents::AdditionalRoleBindings {
                web_researcher: config::RoleBindingConfig {
                    models: vec![config::ChainEntryConfig::with_effort(
                        "web_researcher",
                        "low",
                    )],
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(
        sandbox::credential::FileCredentialStore::open(directory.path().join("credentials"))
            .unwrap(),
    );
    let model = runtime::compose::compose_routed_model(
        &config,
        routing::ComposeDeps {
            credential_store: store,
            event_bus: Some(bus),
            env: Arc::new(routing::MapEnv::from_iter([(
                key_env,
                "fixture-gateway-key",
            )])),
            catalog: model::ModelCatalog::new(),
            factory: Default::default(),
        },
        Some(test_support::model_catalog_dir()),
    )
    .unwrap();
    (
        Arc::new(runtime::compose::SwitchableModel::new(model)),
        directory,
    )
}

/// One researcher run: Chat → web_search → Chat → web_search → Chat.
async fn research(
    kind: &str,
    runs: usize,
    search: Option<Arc<dyn Fn() -> ResponseTemplate + Send + Sync>>,
) -> Outcome {
    let server = MockServer::start().await;
    let bus = Arc::new(EventBus::new(1024));
    let mut events = bus.subscribe();
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (chat_path, models_path, base, model_id) = if kind == "neuralwatt" {
        (
            "/v1/chat/completions",
            "/v1/models",
            format!("{}/v1", server.uri()),
            "nw-small",
        )
    } else {
        (
            "/inference/go/openai/v1/chat/completions",
            "/inference/go/v1/models",
            format!("{}/inference/go", server.uri()),
            "kimi-k3",
        )
    };
    // The route is verified against the keyed model list before the first turn.
    Mock::given(method("GET"))
        .and(path(models_path))
        .and(header("authorization", "Bearer fixture-gateway-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":[{"id":model_id, "object":"model", "type":"chat"}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(chat_path))
        .respond_with(Chat(trace.clone()))
        .expect(3 * runs as u64)
        .mount(&server)
        .await;
    if let Some(reply) = &search {
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(Search {
                trace: trace.clone(),
                reply: reply.clone(),
            })
            .expect(2)
            .mount(&server)
            .await;
    }
    let (model, _directory) = model(kind, base, bus.clone());
    let fallback_calls = Arc::new(AtomicUsize::new(0));
    let legacy = || -> Arc<dyn SearchProvider> { Arc::new(Counting(fallback_calls.clone())) };
    let mut executor = ToolExecutor::new(bus.clone());
    executor
        .register(Arc::new(
            WebSearch::for_providers(legacy(), legacy()).with_hosted_search_fallback(legacy()),
        ))
        .unwrap();
    let runtime = AgentRuntime::new(bus, Arc::new(executor), model);
    runtime.set_web_tools_enabled(true);
    let mut seen = Vec::new();
    for _ in 0..runs {
        let run = runtime.delegate_background(
            Role::WebResearcher,
            "Research the topic and check a second source.".into(),
            RunConfig::default(),
        );
        assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);
        seen.extend(crate::through_phase(&mut events, run, AgentRunPhase::Done).await);
    }
    let trace = std::mem::take(&mut *trace.lock().unwrap());
    let tool_results = trace.chats.last().map_or_else(Vec::new, |(body, _, _)| {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].to_string())
            .collect()
    });
    Outcome {
        trace,
        events: seen,
        fallback_calls: fallback_calls.load(Ordering::SeqCst),
        tool_results,
    }
}

fn requests_of(events: &[Event], purpose: RequestPurpose) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(&event.kind, EventKind::Provider(ProviderEvent::RequestCompleted {
                purpose: Some(found), ..
            }) if *found == purpose)
        })
        .count()
}

/// The chat prefix, ToolResults and cache baseline are untouched by the searches between.
fn assert_chat_cache_contract(outcome: &Outcome, chats: usize) {
    let trace = &outcome.trace;
    assert_eq!(trace.chats.len(), chats);
    for pair in trace.chats.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0].0, &pair[1].0).unwrap();
        assert_eq!(
            pair[1].2, pair[0].1,
            "input-derived cache must retain the whole previous prompt"
        );
    }
    let chat_ids: Vec<_> = outcome
        .events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                request_id,
                purpose: Some(RequestPurpose::Agent),
                ..
            }) => Some(request_id),
            _ => None,
        })
        .collect();
    let observations: Vec<_> = outcome
        .events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::CacheReuseObserved { comparison, .. }) => {
                Some(comparison)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        observations.len(),
        chats,
        "a search must not observe or replace the chat cache baseline"
    );
    // The first chat read nothing from cache, so the second has no baseline to compare; the
    // third is compared with the second chat, not with the search between them.
    assert!(matches!(
        observations[1],
        CacheComparison::NoBaseline { .. }
    ));
    assert!(
        matches!(observations[2], CacheComparison::Compared { previous_request_id, .. } if previous_request_id == chat_ids[1])
    );
    assert!(outcome.events.iter().all(
        |event| !matches!(&event.kind, EventKind::Diagnostic(d) if d.code == "CacheRegression")
    ));
}

fn assert_neuralwatt_chat_and_search_wire(outcome: &Outcome) {
    for headers in &outcome.trace.chat_headers {
        assert_eq!(headers[0].as_deref(), Some("Bearer fixture-gateway-key"));
        assert_eq!(headers[1].as_deref(), Some("true"), "chat opts out");
        assert_eq!(headers[2], None);
    }
    for (body, headers) in &outcome.trace.searches {
        assert_eq!(headers[0].as_deref(), Some("Bearer fixture-gateway-key"));
        assert_eq!(headers[1], None, "search never carries the chat opt-out");
        assert_eq!(body["model"], "nw-small");
        assert_eq!(body["tools"], json!([{"type":"web_search"}]));
        assert_eq!(body["tool_choice"], "required");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert!(body.get("previous_response_id").is_none());
        assert!(body.get("messages").is_none());
    }
}

#[tokio::test]
async fn neuralwatt_search_succeeds_without_touching_the_chat_prefix_or_fallback() {
    let outcome = research("neuralwatt", 1, Some(Arc::new(completed_search))).await;

    assert_chat_cache_contract(&outcome, 3);
    assert_neuralwatt_chat_and_search_wire(&outcome);
    assert_eq!(outcome.trace.searches.len(), 2);
    assert_eq!(outcome.fallback_calls, 0);
    assert_eq!(requests_of(&outcome.events, RequestPurpose::WebSearch), 2);
    assert_eq!(requests_of(&outcome.events, RequestPurpose::Agent), 3);
    assert_eq!(outcome.tool_results.len(), 2);
    for result in &outcome.tool_results {
        assert!(result.contains(NEURALWATT_URL), "{result}");
        assert!(!result.contains(FALLBACK_URL));
    }
}

#[tokio::test]
async fn an_incompatible_search_reply_falls_back_once_per_search_and_keeps_the_chat_cache() {
    for reply in [
        text_only as fn() -> ResponseTemplate,
        || failure(400, "unsupported_tool_type"),
        || failure(429, "rate_limit_exceeded"),
        || failure(503, "unavailable"),
        blank_call_id,
    ] {
        let outcome = research("neuralwatt", 1, Some(Arc::new(reply))).await;

        assert_chat_cache_contract(&outcome, 3);
        assert_neuralwatt_chat_and_search_wire(&outcome);
        assert_eq!(outcome.trace.searches.len(), 2);
        assert_eq!(
            outcome.fallback_calls, 2,
            "one fallback for each of the two searches, never a second per search"
        );
        for result in &outcome.tool_results {
            assert!(result.contains(FALLBACK_URL), "{result}");
        }
    }
}

#[tokio::test]
async fn explicit_provider_errors_are_not_searched_again_elsewhere() {
    for reply in [
        || failure(401, "invalid_api_key"),
        || failure(403, "forbidden"),
        || failure(404, "model_not_found"),
        || failure(400, "invalid_request"),
        || failure(200, "invalid_api_key"),
        || failure(200, "model_not_found"),
        // An unsupported-tool code means "fall back" only as an HTTP 400.
        || failure(200, "unsupported_tool_type"),
        || long_failure("invalid_api_key"),
        || long_failure("model_not_found"),
    ] {
        let outcome = research("neuralwatt", 1, Some(Arc::new(reply))).await;

        assert_chat_cache_contract(&outcome, 3);
        assert_eq!(outcome.trace.searches.len(), 2);
        assert_eq!(outcome.fallback_calls, 0);
        for result in &outcome.tool_results {
            assert!(!result.contains(FALLBACK_URL), "{result}");
        }
    }
}

#[tokio::test]
async fn opencode_go_keeps_its_prefix_and_one_session_per_run() {
    // Go has no hosted search: its web_search goes through the ordinary search chain.
    let outcome = research("opencode-go", 2, None).await;

    assert_eq!(outcome.trace.chats.len(), 6);
    assert_eq!(outcome.fallback_calls, 4);
    for run in outcome.trace.chats.chunks(3) {
        for pair in run.windows(2) {
            assert_append_only(CacheProtocol::OpenAi, &pair[0].0, &pair[1].0).unwrap();
            assert!(pair[1].2 >= pair[0].1, "the previous prompt stays cached");
        }
    }
    let sessions: Vec<_> = outcome
        .trace
        .chat_headers
        .iter()
        .map(|headers| {
            assert_eq!(headers[0].as_deref(), Some("Bearer fixture-gateway-key"));
            assert_eq!(
                headers[1], None,
                "the Neuralwatt opt-out is Neuralwatt's alone"
            );
            assert!(
                headers[3]
                    .as_deref()
                    .is_some_and(|agent| agent.starts_with("evorch/"))
            );
            headers[2].clone().expect("every Go request has a session")
        })
        .collect();
    assert!(sessions[..3].iter().all(|s| s == &sessions[0]));
    assert!(sessions[3..].iter().all(|s| s == &sessions[3]));
    assert_ne!(sessions[0], sessions[3], "another run is another session");
}

const LISTING_SECRET: &str = "SYNTHETIC-LISTING-SECRET-7f3a";

// Given: a gateway whose first model listing fails with text that carries a secret
// When: a run is admitted against it
// Then: the run stops before any inference, and no event, diagnostic or error text of
//       the run carries the secret
#[tokio::test]
async fn a_failed_first_listing_stops_the_run_without_leaking_response_text() {
    for kind in ["neuralwatt", "opencode-go"] {
        for listing in [
            ResponseTemplate::new(500).set_body_string(LISTING_SECRET),
            ResponseTemplate::new(200)
                .set_body_string(format!("{{\"data\":\"{LISTING_SECRET}\"}}")),
        ] {
            let server = MockServer::start().await;
            let (models_path, base) = if kind == "neuralwatt" {
                ("/v1/models", format!("{}/v1", server.uri()))
            } else {
                (
                    "/inference/go/v1/models",
                    format!("{}/inference/go", server.uri()),
                )
            };
            Mock::given(method("GET"))
                .and(path(models_path))
                .respond_with(listing)
                .mount(&server)
                .await;
            let bus = Arc::new(EventBus::new(256));
            let mut events = bus.subscribe();
            let (model, _directory) = model(kind, base, bus.clone());
            let runtime =
                AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus.clone())), model);
            let run = runtime.delegate_background(
                Role::WebResearcher,
                "Research the topic.".into(),
                RunConfig::default(),
            );

            let result = runtime.wait(run).await;
            bus.emit(event_bus::Event::new(
                event_bus::MessageEvent::MessageDelta {
                    delta: String::new(),
                    run_id: None,
                },
            ));
            let mut diagnostics = Vec::new();
            loop {
                match events.recv().await.unwrap().kind {
                    EventKind::Message(_) => break,
                    EventKind::Diagnostic(event) => diagnostics.push(event),
                    _ => {}
                }
            }

            let Err(runtime::RuntimeError::Model { reason }) = result else {
                panic!("{kind}: admission must refuse the run: {result:?}");
            };
            assert_eq!(diagnostics.len(), 1, "{kind}");
            let everything = format!("{reason} {diagnostics:?}");
            assert!(!everything.contains(LISTING_SECRET), "{kind}: {everything}");
            assert!(!everything.contains("fixture-gateway-key"), "{kind}");
            assert!(!everything.contains(&server.uri()), "{kind}: {everything}");
            let requests = server.received_requests().await.unwrap();
            assert!(
                requests
                    .iter()
                    .all(|request| request.method.as_str() == "GET"),
                "{kind}: nothing but the listing was sent"
            );
        }
    }
}
