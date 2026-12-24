use super::*;
use event_bus::{AgentMessageEvent, ToolEvent};
use std::sync::atomic::{AtomicUsize, Ordering};
use wiremock::{
    Mock, MockServer, Request, Respond, ResponseTemplate,
    matchers::{method, path},
};

pub(super) fn pem_shape() -> String {
    let label = ["PRIVATE", "KEY"].join(" ");
    format!(
        "-----{} {label}-----\n{}\n-----{} {label}-----",
        "BEGIN", "dummy-test-body", "END"
    )
}

const CLAUDE: &str = "claude-sonnet-4-6";
const CHILD_PROMPT: &str = "Execute the child batch.";

#[derive(Default)]
struct CountRead(AtomicUsize);

#[async_trait::async_trait]
impl Tool for CountRead {
    fn name(&self) -> &'static str {
        "read"
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }
    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(ToolResult::success("checked"))
    }
}

fn sse(blocks: Vec<Value>, stop: &str) -> ResponseTemplate {
    let mut body = String::new();
    let mut event =
        |kind, value: Value| body.push_str(&format!("event: {kind}\ndata: {value}\n\n"));
    event(
        "message_start",
        json!({"type":"message_start", "message":{
            "id":"msg", "type":"message", "role":"assistant", "content":[],
            "usage":{"input_tokens":40,"output_tokens":0}
        }}),
    );
    for (i, block) in blocks.into_iter().enumerate() {
        event(
            "content_block_start",
            json!({"type":"content_block_start","index":i,"content_block":block}),
        );
        event(
            "content_block_stop",
            json!({"type":"content_block_stop","index":i}),
        );
    }
    event(
        "message_delta",
        json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":1}}),
    );
    event("message_stop", json!({"type":"message_stop"}));
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

struct ClaudeToolFixture {
    reject: bool,
    child_requests: Arc<AtomicUsize>,
}

impl Respond for ClaudeToolFixture {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let task = String::from_utf8_lossy(&request.body);
        if task.contains(CHILD_PROMPT) && self.child_requests.fetch_add(1, Ordering::Relaxed) == 0 {
            let mut blocks = vec![
                json!({"type":"thinking","thinking":"outline","signature":pem_shape()}),
                json!({"type":"tool_use","id":"safe-call","name":"read","input":{"path":"safe.txt"}}),
            ];
            if self.reject {
                blocks.push(json!({"type":"tool_use","id":"reject-call","name":"read",
                    "input":{"fixture":[{"signature":pem_shape()}]}}));
            }
            sse(blocks, "tool_use")
        } else {
            sse(vec![json!({"type":"text","text":"Checked."})], "end_turn")
        }
    }
}

async fn claude(
    reject: bool,
) -> (
    MockServer,
    tempfile::TempDir,
    AgentRuntime,
    EventReceiver,
    Arc<CountRead>,
    Arc<AtomicUsize>,
) {
    let server = MockServer::start().await;
    let child_requests = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":[{"id":CLAUDE}],"has_more":false})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ClaudeToolFixture {
            reject,
            child_requests: child_requests.clone(),
        })
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.providers.insert(
        "claude".into(),
        config::ProviderProfileConfig {
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            provider_type: config::ProviderTypeConfig::Anthropic,
            api_protocol: config::ApiProtocolConfig::AnthropicMessages,
            base_url: server.uri(),
            credential: config::CredentialRefConfig::Env {
                var: KEY_ENV.into(),
            },
            models: vec![config::ModelEntryConfig::enabled(CLAUDE)],
            default_model: CLAUDE.into(),
            excluded_models: vec![],
            edit_tool: None,
            show_quota: None,
            backend: None,
            sdk_live: None,
            sdk_fallback: None,
            max_concurrent_requests: None,
            supports_fast: false,
        },
    );
    for role in ["worker", "orchestrator", "planner", "reviewer"] {
        config.routing.routes.insert(
            role.into(),
            vec![config::RouteCandidateConfig {
                profile: "claude".into(),
                ..Default::default()
            }],
        );
    }
    let bus = Arc::new(EventBus::new(1024));
    let receiver = bus.subscribe();
    let read = Arc::new(CountRead::default());
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(read.clone()).unwrap();
    let runtime = compose_runtime(RuntimeComposition {
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(dir.path().join("empty-config")),
        config: &config,
        bus,
        executor: Arc::new(executor),
        credential_store: Arc::new(
            FileCredentialStore::open(dir.path().join("credentials")).unwrap(),
        ),
        env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-fixture-key")])),
        model_source: ModelSource::Configured,
        workspace: None,
    })
    .unwrap()
    .runtime
    .with_system_prompts(contract_prompts());
    (server, dir, runtime, receiver, read, child_requests)
}

#[tokio::test]
async fn tool_input_secret_blocks_entire_batch_and_delivers_safe_reason_without_dirty_intent() {
    let (_server, dir, runtime, mut events, read, child_requests) = claude(true).await;
    let config = storage::StorageConfig {
        db_path: dir.path().join("batch.db"),
        ..Default::default()
    };
    let store = storage::Storage::open(config.clone()).unwrap();
    let mut bridge = recorder::storage_bridge::OwnedStorageBridge::spawn(
        runtime.event_bus(),
        store,
        |handle| recorder::storage_bridge::StorageBridge::new(handle, "tool-input-secret"),
        std::time::Duration::from_secs(1),
    )
    .unwrap();
    let runtime =
        runtime.with_run_store(runtime::RunStore::open(&config, bridge.handle()).unwrap());
    let parent = runtime.delegate_background(
        Role::Worker,
        "Parent waiting for its child.".into(),
        RunConfig {
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    );
    through_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, CHILD_PROMPT, RunConfig::default())
        .unwrap();
    let child_id = child.to_string();
    let parent_id = parent.to_string();
    let mut started = 0;
    let notice = loop {
        let event = events.recv().await.unwrap();
        match event.kind {
            EventKind::Tool(ToolEvent::ToolStarted { run_id, .. })
                if run_id.as_deref() == Some(&child_id) =>
            {
                started += 1
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
                if run_id == child_id
                    && matches!(
                        to,
                        AgentRunPhase::Done | AgentRunPhase::Stopped | AgentRunPhase::Error
                    ) =>
            {
                assert_eq!(to, AgentRunPhase::Error)
            }
            EventKind::AgentMessage(AgentMessageEvent::Delivered { message, .. })
                if message.sender_run_id == child_id && message.recipient_run_id == parent_id =>
            {
                break message.content;
            }
            _ => {}
        }
    };
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Error);
    assert_eq!(started, 0);
    assert_eq!(read.0.load(Ordering::Relaxed), 0);
    assert_eq!(child_requests.load(Ordering::Relaxed), 1);
    let is_safe_reason = |text: &str| {
        text.contains("Response block 2")
            && text.contains(r#"input["fixture"][0]["signature"]"#)
            && text.contains("private-key-block")
            && text.contains("generate them at test runtime or reference an existing fixture")
            && !text.contains("dummy-test-body")
    };
    assert!(
        notice.contains("failed: ") && is_safe_reason(&notice),
        "parent needs safe, actionable diagnostics"
    );
    bridge.flush().unwrap();
    let db = storage::Database::open(&config).unwrap();
    let gui_reason = db
        .events_all_ordered()
        .unwrap()
        .into_iter()
        .find_map(|row| {
            let rendered = storage::history::rows::committed(&row.event.kind, false, None)?;
            (rendered.run == child_id && rendered.role == storage::history::Role::Error).then(
                || {
                    rendered
                        .parts
                        .into_iter()
                        .map(|(text, _)| text)
                        .collect::<String>()
                },
            )
        })
        .expect("GUI error row");
    assert!(
        gui_reason.starts_with("Run failed: ") && is_safe_reason(&gui_reason),
        "GUI needs safe, actionable diagnostics"
    );
    let row = db.resume_intent(&child_id).unwrap().unwrap();
    let payload: Value = serde_json::from_str(&row.payload).unwrap();
    assert_ne!(payload["replay_secret_detected"].as_bool(), Some(true));
    assert_eq!(payload["stop_reason"], "terminal");
    assert!(!row.payload.contains("dummy-test-body"));
    runtime.stop(parent, runtime::StopScope::SelfOnly).unwrap();
    runtime.wait(parent).await.unwrap();
}

#[tokio::test]
async fn tool_input_secret_anthropic_preserves_safe_projection_and_opaque_native_replay() {
    let (server, _dir, runtime, mut events, read, child_requests) = claude(false).await;
    let run = runtime.delegate_background(Role::Worker, CHILD_PROMPT.into(), RunConfig::default());
    through_phase(&mut events, run, AgentRunPhase::Done).await;
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);
    assert_eq!(read.0.load(Ordering::Relaxed), 1);
    assert_eq!(child_requests.load(Ordering::Relaxed), 2);
    let requests = server.received_requests().await.unwrap();
    let replay = requests
        .iter()
        .rfind(|request| request.url.path() == "/v1/messages")
        .unwrap();
    let body: Value = serde_json::from_slice(&replay.body).unwrap();
    let blocks: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .collect();
    assert_eq!(
        blocks
            .iter()
            .filter(|block| block["type"] == "tool_use"
                && block["id"] == "safe-call"
                && block["name"] == "read"
                && block["input"] == json!({"path":"safe.txt"}))
            .count(),
        1
    );
    assert!(
        blocks
            .iter()
            .any(|block| block["type"] == "tool_result" && block["tool_use_id"] == "safe-call")
    );
    assert!(
        blocks
            .iter()
            .any(|block| block["type"] == "thinking" && block["signature"] == pem_shape()),
        "opaque signature replayed unchanged"
    );
}
