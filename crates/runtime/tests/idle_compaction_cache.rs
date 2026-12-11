//! Idle compaction through the runtime, routing and HTTP/SSE: the summary of a waiting
//! conversation reuses the prompt cache prefix of its last request, and the history it
//! replaces is the one boundary the following requests build on.
//!
//! Cache tokens are derived from the captured input bytes of each request, never from
//! fixed usage numbers, and time is a manual clock: nothing here sleeps.
mod support;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use config::{
    ApiProtocolConfig, Config, CredentialRefConfig, IdleDelay, IdleProviderConfig,
    ModelEntryConfig, ProviderProfileConfig, ProviderTypeConfig, RouteCandidateConfig,
};
use event_bus::{
    AgentRunPhase, CompactionEvent, CompactionReason, Event, EventBus, EventKind, EventReceiver,
    LifecycleEvent, WaitingCause,
};
use mock_openai::cache_contract::{
    CacheProtocol, assert_append_only, assert_compaction_transition,
};
use mock_openai::claude_contract::claude_model_input;
use routing::MapEnv;
use runtime::idle_compaction::{IdleClock, ManualArchive, ManualIdleClock, ThreadArchive};
use runtime::{
    AgentRuntime, ModelSource, Role, RunConfig, RunId, RuntimeComposition, compose_runtime,
};
use sandbox::credential::{CredentialStore, FileCredentialStore, Secret};
use serde_json::{Value, json};
use tokio::sync::watch;
use tools::{Permissions, Tool, ToolError, ToolExecutor, ToolResult};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const MODEL: &str = "claude-sonnet-4-6";
const SUMMARY_MARKER: &str = "one-off request to write a continuation checkpoint";
const SUMMARY_TEXT: &str = "Idle checkpoint: goal kept, older analysis summarized.";

struct Read;

#[async_trait::async_trait]
impl Tool for Read {
    fn name(&self) -> &'static str {
        "read"
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{"index":{"type":"integer"}},"required":["index"]})
    }
    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }
    async fn execute(&self, input: Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success(
            format!("evidence from read {}\n", input["index"]).repeat(100),
        ))
    }
}

struct Captured {
    wire: Value,
    model_input: Value,
    prompt: Vec<u8>,
    cached: u64,
    summary: bool,
}

/// What the mock answers to the next ordinary request.
#[derive(Clone)]
enum Reply {
    Tool,
    Text(String),
}

/// What the mock answers to an idle summary request.
#[derive(Clone)]
enum SummaryReply {
    ToolUse,
    /// Answers only after a real delay, which a cancelled request never waits out.
    Slow,
}

#[derive(Default)]
struct EndpointState {
    captured: Vec<Captured>,
    replies: VecDeque<Reply>,
    summaries: VecDeque<SummaryReply>,
    /// Advances this clock by the amount while an ordinary reply is produced, like a
    /// slow provider response.
    slow_reply: Option<(Arc<ManualIdleClock>, Duration)>,
}

#[derive(Clone)]
struct ClaudeEndpoint {
    state: Arc<Mutex<EndpointState>>,
    count: Arc<watch::Sender<usize>>,
    /// The plain Anthropic API (`x-api-key`, no billing envelope) instead of the subscription.
    api: bool,
}

impl ClaudeEndpoint {
    fn new(api: bool) -> Self {
        Self {
            state: Arc::default(),
            count: Arc::new(watch::channel(0).0),
            api,
        }
    }

    fn script(&self, replies: impl IntoIterator<Item = Reply>) {
        self.state.lock().unwrap().replies.extend(replies);
    }

    fn script_summaries(&self, replies: impl IntoIterator<Item = SummaryReply>) {
        self.state.lock().unwrap().summaries.extend(replies);
    }

    fn captured_len(&self) -> usize {
        self.state.lock().unwrap().captured.len()
    }

    async fn wait_for_requests(&self, expected: usize) {
        let mut count = self.count.subscribe();
        while *count.borrow_and_update() < expected {
            count.changed().await.unwrap();
        }
    }
}

fn is_summary_request(model_input: &Value) -> bool {
    model_input["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|message| message["content"].as_array())
        .and_then(|blocks| blocks.first())
        .and_then(|block| block["text"].as_str())
        .is_some_and(|text| text.contains(SUMMARY_MARKER))
}

impl Respond for ClaudeEndpoint {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        // This independent decoder verifies the fingerprint and checksum before
        // removing only the billing envelope and normalizing the one-hour marker.
        let model_input = if self.api {
            serde_json::from_slice(&request.body).unwrap()
        } else {
            claude_model_input(&request.body).unwrap()
        };
        let wire: Value = serde_json::from_slice(&request.body).unwrap();
        let mut normalized = model_input.clone();
        for message in normalized["messages"].as_array_mut().unwrap() {
            for block in message["content"].as_array_mut().unwrap() {
                if block.get("cache_control") == Some(&json!({"type":"ephemeral"})) {
                    block.as_object_mut().unwrap().remove("cache_control");
                }
            }
        }
        let messages = normalized
            .as_object_mut()
            .unwrap()
            .remove("messages")
            .unwrap();
        normalized.as_object_mut().unwrap().remove("stream");
        let mut prompt = serde_json::to_vec(&normalized).unwrap();
        for message in messages.as_array().unwrap() {
            prompt.extend(serde_json::to_vec(message).unwrap());
        }
        let summary = is_summary_request(&model_input);
        let mut state = self.state.lock().unwrap();
        let cached = state
            .captured
            .iter()
            .map(|old| {
                old.prompt
                    .iter()
                    .zip(&prompt)
                    .take_while(|(a, b)| a == b)
                    .count()
            })
            .max()
            .unwrap_or(0) as u64;
        let total = prompt.len() as u64;
        let index = state.captured.len();
        state.captured.push(Captured {
            wire,
            model_input,
            prompt,
            cached,
            summary,
        });
        let mut delay = None;
        let (block, reason) = if summary {
            match state.summaries.pop_front() {
                Some(SummaryReply::ToolUse) => (
                    json!({"type":"tool_use","id":"idle-tool","name":"_read","input":{"index":9}}),
                    "tool_use",
                ),
                Some(SummaryReply::Slow) => {
                    delay = Some(Duration::from_secs(120));
                    (json!({"type":"text","text":SUMMARY_TEXT}), "end_turn")
                }
                None => (json!({"type":"text","text":SUMMARY_TEXT}), "end_turn"),
            }
        } else {
            if let (Some((clock, by)), Some(Reply::Text(_))) =
                (&state.slow_reply, state.replies.front())
            {
                clock.advance(*by);
            }
            match state.replies.pop_front() {
                Some(Reply::Tool) => (
                    json!({"type":"tool_use","id":format!("read-{index}"),"name":"_read","input":{"index":index}}),
                    "tool_use",
                ),
                Some(Reply::Text(text)) => (json!({"type":"text","text":text}), "end_turn"),
                None => {
                    return ResponseTemplate::new(400).set_body_json(json!({
                        "type":"error","error":{"type":"invalid_request_error","message":"unexpected extra model request"}
                    }));
                }
            }
        };
        drop(state);
        self.count.send_modify(|count| *count += 1);
        let events = [
            (
                "message_start",
                json!({"type":"message_start","message":{"id":format!("msg-{index}"),"type":"message","role":"assistant","model":MODEL,"content":[],"usage":{"input_tokens":total-cached,"output_tokens":0,"cache_read_input_tokens":cached}}}),
            ),
            (
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":block}),
            ),
            (
                "content_block_stop",
                json!({"type":"content_block_stop","index":0}),
            ),
            (
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":1}}),
            ),
            ("message_stop", json!({"type":"message_stop"})),
        ];
        let response = ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(
                events
                    .into_iter()
                    .map(|(name, value)| format!("event: {name}\ndata: {value}\n\n"))
                    .collect::<String>(),
            );
        match delay {
            Some(delay) => response.set_delay(delay),
            None => response,
        }
    }
}

fn long_text(label: &str) -> String {
    format!("{label} analysis that may be summarized. ").repeat(60)
}

struct World {
    _directory: tempfile::TempDir,
    _review_storage: support::ReviewStorage,
    _server: MockServer,
    endpoint: ClaudeEndpoint,
    runtime: AgentRuntime,
    clock: Arc<ManualIdleClock>,
    receiver: EventReceiver,
    events: Vec<Event>,
    run: RunId,
    config: Config,
    decisions: watch::Receiver<u64>,
    archive: Arc<ManualArchive>,
    expected_decisions: u64,
    swap: Option<ModelSwap>,
}

const THREAD: &str = "idle-thread";

/// Replaces the live model with one composed from a config, as a settings reload does.
type ModelSwap = Box<dyn Fn(&Config)>;

fn routed_model(
    config: &Config,
    store: Arc<FileCredentialStore>,
    bus: Arc<EventBus>,
) -> Arc<runtime::compose::RoutedModel> {
    runtime::compose::compose_routed_model(
        config,
        routing::ComposeDeps {
            credential_store: store,
            event_bus: Some(bus),
            env: Arc::new(MapEnv::default()),
            catalog: model::ModelCatalog::new(),
            factory: Default::default(),
        },
        Some(test_support::model_catalog_dir()),
    )
    .unwrap()
}

fn base_config(server_uri: &str) -> Config {
    let mut config = Config::default();
    config.providers.insert(
        "claude".into(),
        ProviderProfileConfig {
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            provider_type: ProviderTypeConfig::AnthropicSubscription,
            api_protocol: ApiProtocolConfig::AnthropicMessages,
            base_url: server_uri.to_owned(),
            credential: CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: "claude".into(),
            },
            models: vec![ModelEntryConfig::enabled(MODEL)],
            default_model: MODEL.into(),
            excluded_models: vec![],
            edit_tool: None,
            show_quota: None,
            backend: Some(config::ProviderBackendConfig::Native),
            sdk_live: None,
            sdk_fallback: None,
            max_concurrent_requests: None,
        },
    );
    config.routing.routes.insert(
        "worker".into(),
        vec![RouteCandidateConfig {
            profile: "claude".into(),
            ..Default::default()
        }],
    );
    config.compaction.context_window_tokens = 100_000;
    config.compaction.keep_recent_tokens = 300;
    config.compaction.idle.enabled = true;
    config.compaction.idle.threshold_percent = 10;
    config.compaction.idle.providers.insert(
        "claude".into(),
        IdleProviderConfig {
            delay: IdleDelay::Minutes(4),
            ..Default::default()
        },
    );
    config
}

impl World {
    async fn start(adjust: impl FnOnce(&mut Config)) -> Self {
        Self::start_with(adjust, false).await
    }

    /// `swappable` composes the model by hand so a test can replace it, as a settings reload
    /// does.
    async fn start_with(adjust: impl FnOnce(&mut Config), swappable: bool) -> Self {
        let server = MockServer::start().await;
        let directory = tempfile::tempdir().unwrap();
        let mut config = base_config(&server.uri());
        adjust(&mut config);
        let api = config.providers["claude"].provider_type == ProviderTypeConfig::Anthropic;
        let endpoint = ClaudeEndpoint::new(api);
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data":[{"id":MODEL}],"has_more":false})),
            )
            .mount(&server)
            .await;
        let post = Mock::given(method("POST")).and(path("/v1/messages"));
        let post = if api {
            post.and(header("x-api-key", "fixture-api-key"))
        } else {
            post.and(header("authorization", "Bearer fixture-idle-token"))
        };
        post.respond_with(endpoint.clone()).mount(&server).await;
        let store =
            Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
        let secret = if api {
            "fixture-api-key".to_owned()
        } else {
            json!({"access_token":"fixture-idle-token","refresh_token":"fixture-refresh","expires_at":4102444800u64}).to_string()
        };
        store.set("claude", &Secret::from(secret)).unwrap();
        let bus = Arc::new(EventBus::new(4096));
        let receiver = bus.subscribe();
        let mut executor = ToolExecutor::new(bus.clone());
        executor.register(Arc::new(Read)).unwrap();
        let clock = ManualIdleClock::new();
        let switchable = swappable.then(|| {
            Arc::new(runtime::compose::SwitchableModel::new(routed_model(
                &config,
                store.clone(),
                bus.clone(),
            )))
        });
        let swap = switchable.clone().map(|model| {
            let (store, bus) = (store.clone(), bus.clone());
            Box::new(move |config: &Config| {
                model.replace(routed_model(config, store.clone(), bus.clone()));
            }) as ModelSwap
        });
        let runtime = compose_runtime(RuntimeComposition {
            model_catalog_dir: Some(test_support::model_catalog_dir()),
            user_config_dir: Some(directory.path().join("empty-user-config")),
            config: &config,
            bus,
            executor: Arc::new(executor),
            credential_store: store,
            env: Arc::new(MapEnv::default()),
            model_source: match &switchable {
                Some(model) => ModelSource::Fixed(model.clone()),
                None => ModelSource::Configured,
            },
            workspace: None,
        })
        .unwrap()
        .runtime
        .with_compaction(config.compaction.clone())
        .with_idle_clock(clock.clone());
        runtime
            .set_project_root(directory.path().canonicalize().unwrap())
            .unwrap();
        let review_storage = support::ReviewStorage::new();
        review_storage.attach(&runtime);
        let decisions = runtime.idle_decisions();
        let archive = ManualArchive::new();
        archive.set(THREAD, ThreadArchive::Active);
        runtime.set_thread_archive_authority(archive.clone());
        let run = runtime.reserve_run_id();
        runtime.bind_thread_root(THREAD, run).unwrap();
        runtime
            .spawn_reserved(
                run,
                None,
                Role::Worker,
                "Preserve this original goal",
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    conversation: true,
                    ..Default::default()
                },
            )
            .unwrap();
        Self {
            _directory: directory,
            _review_storage: review_storage,
            _server: server,
            endpoint,
            runtime,
            clock,
            receiver,
            events: Vec::new(),
            run,
            config,
            decisions,
            archive,
            expected_decisions: 0,
            swap,
        }
    }

    /// Reads events until the run reaches a completed turn's wait, then until that wait
    /// has decided whether to reserve a deadline.
    async fn until_turn_completed(&mut self) {
        loop {
            let event = self.receiver.recv().await.unwrap();
            let done = matches!(
                &event.kind,
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to: AgentRunPhase::Waiting,
                    waiting: Some(WaitingCause::TurnCompleted),
                    ..
                }) if run_id == &self.run.to_string()
            );
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
                &event.kind
                && run_id == &self.run.to_string()
                && matches!(
                    to,
                    AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                )
            {
                panic!("run ended unexpectedly: {event:?}");
            }
            self.events.push(event);
            if done {
                break;
            }
        }
        self.expected_decisions += 1;
        let expected = self.expected_decisions;
        self.decisions
            .wait_for(|decided| *decided >= expected)
            .await
            .unwrap();
    }

    async fn until(&mut self, mut predicate: impl FnMut(&Event) -> bool) {
        loop {
            let event = self.receiver.recv().await.unwrap();
            let done = predicate(&event);
            self.events.push(event);
            if done {
                return;
            }
        }
    }

    /// Decisions made so far.
    fn decided(&mut self) -> u64 {
        *self.decisions.borrow_and_update()
    }

    /// Waits until a wait or timer decision beyond `seen` was made.
    async fn until_decided_beyond(&mut self, seen: u64) {
        self.decisions
            .wait_for(|decided| *decided > seen)
            .await
            .unwrap();
        self.expected_decisions = *self.decisions.borrow();
    }

    fn compacted(&self) -> Vec<(CompactionReason, String)> {
        self.events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Compaction(CompactionEvent::Compacted {
                    run_id,
                    reason,
                    checkpoint_id,
                    ..
                }) if run_id == &self.run.to_string() => Some((*reason, checkpoint_id.clone())),
                _ => None,
            })
            .collect()
    }
}

fn text_of(message: &Value) -> String {
    message["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect()
}

fn messages_of(captured: &Captured) -> &Vec<Value> {
    captured.model_input["messages"].as_array().unwrap()
}

fn texts_of(captured: &Captured) -> Vec<String> {
    messages_of(captured).iter().map(text_of).collect()
}

const FOUR_MINUTES: Duration = Duration::from_secs(4 * 60);

impl World {
    /// The goal turn and a second turn, each reading a file once; the second turn's last
    /// request is the one the idle timer is armed from.
    async fn two_turns(&mut self) {
        self.endpoint.script([
            Reply::Tool,
            Reply::Text(long_text("First")),
            Reply::Tool,
            Reply::Text(long_text("Second")),
        ]);
        self.until_turn_completed().await;
        self.runtime
            .send_message(self.run, "Second question".into())
            .unwrap();
        self.until_turn_completed().await;
    }

    async fn ask(&mut self, text: &str, reply: &str) {
        self.endpoint.script([Reply::Text(reply.into())]);
        self.runtime.send_message(self.run, text.into()).unwrap();
        self.until_turn_completed().await;
    }

    async fn until_compacted(&mut self) {
        self.until(|event| {
            matches!(
                &event.kind,
                EventKind::Compaction(CompactionEvent::Compacted { .. })
            )
        })
        .await;
    }

    /// Everything captured so far as (is summary, model input) pairs.
    fn captured(&self) -> std::sync::MutexGuard<'_, EndpointState> {
        self.endpoint.state.lock().unwrap()
    }

    fn summary_requests(&self) -> usize {
        self.captured()
            .captured
            .iter()
            .filter(|captured| captured.summary)
            .count()
    }
}

/// The summary S reuses the whole prefix of the last ordinary request A and only appends
/// the final answer and one instruction.
fn assert_summary_follows(a: &Captured, s: &Captured, question: &str) {
    assert!(!a.summary && s.summary);
    assert_append_only(CacheProtocol::Anthropic, &a.model_input, &s.model_input).unwrap();
    assert!(
        s.cached >= a.prompt.len() as u64,
        "the summary must be served from the whole prefix of the last request: cached {} of {}",
        s.cached,
        a.prompt.len()
    );
    let a_messages = messages_of(a);
    let s_messages = messages_of(s);
    assert_eq!(s_messages.len(), a_messages.len() + 2);
    assert_eq!(s_messages[a_messages.len()]["role"], "assistant");
    let instruction = text_of(s_messages.last().unwrap());
    assert!(instruction.contains(SUMMARY_MARKER));
    assert!(instruction.contains(question), "{instruction}");
    for field in [
        "system",
        "tools",
        "model",
        "max_tokens",
        "thinking",
        "metadata",
    ] {
        assert_eq!(
            a.model_input.get(field),
            s.model_input.get(field),
            "{field} must not change"
        );
    }
    assert_eq!(
        a.wire["system"][1]["cache_control"],
        s.wire["system"][1]["cache_control"]
    );
    let fingerprint = |captured: &Captured| {
        captured.wire["system"][0]["text"]
            .as_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    };
    assert_eq!(fingerprint(a), fingerprint(s));
}

/// Nothing about the summary leaks into an ordinary request.
fn assert_no_summary_in(captured: &Captured) {
    for text in texts_of(captured) {
        assert!(!text.contains(SUMMARY_MARKER), "{text}");
        assert!(!text.contains(SUMMARY_TEXT), "{text}");
    }
}

/// A, the second turn's last ordinary request, is followed by the idle summary S, the
/// resumed request B and the next ordinary request C.
#[tokio::test]
async fn idle_summary_reuses_the_warm_prefix_then_replaces_history_once() {
    let mut world = World::start(|_| {}).await;
    world.two_turns().await;

    // The request left four minutes of warmth; nothing is sent while it lasts.
    world.clock.wait_for_sleepers(1).await;
    assert_eq!(world.endpoint.captured_len(), 4);
    world.clock.advance(FOUR_MINUTES);
    world.until_compacted().await;
    assert_eq!(world.endpoint.captured_len(), 5);
    let compacted = world.compacted();
    assert_eq!(compacted.len(), 1);
    let (reason, checkpoint) = compacted[0].clone();
    assert_eq!(
        reason,
        CompactionReason::Idle {
            delay_minutes: 4,
            threshold_percent: 10
        }
    );
    // The fire time is the end of the cache, not an adjusted time.
    assert_eq!(world.clock.monotonic(), FOUR_MINUTES);

    world.ask("Third question", "Third answer").await;
    world.ask("Fourth question", "Fourth answer").await;
    assert_eq!(
        world.compacted().len(),
        1,
        "the idle compaction happens once"
    );

    let state = world.captured();
    assert_eq!(state.captured.len(), 7);
    let (a, s, b, c) = (
        &state.captured[3],
        &state.captured[4],
        &state.captured[5],
        &state.captured[6],
    );
    assert!(!b.summary && !c.summary);
    assert_summary_follows(a, s, "Second question");
    assert_eq!(
        text_of(&messages_of(s)[messages_of(a).len()]),
        long_text("Second")
    );

    // S -> B: the summary becomes the one history replacement.
    assert_compaction_transition(
        CacheProtocol::Anthropic,
        &a.model_input,
        &b.model_input,
        &checkpoint,
    )
    .unwrap();
    let b_text = texts_of(b);
    assert!(
        b_text.iter().any(|text| text.contains(SUMMARY_TEXT)),
        "{b_text:?}"
    );
    assert!(
        b_text.iter().all(|text| !text.contains(SUMMARY_MARKER)),
        "the instruction is never part of the history"
    );
    assert_eq!(b_text.last().unwrap(), "Third question");

    // B -> C: append-only again, on the new prefix.
    assert_append_only(CacheProtocol::Anthropic, &b.model_input, &c.model_input).unwrap();
    assert!(c.cached >= b.prompt.len() as u64);
}

/// A holds one ordinary checkpoint already: the second idle summary sees the visible
/// history including the old summary, and B carries only the new checkpoint.
#[tokio::test]
async fn a_second_idle_summary_replaces_the_first_checkpoint() {
    let mut world = World::start(|config| {
        config.compaction.idle.threshold_percent = 1;
        config.compaction.max_compactions_per_run = 1;
    })
    .await;
    world.two_turns().await;
    world.clock.wait_for_sleepers(1).await;
    world.clock.advance(FOUR_MINUTES);
    world.until_compacted().await;
    // The idle attempt does not use up the run's compaction budget (max 1 here).
    world.ask("Third question", &long_text("Third")).await;
    world.ask("Fourth question", &long_text("Fourth")).await;
    world.clock.wait_for_sleepers(1).await;
    world.clock.advance(FOUR_MINUTES);
    world.until_compacted().await;
    world.ask("Fifth question", "Fifth answer").await;
    world.ask("Sixth question", "Sixth answer").await;

    let compacted = world.compacted();
    assert_eq!(compacted.len(), 2, "{compacted:?}");
    let first = compacted[0].1.clone();
    let second = compacted[1].1.clone();
    assert_ne!(first, second);
    let state = world.captured();
    let summaries: Vec<usize> = state
        .captured
        .iter()
        .enumerate()
        .filter_map(|(index, captured)| captured.summary.then_some(index))
        .collect();
    assert_eq!(summaries.len(), 2);
    let (s2, a2, b2, c2) = (
        &state.captured[summaries[1]],
        &state.captured[summaries[1] - 1],
        &state.captured[summaries[1] + 1],
        &state.captured[summaries[1] + 2],
    );
    assert!(
        texts_of(a2)
            .iter()
            .any(|text| text.contains(&format!("[COMPACTION CHECKPOINT {first}]"))),
        "A already holds the first checkpoint"
    );
    assert_summary_follows(a2, s2, "Fourth question");
    assert_compaction_transition(
        CacheProtocol::Anthropic,
        &a2.model_input,
        &b2.model_input,
        &second,
    )
    .unwrap();
    let b_text = texts_of(b2);
    assert!(
        b_text
            .iter()
            .all(|text| !text.contains(&format!("[COMPACTION CHECKPOINT {first}]"))),
        "the first checkpoint is replaced: {b_text:?}"
    );
    assert_eq!(
        b_text
            .iter()
            .filter(|text| text.contains("[COMPACTION CHECKPOINT"))
            .count(),
        1
    );
    assert_append_only(CacheProtocol::Anthropic, &b2.model_input, &c2.model_input).unwrap();
    assert!(c2.cached >= b2.prompt.len() as u64);
}

/// An input that arrives while the summary request is outstanding wins at once: the
/// resumed request does not wait for the summary and the cache contract holds with the
/// discarded summary left out of the conversation.
#[tokio::test]
async fn an_input_during_the_summary_request_discards_it() {
    let mut world = World::start(|_| {}).await;
    world.two_turns().await;
    world.endpoint.script_summaries([SummaryReply::Slow]);
    world.clock.wait_for_sleepers(1).await;
    world.clock.advance(FOUR_MINUTES);
    world.endpoint.wait_for_requests(5).await;
    assert_eq!(world.summary_requests(), 1);

    // The mock never answers the summary; the next ordinary request still goes out.
    world.ask("Third question", "Third answer").await;
    world.ask("Fourth question", "Fourth answer").await;

    assert!(world.compacted().is_empty(), "{:?}", world.compacted());
    let state = world.captured();
    let ordinary: Vec<&Captured> = state
        .captured
        .iter()
        .filter(|captured| !captured.summary)
        .collect();
    assert_eq!(ordinary.len(), 6);
    let (a, b, c) = (ordinary[3], ordinary[4], ordinary[5]);
    assert_append_only(CacheProtocol::Anthropic, &a.model_input, &b.model_input).unwrap();
    assert!(
        b.cached >= a.prompt.len() as u64,
        "the next request builds on A, not on the discarded summary"
    );
    assert_append_only(CacheProtocol::Anthropic, &b.model_input, &c.model_input).unwrap();
    assert!(c.cached >= b.prompt.len() as u64);
    assert_no_summary_in(b);
    assert_no_summary_in(c);
    let third = texts_of(b)
        .iter()
        .filter(|text| text.as_str() == "Third question")
        .count();
    assert_eq!(third, 1, "the input is adopted exactly once");
    assert_eq!(
        messages_of(b).len(),
        messages_of(a).len() + 2,
        "A, its final answer and the new question: no checkpoint, no instruction"
    );
    // The summary lost to the input, so its replacement boundary was never committed: no
    // request is explained by one, and none is reported as unexpected.
    let diagnoses = support::agent_diagnoses(&world.events);
    assert_eq!(diagnoses.len(), ordinary.len());
    for diagnosis in diagnoses.iter().skip(1) {
        assert_eq!(
            diagnosis.as_ref().unwrap().outcome,
            event_bus::CacheInputOutcome::Stable,
            "{diagnoses:?}"
        );
    }
}

/// A tool call in the summary is never executed; the failure falls back to the
/// structural summary, which is the only thing that can commit.
#[tokio::test]
async fn a_tool_call_in_the_summary_is_not_executed_and_not_a_success() {
    let mut world = World::start(|_| {}).await;
    world.two_turns().await;
    world.endpoint.script_summaries([SummaryReply::ToolUse]);
    world.clock.wait_for_sleepers(1).await;
    world.clock.advance(FOUR_MINUTES);
    world.until_compacted().await;
    let compacted = world.compacted();
    assert_eq!(compacted.len(), 1);
    let state = world.captured();
    let summary = state.captured.iter().find(|c| c.summary).unwrap();
    assert!(
        !texts_of(summary)
            .iter()
            .any(|t| t.contains("evidence from read 9")),
        "the tool call of the answer was not executed"
    );
    assert_eq!(
        state.captured.iter().filter(|c| c.summary).count(),
        1,
        "no other model is asked and nothing is retried"
    );
}

/// The timer: waits for the end of the cache, and for a minute of idleness when that
/// comes later, but never beyond the tolerance.
#[tokio::test]
async fn the_fire_time_follows_the_cache_end_and_the_minimum_idle_time() {
    // The reply took 195 seconds: the run goes idle 45 seconds before the cache ends.
    let mut world = World::start(|_| {}).await;
    world
        .endpoint
        .script([Reply::Tool, Reply::Text(long_text("First")), Reply::Tool]);
    world.until_turn_completed().await;
    world.endpoint.state.lock().unwrap().slow_reply =
        Some((world.clock.clone(), Duration::from_secs(195)));
    world
        .runtime
        .send_message(world.run, "Second question".into())
        .unwrap();
    world.endpoint.script([Reply::Text(long_text("Second"))]);
    world.until_turn_completed().await;
    world.endpoint.state.lock().unwrap().slow_reply = None;
    world.clock.wait_for_sleepers(1).await;
    assert_eq!(world.summary_requests(), 0);
    // Cache end (240 s) passed 45 s after idle; the minimum idle time ends at 255 s.
    world.clock.advance(Duration::from_secs(60));
    assert_eq!(world.clock.monotonic(), Duration::from_secs(255));
    world.until_compacted().await;
    assert_eq!(world.summary_requests(), 1);
}

#[tokio::test]
async fn a_cache_that_ends_within_the_minimum_idle_time_is_skipped() {
    let mut world = World::start(|_| {}).await;
    world
        .endpoint
        .script([Reply::Tool, Reply::Text(long_text("First")), Reply::Tool]);
    world.until_turn_completed().await;
    world.endpoint.state.lock().unwrap().slow_reply =
        Some((world.clock.clone(), Duration::from_secs(220)));
    world
        .runtime
        .send_message(world.run, "Second question".into())
        .unwrap();
    world.endpoint.script([Reply::Text(long_text("Second"))]);
    world.until_turn_completed().await;
    // Waiting a full minute would pass the tolerance: no deadline, nothing is sent.
    assert_eq!(world.clock.sleepers(), 0);
    world.clock.advance(Duration::from_secs(3600));
    world.ask("Third question", "Third answer").await;
    assert_eq!(world.summary_requests(), 0);
    assert!(world.compacted().is_empty());
}

/// A timer that wakes after the machine slept past the cache sends nothing.
#[tokio::test]
async fn a_timer_delayed_by_a_suspend_sends_nothing() {
    let mut world = World::start(|_| {}).await;
    world.two_turns().await;
    world.clock.wait_for_sleepers(1).await;
    let seen = world.decided();
    world
        .clock
        .advance_split(FOUR_MINUTES, FOUR_MINUTES + Duration::from_secs(31));
    world.until_decided_beyond(seen).await;
    assert_eq!(world.summary_requests(), 0);
    assert_eq!(world.clock.sleepers(), 0, "the reservation is gone");
    world.ask("Third question", "Third answer").await;
    assert_eq!(world.summary_requests(), 0);
    assert!(world.compacted().is_empty());
}

/// An archived thread's reservation is cancelled; one archived without a notice is still
/// caught right before sending.
#[tokio::test]
async fn an_archived_thread_is_not_compacted() {
    let mut world = World::start(|_| {}).await;
    world.two_turns().await;
    world.clock.wait_for_sleepers(1).await;
    let seen = world.decided();
    world.archive.set(THREAD, ThreadArchive::Archived);
    world.until_decided_beyond(seen).await;
    assert_eq!(
        world.clock.sleepers(),
        0,
        "the archive cancelled the reservation"
    );
    world.archive.set(THREAD, ThreadArchive::Active);
    world.clock.advance(FOUR_MINUTES);
    world.ask("Third question", "Third answer").await;
    assert_eq!(world.summary_requests(), 0, "a restore does not revive it");

    // Archived by another process: no notice, caught before the request.
    world.endpoint.script([Reply::Text(long_text("Fourth"))]);
    world
        .runtime
        .send_message(world.run, "Fourth question".into())
        .unwrap();
    world.until_turn_completed().await;
    world.clock.wait_for_sleepers(1).await;
    let seen = world.decided();
    world.archive.set_silently(THREAD, ThreadArchive::Archived);
    world.clock.advance(FOUR_MINUTES);
    world.until_decided_beyond(seen).await;
    assert_eq!(world.summary_requests(), 0);
    assert!(world.compacted().is_empty());
}

/// A thread the host cannot confirm as active is never compacted.
#[tokio::test]
async fn an_unknown_archive_state_reserves_nothing() {
    let mut world = World::start(|_| {}).await;
    world.archive.set(THREAD, ThreadArchive::Unknown);
    world.two_turns().await;
    assert_eq!(world.clock.sleepers(), 0);
}

/// The feature is off by default and a live switch cancels a reservation.
#[tokio::test]
async fn the_switch_decides_live_and_defaults_to_off() {
    let mut off = World::start(|config| config.compaction.idle.enabled = false).await;
    off.two_turns().await;
    assert_eq!(off.clock.sleepers(), 0);

    let mut world = World::start(|_| {}).await;
    world.two_turns().await;
    world.clock.wait_for_sleepers(1).await;
    let seen = world.decided();
    let mut disabled = world.config.clone();
    disabled.compaction.idle.enabled = false;
    world.runtime.set_idle_compaction(&disabled);
    world.until_decided_beyond(seen).await;
    assert_eq!(world.clock.sleepers(), 0);
    world.clock.advance(FOUR_MINUTES);
    world.ask("Third question", "Third answer").await;
    assert_eq!(world.summary_requests(), 0);
}

/// A host send that holds its channel permit but has not queued anything yet is an input
/// the timer must not race: no summary request, and the input is adopted once.
#[cfg(feature = "idle-test-support")]
#[tokio::test]
async fn a_send_past_its_permit_stops_the_idle_summary_before_any_request() {
    let mut world = World::start(|_| {}).await;
    world.two_turns().await;
    world.clock.wait_for_sleepers(1).await;
    let pause = world.runtime.pause_next_host_send(world.run).unwrap();
    world.endpoint.script([Reply::Text("Third answer".into())]);
    let runtime = world.runtime.clone();
    let run = world.run;
    let send =
        tokio::task::spawn_blocking(move || runtime.send_message(run, "Third question".into()));
    let reached = pause.reached;
    tokio::task::spawn_blocking(move || reached.recv())
        .await
        .unwrap()
        .unwrap();

    // The send holds its permit; the timer becomes ready and finds it.
    let seen = world.decided();
    world.clock.advance(FOUR_MINUTES);
    world.until_decided_beyond(seen).await;
    assert_eq!(world.summary_requests(), 0);
    assert_eq!(world.endpoint.captured_len(), 4);

    pause.resume.send(()).unwrap();
    send.await.unwrap().unwrap();
    world.until_turn_completed().await;
    assert!(world.compacted().is_empty());
    let state = world.captured();
    assert_eq!(state.captured.len(), 5);
    let b = &state.captured[4];
    assert!(!b.summary);
    assert_eq!(
        texts_of(b)
            .iter()
            .filter(|text| text.as_str() == "Third question")
            .count(),
        1
    );
    assert_no_summary_in(b);
}

/// Two writer-side stops around the fence: an input that wins before the commit takes
/// the fence rolls the replacement back; one that comes after follows the new history.
#[cfg(feature = "idle-test-support")]
mod commit_fence {
    use super::*;
    use runtime::idle_compaction::CommitHooks;

    /// A stop on the writer thread: signals when reached and waits to be released.
    fn stop() -> (
        Box<dyn FnOnce() + Send>,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (reached, wait_reached) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        (
            Box::new(move || {
                let _ = reached.send(());
                let _ = released.recv();
            }),
            wait_reached,
            release,
        )
    }

    async fn paused_send(
        world: &World,
        text: &str,
    ) -> (tokio::task::JoinHandle<()>, std::sync::mpsc::Sender<()>) {
        let pause = world.runtime.pause_next_host_send(world.run).unwrap();
        let runtime = world.runtime.clone();
        let run = world.run;
        let text = text.to_owned();
        let send = tokio::task::spawn_blocking(move || {
            runtime.send_message(run, text).unwrap();
        });
        let reached = pause.reached;
        tokio::task::spawn_blocking(move || reached.recv())
            .await
            .unwrap()
            .unwrap();
        (send, pause.resume)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_input_before_the_fence_rolls_the_replacement_back() {
        let mut world = World::start(|_| {}).await;
        world.two_turns().await;
        let (before, writer_reached, release_writer) = stop();
        world.runtime.hold_next_idle_commit(CommitHooks {
            before: Some(before),
            after: None,
        });
        world.clock.wait_for_sleepers(1).await;
        world.clock.advance(FOUR_MINUTES);
        // The summary came back and its replacement is staged; the writer waits.
        writer_reached.await.unwrap();
        world.endpoint.script([Reply::Text("Third answer".into())]);
        let (send, resume) = paused_send(&world, "Third question").await;
        release_writer.send(()).unwrap();
        resume.send(()).unwrap();
        send.await.unwrap();
        world.until_turn_completed().await;
        world.ask("Fourth question", "Fourth answer").await;

        assert!(world.compacted().is_empty(), "{:?}", world.compacted());
        let state = world.captured();
        let ordinary: Vec<&Captured> = state.captured.iter().filter(|c| !c.summary).collect();
        let (a, b, c) = (ordinary[3], ordinary[4], ordinary[5]);
        assert_append_only(CacheProtocol::Anthropic, &a.model_input, &b.model_input).unwrap();
        assert!(b.cached >= a.prompt.len() as u64);
        assert_append_only(CacheProtocol::Anthropic, &b.model_input, &c.model_input).unwrap();
        assert_no_summary_in(b);
        assert_eq!(
            texts_of(b)
                .iter()
                .filter(|text| text.as_str() == "Third question")
                .count(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_input_after_the_fence_follows_the_new_history() {
        let mut world = World::start(|_| {}).await;
        world.two_turns().await;
        let (after, writer_reached, release_writer) = stop();
        world.runtime.hold_next_idle_commit(CommitHooks {
            before: None,
            after: Some(after),
        });
        world.clock.wait_for_sleepers(1).await;
        world.clock.advance(FOUR_MINUTES);
        // The commit holds the fence and waits at the last step.
        writer_reached.await.unwrap();
        world.endpoint.script([Reply::Text("Third answer".into())]);
        let (send, resume) = paused_send(&world, "Third question").await;
        release_writer.send(()).unwrap();
        resume.send(()).unwrap();
        send.await.unwrap();
        world.until_turn_completed().await;

        let compacted = world.compacted();
        assert_eq!(compacted.len(), 1);
        let state = world.captured();
        let (a, b) = (&state.captured[3], &state.captured[5]);
        assert!(state.captured[4].summary && !b.summary);
        assert_compaction_transition(
            CacheProtocol::Anthropic,
            &a.model_input,
            &b.model_input,
            &compacted[0].1,
        )
        .unwrap();
        assert_eq!(texts_of(b).last().unwrap(), "Third question");
    }
}

/// The plain Anthropic API (no billing envelope, API key) follows the same contract:
/// the summary rides on the last request's prefix and the next request carries the one
/// new checkpoint.
#[tokio::test]
async fn the_anthropic_api_summary_reuses_the_prefix_too() {
    let mut world = World::start(|config| {
        config.providers.get_mut("claude").unwrap().provider_type = ProviderTypeConfig::Anthropic
    })
    .await;
    world.two_turns().await;
    world.clock.wait_for_sleepers(1).await;
    world.clock.advance(FOUR_MINUTES);
    world.until_compacted().await;
    world.ask("Third question", "Third answer").await;
    world.ask("Fourth question", "Fourth answer").await;

    let compacted = world.compacted();
    assert_eq!(compacted.len(), 1, "the history is replaced once");
    let state = world.captured();
    let (a, s, b, c) = (
        &state.captured[3],
        &state.captured[4],
        &state.captured[5],
        &state.captured[6],
    );
    assert!(!a.summary && s.summary && !b.summary && !c.summary);
    assert_summary_follows(a, s, "Second question");
    assert_eq!(a.model_input["system"], s.model_input["system"]);
    assert_eq!(a.model_input["tools"], s.model_input["tools"]);
    assert_compaction_transition(
        CacheProtocol::Anthropic,
        &a.model_input,
        &b.model_input,
        &compacted[0].1,
    )
    .unwrap();
    // B -> C: the one replacement is behind us and the new prefix is reused.
    assert_append_only(CacheProtocol::Anthropic, &b.model_input, &c.model_input).unwrap();
    assert!(c.cached >= b.prompt.len() as u64);
}

/// A profile that keeps its name and model but is reconfigured to another endpoint is not
/// the connection the last request used: the frozen request is never sent to either one.
#[tokio::test]
async fn a_profile_moved_to_another_endpoint_gets_no_idle_summary() {
    let mut world = World::start_with(|_| {}, true).await;
    world.two_turns().await;
    world.clock.wait_for_sleepers(1).await;
    let other = MockServer::start().await;
    let mut moved = world.config.clone();
    moved.providers.get_mut("claude").unwrap().base_url = other.uri();
    (world.swap.as_ref().unwrap())(&moved);

    let seen = world.decided();
    world.clock.advance(FOUR_MINUTES);
    world.until_decided_beyond(seen).await;

    assert_eq!(world.summary_requests(), 0, "the old endpoint got nothing");
    assert!(
        other.received_requests().await.unwrap().is_empty(),
        "the new endpoint got nothing"
    );
    assert!(world.compacted().is_empty());
}

/// Replacing the model with an identical connection (a settings reload that changed
/// nothing for this profile) keeps the reservation valid.
#[tokio::test]
async fn an_unchanged_connection_after_a_reload_still_compacts() {
    let mut world = World::start_with(|_| {}, true).await;
    world.two_turns().await;
    world.clock.wait_for_sleepers(1).await;
    let same = world.config.clone();
    (world.swap.as_ref().unwrap())(&same);

    world.clock.advance(FOUR_MINUTES);
    world.until_compacted().await;

    assert_eq!(world.summary_requests(), 1);
}

fn unix_ms(time: std::time::SystemTime) -> u64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// What a client is told of the plan: the send time of the reservation, once, and nothing
/// after the plan is withdrawn, spent or replaced by the next turn's.
#[tokio::test]
async fn the_planned_time_is_published_with_the_reservation_and_withdrawn_with_it() {
    let mut world = World::start(|_| {}).await;
    assert_eq!(world.runtime.run_idle_compact_due(world.run), None);
    world.two_turns().await;
    world.clock.wait_for_sleepers(1).await;

    // The plan is the cache end, in wall-clock time, and time passing does not move it.
    let due = world
        .runtime
        .run_idle_compact_due(world.run)
        .expect("a plan is published");
    assert_eq!(
        due,
        unix_ms(world.clock.wall()) + FOUR_MINUTES.as_millis() as u64
    );
    world.clock.advance(Duration::from_secs(60));
    assert_eq!(world.runtime.run_idle_compact_due(world.run), Some(due));

    // Switching the feature off withdraws it at once; switching it on decides again from
    // the same send, so the same moment comes back.
    let seen = world.decided();
    let mut disabled = world.config.clone();
    disabled.compaction.idle.enabled = false;
    world.runtime.set_idle_compaction(&disabled);
    world.until_decided_beyond(seen).await;
    assert_eq!(world.runtime.run_idle_compact_due(world.run), None);
    let seen = world.decided();
    world.runtime.set_idle_compaction(&world.config.clone());
    world.until_decided_beyond(seen).await;
    assert_eq!(world.runtime.run_idle_compact_due(world.run), Some(due));
}

#[tokio::test]
async fn an_input_withdraws_the_plan_and_the_next_idle_makes_its_own() {
    let mut world = World::start(|_| {}).await;
    world.two_turns().await;
    world.clock.wait_for_sleepers(1).await;
    let first = world.runtime.run_idle_compact_due(world.run).unwrap();

    // The person writes 30 seconds later: the new turn is not idle, and the plan after it
    // counts from its own request.
    world.clock.advance(Duration::from_secs(30));
    world.endpoint.script([Reply::Text(long_text("Third"))]);
    world
        .runtime
        .send_message(world.run, "Third question".into())
        .unwrap();
    world.until_turn_completed().await;
    world.clock.wait_for_sleepers(1).await;
    let second = world.runtime.run_idle_compact_due(world.run).unwrap();
    assert_eq!(second, first + 30_000);
}

/// A plan that cannot fit the cache is never shown: the run went idle too late.
#[tokio::test]
async fn a_skipped_reservation_publishes_nothing() {
    let mut world = World::start(|_| {}).await;
    world
        .endpoint
        .script([Reply::Tool, Reply::Text(long_text("First")), Reply::Tool]);
    world.until_turn_completed().await;
    world.endpoint.state.lock().unwrap().slow_reply =
        Some((world.clock.clone(), Duration::from_secs(220)));
    world
        .runtime
        .send_message(world.run, "Second question".into())
        .unwrap();
    world.endpoint.script([Reply::Text(long_text("Second"))]);
    world.until_turn_completed().await;
    assert_eq!(world.clock.sleepers(), 0);
    assert_eq!(world.runtime.run_idle_compact_due(world.run), None);
}
