//! A subagent's report to a finished or stopped parent is held instead of
//! dropped. The parent is woken for it, except while the operator's stop holds.
use crate::support;

use event_bus::{
    AgentMessageEvent, AgentMessageKind, AgentRunPhase, DeliveryDisposition, EventBus, EventKind,
    EventReceiver, LifecycleEvent,
};
use providers::FinishReason;
use runtime::{AgentRuntime, Role, RunConfig, RunId, RunRestoreFailure, RunStore, RuntimeError};
use std::sync::Arc;
use storage::{Storage, StorageConfig};
use support::{ScriptedModel, text_response, tool_response, tool_responses};
use tokio::sync::Notify;
use tools::ToolExecutor;

struct Fixture {
    runtime: AgentRuntime,
    bus: Arc<EventBus>,
    model: Arc<ScriptedModel>,
    _storage: Storage,
    _dir: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("held.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(512));
    let model = Arc::new(ScriptedModel::new([]));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus.clone())),
        model.clone(),
    )
    .with_sequential_run_ids()
    .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    Fixture {
        runtime,
        bus,
        model,
        _storage: storage,
        _dir: dir,
    }
}

impl Fixture {
    async fn script(&self, marker: &str, texts: &[&str]) {
        self.model
            .add_keyed(
                marker,
                texts
                    .iter()
                    .map(|text| Ok(text_response(text, FinishReason::Stop)))
                    .collect::<Vec<_>>(),
            )
            .await;
    }

    async fn gate(&self, marker: &str) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        self.model.gate_key(marker, Arc::clone(&gate)).await;
        gate
    }

    async fn request_text(&self, index: usize) -> String {
        serde_json::to_string(&self.model.wait_for_request(index).await).unwrap()
    }
}

async fn wake_requested(receiver: &mut EventReceiver, root: RunId) {
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::RootWakeRequested { run_id }) =
            receiver.recv().await.unwrap().kind
            && run_id == root.to_string()
        {
            return;
        }
    }
}

async fn waiting(receiver: &mut EventReceiver, run: RunId) {
    loop {
        if matches!(receiver.recv().await.unwrap().kind,
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id, to: AgentRunPhase::Waiting, ..
            }) if run_id == run.to_string())
        {
            return;
        }
    }
}

// runtime.wait fences terminal relay publication. A bus marker then bounds the
// synchronous deliveries, so a missing notification fails without a timeout.
async fn completion_delivery(
    fixture: &Fixture,
    events: &mut EventReceiver,
    child: RunId,
    parent: RunId,
    content: &str,
    expected: DeliveryDisposition,
) -> String {
    fixture
        .bus
        .emit(event_bus::Event::new(LifecycleEvent::Started {
            session_id: "completion-fence".into(),
        }));
    let mut reports = Vec::new();
    loop {
        match events.recv().await.unwrap().kind {
            EventKind::AgentMessage(AgentMessageEvent::Delivered {
                message,
                disposition,
            }) if message.sender_run_id == child.to_string()
                && message.recipient_run_id == parent.to_string()
                && disposition == expected =>
            {
                reports.push((message, disposition));
            }
            EventKind::Lifecycle(LifecycleEvent::Started { session_id })
                if session_id == "completion-fence" =>
            {
                break;
            }
            _ => {}
        }
    }
    assert_eq!(reports.len(), 1, "one report per completion generation");
    let (message, disposition) = reports.pop().unwrap();
    assert_eq!(message.content, content);
    assert_eq!(disposition, expected);
    message.message_id
}

#[tokio::test]
async fn resumed_child_completion_wakes_waiting_root_once_per_generation() {
    let fixture = fixture().await;
    fixture
        .script("ROOT", &["idle", "first observed", "second observed"])
        .await;
    fixture
        .script("CHILD", &["first result", "second result"])
        .await;
    let gate = fixture.gate("CHILD").await;
    let mut phases = fixture.bus.subscribe();
    let mut reports = fixture.bus.subscribe();
    let root = fixture.runtime.delegate_background(
        Role::Orchestrator,
        "ROOT".into(),
        RunConfig {
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    );
    waiting(&mut phases, root).await;
    let child = fixture
        .runtime
        .delegate_background_as_child(root, Role::Worker, "CHILD", RunConfig::default())
        .unwrap();
    fixture.model.wait_for_request(1).await;
    gate.notify_one();
    assert_eq!(
        fixture.runtime.wait(child).await.unwrap(),
        AgentRunPhase::Done
    );
    let first = completion_delivery(
        &fixture,
        &mut reports,
        child,
        root,
        "first result",
        DeliveryDisposition::Wake,
    )
    .await;
    let first_request = fixture.model.wait_for_request(2).await;
    waiting(&mut phases, root).await;
    assert!(fixture.runtime.take_inbox(root).unwrap().is_empty());

    fixture
        .runtime
        .send_agent_message(
            root,
            child,
            AgentMessageKind::Send,
            "continue the work",
            None,
        )
        .unwrap();
    fixture.model.wait_for_request(3).await;
    assert_eq!(
        fixture.runtime.inspect_agent(root).unwrap().phase,
        AgentRunPhase::Waiting
    );
    gate.notify_one();
    assert_eq!(
        fixture.runtime.wait(child).await.unwrap(),
        AgentRunPhase::Done
    );
    let second = completion_delivery(
        &fixture,
        &mut reports,
        child,
        root,
        "second result",
        DeliveryDisposition::Wake,
    )
    .await;
    assert_ne!(first, second);
    let second_request = fixture.model.wait_for_request(4).await;
    // Already-sent parent history is append-only across both automatic wakes.
    assert_eq!(
        &second_request[..first_request.len()],
        first_request.as_slice()
    );
    assert_eq!(
        serde_json::to_string(&second_request)
            .unwrap()
            .matches("second result")
            .count(),
        1
    );
    waiting(&mut phases, root).await;
    assert!(fixture.runtime.take_inbox(root).unwrap().is_empty());
    assert_eq!(
        fixture.runtime.run_result(child).unwrap().as_deref(),
        Some("second result")
    );
    fixture.runtime.cancel(root).unwrap();
    fixture.runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn resumed_child_completion_wakes_terminal_root_and_subagent() {
    for is_root in [true, false] {
        let fixture = fixture().await;
        let mut wakes = fixture.bus.subscribe();
        let mut reports = fixture.bus.subscribe();
        let ancestor = if is_root {
            None
        } else {
            fixture.gate("ANCESTOR").await;
            let ancestor = fixture.runtime.delegate_background(
                Role::Orchestrator,
                "ANCESTOR".into(),
                RunConfig::default(),
            );
            fixture.model.wait_for_request(0).await;
            Some(ancestor)
        };
        if is_root {
            fixture
                .model
                .add_keyed(
                    "PARENT",
                    (0..3).map(|n| {
                        Ok(tool_response(
                            &format!("finish-{n}"),
                            "finish",
                            serde_json::json!({"result":"handled"}),
                        ))
                    }),
                )
                .await;
        } else {
            fixture
                .script("PARENT", &["initial", "first observed", "second observed"])
                .await;
        }
        fixture
            .script("CHILD", &["first result", "second result"])
            .await;
        let gate = fixture.gate("CHILD").await;
        let parent = match ancestor {
            None => fixture.runtime.delegate_background(
                Role::Orchestrator,
                "PARENT".into(),
                RunConfig::default(),
            ),
            Some(ancestor) => fixture
                .runtime
                .delegate_background_as_child(
                    ancestor,
                    Role::Worker,
                    "PARENT",
                    RunConfig::default(),
                )
                .unwrap(),
        };
        assert_eq!(
            fixture.runtime.wait(parent).await.unwrap(),
            AgentRunPhase::Done
        );
        let child = fixture
            .runtime
            .delegate_background_as_child(parent, Role::Worker, "CHILD", RunConfig::default())
            .unwrap();
        let offset = usize::from(!is_root);
        fixture.model.wait_for_request(offset + 1).await;
        let mut ids = Vec::new();
        for (generation, content) in ["first result", "second result"].into_iter().enumerate() {
            gate.notify_one();
            assert_eq!(
                fixture.runtime.wait(child).await.unwrap(),
                AgentRunPhase::Done
            );
            ids.push(
                completion_delivery(
                    &fixture,
                    &mut reports,
                    child,
                    parent,
                    content,
                    DeliveryDisposition::Held,
                )
                .await,
            );
            if is_root {
                wake_requested(&mut wakes, parent).await;
                fixture
                    .runtime
                    .wake_chat(parent, RunConfig::default())
                    .unwrap();
            }
            let request = fixture
                .model
                .wait_for_request(offset + 2 + generation * 2)
                .await;
            assert_eq!(
                serde_json::to_string(&request)
                    .unwrap()
                    .matches(content)
                    .count(),
                1
            );
            assert_eq!(
                fixture.runtime.wait(parent).await.unwrap(),
                AgentRunPhase::Done
            );
            assert_eq!(fixture.runtime.held_message_count(), 0);
            assert!(fixture.runtime.take_inbox(parent).unwrap().is_empty());
            if generation == 0 {
                fixture
                    .runtime
                    .send_agent_message(parent, child, AgentMessageKind::Send, "continue", None)
                    .unwrap();
                fixture.model.wait_for_request(offset + 3).await;
            }
        }
        assert_ne!(ids[0], ids[1]);
        if let Some(ancestor) = ancestor {
            fixture.runtime.cancel(ancestor).unwrap();
            fixture.runtime.wait(ancestor).await.unwrap();
        }
    }
}

#[tokio::test]
async fn restored_subagent_does_not_wait_for_its_presented_completion_again() {
    use event_bus::ProviderEvent;
    use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
    use mock_openai::{ResponseGate, ScriptedResponse, StreamingMockOpenAi};
    use serde_json::{Value, json};

    struct ReleaseOnDrop(ResponseGate);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    const MODEL: &str = "gpt-4o";
    const CHILD_OUTPUT: &str = "unique held completion output";
    let (gate, arrived) = ResponseGate::new();
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::text_stream("ancestor", MODEL, ["ancestor done"])
                .with_gate(gate.clone()),
            ScriptedResponse::text_stream("parent", MODEL, ["parent done"]),
            ScriptedResponse::text_stream("child", MODEL, [CHILD_OUTPUT]),
            ScriptedResponse::tool_call("restored", MODEL, 0, "after-restore", "wait", ["{}"]),
            ScriptedResponse::text_stream("after-wait", MODEL, ["handled"]),
        ],
        vec![MODEL.into()],
    );
    let _release = ReleaseOnDrop(gate);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(config::PROJECT_CONFIG_DIR)).unwrap();
    std::fs::write(
        config::project_main_config_path(root),
        format!(
            r#"
[providers.local]
type = "openai-compatible"
api_protocol = "openai-completions"
base_url = "{}"
api_key_env = "HELD_TEST_KEY"
models = ["{MODEL}"]
default_model = "{MODEL}"
[[routing.routes.orchestrator]]
profile = "local"
[[routing.routes.worker]]
profile = "local"
"#,
            mock.base_url(),
        ),
    )
    .unwrap();
    let config = config::Config::load(&config::LoadOptions {
        project_dir: Some(root.into()),
        user_config_dir: Some(root.join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    let bus = Arc::new(EventBus::new(512));
    let model = runtime::compose::compose_routed_model(
        &config,
        routing::ComposeDeps {
            credential_store: Arc::new(
                sandbox::credential::FileCredentialStore::open(root.join("credentials")).unwrap(),
            ),
            event_bus: Some(bus.clone()),
            env: Arc::new(routing::MapEnv::from_iter([("HELD_TEST_KEY", "test-key")])),
            catalog: model::ModelCatalog::new(),
            factory: Default::default(),
        },
        Some(test_support::model_catalog_dir()),
    )
    .unwrap();
    let storage_config = StorageConfig {
        db_path: root.join("held.db"),
        ..Default::default()
    };
    let storage = Storage::open(storage_config.clone()).unwrap();
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus.clone())), model)
        .with_run_store(RunStore::open(&storage_config, storage.handle()).unwrap());

    // Keep the ancestor live without letting it make another provider request.
    let ancestor =
        runtime.delegate_background(Role::Orchestrator, "ancestor".into(), RunConfig::default());
    tokio::task::spawn_blocking(move || arrived.recv().unwrap())
        .await
        .unwrap();
    let parent = runtime
        .delegate_background_as_child(ancestor, Role::Worker, "parent", RunConfig::default())
        .unwrap();
    assert_eq!(runtime.wait(parent).await.unwrap(), AgentRunPhase::Done);
    let parent_id = parent.to_string();
    let mut events = bus.subscribe();
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);

    let mut usage = Vec::new();
    let mut held = 0;
    loop {
        match events.recv().await.unwrap().kind {
            EventKind::AgentMessage(AgentMessageEvent::Delivered {
                message,
                disposition: DeliveryDisposition::Held,
            }) if message.sender_run_id == child.to_string()
                && message.recipient_run_id == parent_id =>
            {
                held += 1;
            }
            EventKind::Provider(ProviderEvent::RequestCompleted {
                run_id: Some(id),
                input_tokens,
                cache_read_tokens,
                ..
            }) if id == parent_id => usage.push((input_tokens, cache_read_tokens)),
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
                if run_id == parent_id
                    && matches!(to, AgentRunPhase::Done | AgentRunPhase::Error) =>
            {
                assert_eq!(to, AgentRunPhase::Done);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(held, 1);
    assert_eq!(runtime.wait(parent).await.unwrap(), AgentRunPhase::Done);

    let requests = mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .map(|request| request.body)
        .collect::<Vec<_>>();
    let [_, before_restore, _, restored, after_wait] = requests.as_slice() else {
        panic!("expected five requests, got {}", requests.len());
    };
    assert_eq!(
        restored["messages"]
            .to_string()
            .matches(CHILD_OUTPUT)
            .count(),
        1
    );
    let content = after_wait["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["tool_call_id"] == "after-restore")
        .expect("wait ToolResult")["content"]
        .as_str()
        .unwrap();
    let result: Value = serde_json::from_str(content).unwrap();
    assert_eq!(result["status"], "no_wait_sources", "{result}");
    assert_eq!(result["completed_run_ids"], json!([]));
    assert!(!content.contains(CHILD_OUTPUT), "{content}");

    assert_append_only(CacheProtocol::OpenAi, before_restore, restored).unwrap();
    assert_append_only(CacheProtocol::OpenAi, restored, after_wait).unwrap();
    assert_eq!(usage.len(), 2, "{usage:?}");
    assert!(usage[0].0 > 0 && usage[1].1 >= usage[0].0, "{usage:?}");

    let snapshot = storage::Database::open(&storage_config)
        .unwrap()
        .run_context(&parent_id)
        .unwrap()
        .unwrap();
    let config: Value = serde_json::from_str(&snapshot.config_json).unwrap();
    let credits = &config["spawn_credits"];
    let observed = credits["observed"].as_array().unwrap();
    let [observed] = observed.as_slice() else {
        panic!("expected one child progress record: {credits}");
    };
    let key = observed.as_str().unwrap();
    assert!(
        key.strip_prefix(&format!("{child}:turn-"))
            .is_some_and(|generation| generation.parse::<u64>().is_ok()),
        "{credits}"
    );
    assert_eq!(credits["wait_events"], json!([format!("completed:{key}")]));
    runtime.cancel(ancestor).unwrap();
    runtime.wait(ancestor).await.unwrap();
}

#[tokio::test]
async fn woken_root_receives_held_report_once_while_another_child_is_live() {
    // Given: a root finished while both background children were still working.
    let fixture = fixture().await;
    fixture
        .script("ROOT", &["root first", "root handled the report"])
        .await;
    fixture.script("CHILD", &["child result"]).await;
    let child_gate = fixture.gate("CHILD").await;
    let _sibling_gate = fixture.gate("SIBLING").await;
    let mut events = fixture.bus.subscribe();
    let root = fixture.runtime.delegate_background(
        Role::Orchestrator,
        "ROOT".into(),
        RunConfig::default(),
    );
    let child = fixture
        .runtime
        .delegate_background_as_child(root, Role::Worker, "CHILD", RunConfig::default())
        .unwrap();
    let sibling = fixture
        .runtime
        .delegate_background_as_child(root, Role::Worker, "SIBLING", RunConfig::default())
        .unwrap();
    fixture.model.wait_for_request(2).await;
    assert_eq!(
        fixture.runtime.wait(root).await.unwrap(),
        AgentRunPhase::Done
    );
    // When: the child finishes and the host resumes the root it was asked to wake.
    child_gate.notify_one();
    assert_eq!(
        fixture.runtime.wait(child).await.unwrap(),
        AgentRunPhase::Done
    );
    wake_requested(&mut events, root).await;
    fixture
        .model
        .add_keyed(
            "ROOT",
            [
                Ok(tool_response(
                    "after-report",
                    "inbox",
                    serde_json::json!({}),
                )),
                Ok(text_response("handled report", FinishReason::Stop)),
            ],
        )
        .await;
    fixture
        .runtime
        .wake_chat(root, RunConfig::default())
        .unwrap();
    // Then: the root's next request carries the child's report.
    let request = fixture.request_text(3).await;
    assert_eq!(request.matches("child result").count(), 1, "{request}");
    let next = fixture.model.wait_for_request(4).await;
    assert_eq!(tool_result(&next, "after-report"), "[]");
    fixture.runtime.cancel(root).unwrap();
    fixture.runtime.cancel(sibling).unwrap();
    fixture.runtime.wait(root).await.unwrap();
    fixture.runtime.wait(sibling).await.unwrap();
}

#[tokio::test]
async fn terminal_root_resumes_with_live_child_and_collects_its_result() {
    for phase in [AgentRunPhase::Done, AgentRunPhase::Error] {
        let fixture = fixture().await;
        let initial = if phase == AgentRunPhase::Done {
            Ok(text_response("root finished", FinishReason::Stop))
        } else {
            Err(RuntimeError::Model {
                reason: "scripted failure".into(),
            })
        };
        fixture.model.add_keyed("ROOT", [initial]).await;
        fixture.script("CHILD", &["unique child result"]).await;
        let root_gate = fixture.gate("ROOT").await;
        let child_gate = fixture.gate("CHILD").await;
        let root = fixture.runtime.delegate_background(
            Role::Orchestrator,
            "ROOT".into(),
            RunConfig::default(),
        );
        fixture.model.wait_for_request(0).await;
        let child = fixture
            .runtime
            .delegate_background_as_child(root, Role::Worker, "CHILD", RunConfig::default())
            .unwrap();
        fixture.model.wait_for_request(1).await;
        root_gate.notify_one();
        assert_eq!(fixture.runtime.wait(root).await.unwrap(), phase);
        fixture
            .model
            .add_keyed(
                "ROOT",
                [
                    Ok(tool_responses([
                        ("agents", "list_agents", serde_json::json!({})),
                        ("pending", "run_output", serde_json::json!({"run_id":child})),
                        // wait has no deadline; run_output is the snapshot.
                        ("poll", "run_output", serde_json::json!({"run_id":child})),
                    ])),
                    Ok(tool_responses([
                        (
                            "finished",
                            "run_output",
                            serde_json::json!({"run_id":child}),
                        ),
                        ("waited", "wait", serde_json::json!({"run_ids":[child]})),
                        ("report", "inbox", serde_json::json!({})),
                    ])),
                    Ok(tool_response("empty", "inbox", serde_json::json!({}))),
                    Ok(text_response("collected", FinishReason::Stop)),
                ],
            )
            .await;
        assert_eq!(
            fixture
                .runtime
                .continue_goal(root, "continue".into(), RunConfig::default())
                .unwrap(),
            root
        );
        fixture.model.wait_for_request(2).await;
        root_gate.notify_one();
        let pending = fixture.model.wait_for_request(3).await;
        let result = tool_result(&pending, "agents");
        let agents: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert!(agents.as_array().unwrap().iter().any(|agent| {
            agent["run_id"] == child.to_string() && agent["parent_run_id"] == root.to_string()
        }));
        assert!(tool_result(&pending, "pending").contains("still_running"));
        assert!(tool_result(&pending, "poll").contains("still_running"));
        child_gate.notify_one();
        assert_eq!(
            fixture.runtime.wait(child).await.unwrap(),
            AgentRunPhase::Done
        );
        root_gate.notify_one();
        let finished = fixture.model.wait_for_request(4).await;
        for id in ["finished", "waited"] {
            let result = tool_result(&finished, id);
            assert_eq!(result.matches("unique child result").count(), 1, "{result}");
        }
        // Output-bearing tools acknowledged the completion before this inbox call.
        assert_eq!(tool_result(&finished, "report"), "[]");
        root_gate.notify_one();
        let empty = fixture.model.wait_for_request(5).await;
        assert_eq!(tool_result(&empty, "empty"), "[]");
        fixture.runtime.cancel(root).unwrap();
        fixture.runtime.wait(root).await.unwrap();
    }
}

fn tool_result(messages: &[providers::Message], id: &str) -> String {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            providers::ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } if tool_call_id == id => {
                assert!(!is_error, "{content:?}");
                Some(
                    content
                        .iter()
                        .filter_map(|part| match part {
                            providers::ToolResultContent::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect(),
                )
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing tool result {id}"))
}

#[tokio::test]
async fn wake_with_live_child_releases_held_message_once() {
    let fixture = fixture().await;
    // A live memory boundary must be renewed by the trusted root wake, not from disk.
    let memory = runtime::memory::MemoryBoundary::default();
    fixture.script("ROOT", &["root done"]).await;
    let _child_gate = fixture.gate("CHILD").await;
    let root_gate = fixture.gate("ROOT").await;
    let mut events = fixture.bus.subscribe();
    let root = fixture.runtime.delegate_background(
        Role::Orchestrator,
        "ROOT".into(),
        RunConfig {
            memory: Some(memory.clone()),
            ..Default::default()
        },
    );
    fixture.runtime.bind_thread_root("thread", root).unwrap();
    fixture.model.wait_for_request(0).await;
    let child = fixture
        .runtime
        .delegate_background_as_child(root, Role::Worker, "CHILD", RunConfig::default())
        .unwrap();
    fixture.model.wait_for_request(1).await;
    root_gate.notify_one();
    assert_eq!(
        fixture.runtime.wait(root).await.unwrap(),
        AgentRunPhase::Done
    );
    let id = fixture
        .runtime
        .send_agent_message(
            child,
            root,
            AgentMessageKind::Send,
            "unique held progress",
            None,
        )
        .unwrap();
    wake_requested(&mut events, root).await;
    fixture
        .model
        .add_keyed(
            "ROOT",
            [
                Ok(tool_response("after-held", "inbox", serde_json::json!({}))),
                Ok(text_response("handled", FinishReason::Stop)),
            ],
        )
        .await;
    fixture
        .runtime
        .wake_chat(
            root,
            RunConfig {
                memory: Some(memory),
                ..Default::default()
            },
        )
        .unwrap();
    let request = fixture.request_text(2).await;
    assert_eq!(
        request.matches("unique held progress").count(),
        1,
        "{request}"
    );
    assert_eq!(request.matches(&id).count(), 1, "{request}");
    root_gate.notify_one();
    let next = fixture.model.wait_for_request(3).await;
    assert_eq!(tool_result(&next, "after-held"), "[]");
    fixture.runtime.cancel(root).unwrap();
    fixture.runtime.cancel(child).unwrap();
    fixture.runtime.wait(root).await.unwrap();
    fixture.runtime.wait(child).await.unwrap();
}

#[tokio::test]
async fn delayed_wake_cannot_cross_operator_stop_of_done_or_error_root() {
    for terminal in [AgentRunPhase::Done, AgentRunPhase::Error] {
        let fixture = fixture().await;
        // A live memory boundary must be renewed by the trusted root wake, not from disk.
        let memory = runtime::memory::MemoryBoundary::default();
        let first = if terminal == AgentRunPhase::Done {
            Ok(text_response("root done", FinishReason::Stop))
        } else {
            Err(RuntimeError::Model {
                reason: "scripted failure".into(),
            })
        };
        fixture.model.add_keyed("ROOT", [first]).await;
        fixture.script("CHILD", &["unique held report"]).await;
        let root_gate = fixture.gate("ROOT").await;
        let child_gate = fixture.gate("CHILD").await;
        let _sibling_gate = fixture.gate("SIBLING").await;
        let mut events = fixture.bus.subscribe();
        let root = fixture.runtime.delegate_background(
            Role::Orchestrator,
            "ROOT".into(),
            RunConfig {
                memory: Some(memory.clone()),
                ..Default::default()
            },
        );
        fixture.runtime.bind_thread_root("thread", root).unwrap();
        fixture.model.wait_for_request(0).await;
        let child = fixture
            .runtime
            .delegate_background_as_child(root, Role::Worker, "CHILD", RunConfig::default())
            .unwrap();
        fixture.model.wait_for_request(1).await;
        let sibling = fixture
            .runtime
            .delegate_background_as_child(root, Role::Worker, "SIBLING", RunConfig::default())
            .unwrap();
        fixture.model.wait_for_request(2).await;
        root_gate.notify_one();
        assert_eq!(fixture.runtime.wait(root).await.unwrap(), terminal);
        child_gate.notify_one();
        assert_eq!(
            fixture.runtime.wait(child).await.unwrap(),
            AgentRunPhase::Done
        );
        wake_requested(&mut events, root).await;
        fixture
            .runtime
            .stop(root, runtime::StopScope::SelfOnly)
            .unwrap();
        let db = storage::Database::open(&StorageConfig {
            db_path: fixture._dir.path().join("held.db"),
            ..Default::default()
        })
        .unwrap();
        let before = db.run_context(&root.to_string()).unwrap().unwrap();
        // The host is processing an older wake request, not a new user action.
        for _ in 0..2 {
            assert!(matches!(
                fixture.runtime.wake_chat(
                    root,
                    RunConfig {
                        memory: Some(memory.clone()),
                        ..Default::default()
                    }
                ),
                Err(RuntimeError::RunRestoreFailed {
                    reason: RunRestoreFailure::StoppedByOperator,
                    ..
                })
            ));
            assert_eq!(db.run_context(&root.to_string()).unwrap().unwrap(), before);
            assert_eq!(fixture.runtime.inspect_agent(root).unwrap().phase, terminal);
            assert!(fixture.runtime.take_inbox(root).unwrap().is_empty());
        }
        assert_eq!(fixture.model.observed().await.len(), 3);
        fixture
            .model
            .add_keyed(
                "ROOT",
                [
                    Ok(tool_response("after-stop", "inbox", serde_json::json!({}))),
                    Ok(text_response("handled", FinishReason::Stop)),
                ],
            )
            .await;
        assert_eq!(
            fixture
                .runtime
                .resume_chat(
                    root,
                    RunConfig {
                        memory: Some(memory),
                        ..Default::default()
                    }
                )
                .unwrap(),
            root
        );
        // Done waits for held input; an unfinished Error first retries its
        // saved request. In both cases the report must remain available once.
        let _ = fixture.request_text(3).await;
        root_gate.notify_one();
        let after = fixture.model.wait_for_request(4).await;
        let serialized = serde_json::to_string(&after).unwrap();
        assert_eq!(
            serialized.matches("unique held report").count(),
            1,
            "{serialized}"
        );
        // A completion in the restored mailbox is now presented before inbox.
        assert_eq!(tool_result(&after, "after-stop"), "[]");
        assert_eq!(
            fixture
                .runtime
                .list_agents()
                .iter()
                .find(|agent| agent.run_id == sibling)
                .unwrap()
                .parent_run_id,
            Some(root)
        );
        fixture.runtime.cancel(root).unwrap();
        fixture.runtime.cancel(sibling).unwrap();
        fixture.runtime.wait(root).await.unwrap();
        fixture.runtime.wait(sibling).await.unwrap();
    }
}

#[tokio::test]
async fn operator_stopped_root_keeps_the_report_until_the_operator_resumes() {
    // Given: the operator stopped the root while its child kept running.
    let fixture = fixture().await;
    fixture
        .script("ROOT", &["root waits", "root handled the report"])
        .await;
    fixture.script("CHILD", &["child result"]).await;
    let child_gate = fixture.gate("CHILD").await;
    let mut events = fixture.bus.subscribe();
    let root = fixture.runtime.delegate_background(
        Role::Orchestrator,
        "ROOT".into(),
        RunConfig {
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    );
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: AgentRunPhase::Waiting,
            ..
        }) = events.recv().await.unwrap().kind
            && run_id == root.to_string()
        {
            break;
        }
    }
    let child = fixture
        .runtime
        .delegate_background_as_child(root, Role::Worker, "CHILD", RunConfig::default())
        .unwrap();
    fixture
        .runtime
        .stop(root, runtime::StopScope::SelfOnly)
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(root).await.unwrap(),
        AgentRunPhase::Stopped
    );
    // When: the child finishes.
    child_gate.notify_one();
    assert_eq!(
        fixture.runtime.wait(child).await.unwrap(),
        AgentRunPhase::Done
    );
    // Then: the report is held, and the stop suppresses the wake. The wake
    // decision is made right after the report is held, without spawning work,
    // so a probe emitted afterwards bounds the events to inspect.
    loop {
        if let EventKind::AgentMessage(AgentMessageEvent::Delivered {
            message,
            disposition: DeliveryDisposition::Held,
        }) = events.recv().await.unwrap().kind
            && message.recipient_run_id == root.to_string()
        {
            break;
        }
    }
    fixture.bus.emit(event_bus::Event::new(
        LifecycleEvent::BackgroundTaskCompleted {
            task_id: "probe-end".into(),
        },
    ));
    loop {
        match events.recv().await.unwrap().kind {
            EventKind::Lifecycle(LifecycleEvent::RootWakeRequested { .. }) => {
                panic!("an operator-stopped root must not be woken")
            }
            EventKind::Lifecycle(LifecycleEvent::BackgroundTaskCompleted { task_id })
                if task_id == "probe-end" =>
            {
                break;
            }
            _ => {}
        }
    }
    // When: the operator resumes the root, it receives the held report.
    fixture
        .runtime
        .resume_chat(root, RunConfig::default())
        .unwrap();
    let request = fixture.request_text(2).await;
    assert!(request.contains("child result"), "{request}");
    fixture.runtime.cancel(root).unwrap();
    fixture.runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn finished_subagent_is_woken_under_its_live_parents_authority() {
    // Given: a live root, and a middle child that finished while its own
    // background child was still working.
    let fixture = fixture().await;
    let _root_gate = fixture.gate("ROOT").await;
    fixture
        .script("MIDDLE", &["middle done", "middle handled the report"])
        .await;
    let middle_gate = fixture.gate("MIDDLE").await;
    fixture.script("GRAND", &["grandchild result"]).await;
    let grand_gate = fixture.gate("GRAND").await;
    let root = fixture.runtime.delegate_background(
        Role::Orchestrator,
        "ROOT".into(),
        RunConfig::default(),
    );
    fixture.model.wait_for_request(0).await;
    let middle = fixture
        .runtime
        .delegate_background_as_child(root, Role::Worker, "MIDDLE", RunConfig::default())
        .unwrap();
    fixture.model.wait_for_request(1).await;
    let grandchild = fixture
        .runtime
        .delegate_background_as_child(middle, Role::Worker, "GRAND", RunConfig::default())
        .unwrap();
    fixture.model.wait_for_request(2).await;
    middle_gate.notify_one();
    assert_eq!(
        fixture.runtime.wait(middle).await.unwrap(),
        AgentRunPhase::Done
    );
    // When: the grandchild finishes.
    middle_gate.notify_one();
    grand_gate.notify_one();
    assert_eq!(
        fixture.runtime.wait(grandchild).await.unwrap(),
        AgentRunPhase::Done
    );
    // Then: the middle child continues with the report.
    let request = fixture.request_text(3).await;
    assert!(request.contains("grandchild result"), "{request}");
    assert_eq!(
        fixture.runtime.wait(middle).await.unwrap(),
        AgentRunPhase::Done
    );
    fixture.runtime.cancel(root).unwrap();
    fixture.runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn subagent_message_to_a_finished_root_is_held_and_wakes_it() {
    let fixture = fixture().await;
    fixture.script("ROOT", &["root done"]).await;
    let _child_gate = fixture.gate("CHILD").await;
    let mut events = fixture.bus.subscribe();
    let root = fixture.runtime.delegate_background(
        Role::Orchestrator,
        "ROOT".into(),
        RunConfig {
            memory: Some(runtime::memory::MemoryBoundary::default()),
            ..Default::default()
        },
    );
    fixture.runtime.bind_thread_root("thread", root).unwrap();
    let child = fixture
        .runtime
        .delegate_background_as_child(root, Role::Worker, "CHILD", RunConfig::default())
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(root).await.unwrap(),
        AgentRunPhase::Done
    );
    let id = fixture
        .runtime
        .send_agent_message(child, root, AgentMessageKind::Send, "progress", None)
        .unwrap();
    loop {
        if let EventKind::AgentMessage(AgentMessageEvent::Delivered {
            message,
            disposition,
        }) = events.recv().await.unwrap().kind
            && message.message_id == id
        {
            assert_eq!(disposition, DeliveryDisposition::Held);
            break;
        }
    }
    wake_requested(&mut events, root).await;
    fixture.runtime.cancel(child).unwrap();
    fixture.runtime.wait(child).await.unwrap();
}

#[tokio::test]
async fn stopping_a_root_that_a_report_woke_and_failed_keeps_later_reports_held_until_resume() {
    let fixture = fixture().await;
    let memory = runtime::memory::MemoryBoundary::default();
    fixture
        .model
        .add_keyed(
            "ROOT",
            [
                Ok(text_response("root done", FinishReason::Stop)),
                Err(RuntimeError::Model {
                    reason: "scripted wake failure".into(),
                }),
            ],
        )
        .await;
    fixture.script("CHILD", &["unique held report"]).await;
    fixture.script("STRAGGLER", &["unique late report"]).await;
    let root_gate = fixture.gate("ROOT").await;
    let child_gate = fixture.gate("CHILD").await;
    let straggler_gate = fixture.gate("STRAGGLER").await;
    let mut events = fixture.bus.subscribe();
    let root = fixture.runtime.delegate_background(
        Role::Orchestrator,
        "ROOT".into(),
        RunConfig {
            memory: Some(memory.clone()),
            ..Default::default()
        },
    );
    fixture.runtime.bind_thread_root("thread", root).unwrap();
    fixture.model.wait_for_request(0).await;
    let child = fixture
        .runtime
        .delegate_background_as_child(root, Role::Worker, "CHILD", RunConfig::default())
        .unwrap();
    fixture.model.wait_for_request(1).await;
    // A second subagent keeps running past the woken root's failure and the operator's stop.
    let straggler = fixture
        .runtime
        .delegate_background_as_child(root, Role::Worker, "STRAGGLER", RunConfig::default())
        .unwrap();
    fixture.model.wait_for_request(2).await;
    root_gate.notify_one();
    assert_eq!(
        fixture.runtime.wait(root).await.unwrap(),
        AgentRunPhase::Done
    );
    child_gate.notify_one();
    assert_eq!(
        fixture.runtime.wait(child).await.unwrap(),
        AgentRunPhase::Done
    );
    wake_requested(&mut events, root).await;

    // The host wakes the root for the held report; the woken run fails.
    root_gate.notify_one();
    fixture
        .runtime
        .wake_chat(
            root,
            RunConfig {
                memory: Some(memory.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(root).await.unwrap(),
        AgentRunPhase::Error
    );
    assert!(
        fixture.runtime.automatic_wake_failure(root).is_some(),
        "an agent message woke it"
    );

    // The operator stops it: no later wake is accepted, whatever asks for it.
    fixture
        .runtime
        .stop(root, runtime::StopScope::SelfOnly)
        .unwrap();
    assert_eq!(fixture.runtime.automatic_wake_failure(root), None);
    for _ in 0..2 {
        assert!(matches!(
            fixture.runtime.wake_chat(
                root,
                RunConfig {
                    memory: Some(memory.clone()),
                    ..Default::default()
                }
            ),
            Err(RuntimeError::RunRestoreFailed {
                reason: RunRestoreFailure::StoppedByOperator,
                ..
            })
        ));
    }
    // The phase stays Error; the operator stop is what refuses the wakes.
    assert!(fixture.runtime.graceful_stop_requested(root));

    // A report that arrives only after the stop is held and does not wake the root either.
    let mut after_stop = fixture.bus.subscribe();
    straggler_gate.notify_one();
    assert_eq!(
        fixture.runtime.wait(straggler).await.unwrap(),
        AgentRunPhase::Done
    );
    loop {
        if let EventKind::AgentMessage(AgentMessageEvent::Delivered {
            message,
            disposition,
        }) = after_stop.recv().await.unwrap().kind
            && message.sender_run_id == straggler.to_string()
        {
            assert_eq!(disposition, DeliveryDisposition::Held);
            break;
        }
    }
    // The wake decision is made right after the report is held, without spawning work, so a probe
    // emitted afterwards bounds the events to inspect.
    fixture.bus.emit(event_bus::Event::new(
        LifecycleEvent::BackgroundTaskCompleted {
            task_id: "probe-end".into(),
        },
    ));
    loop {
        match after_stop.recv().await.unwrap().kind {
            EventKind::Lifecycle(LifecycleEvent::RootWakeRequested { .. }) => {
                panic!("a report after the stop must not wake the root")
            }
            EventKind::Lifecycle(LifecycleEvent::BackgroundTaskCompleted { task_id })
                if task_id == "probe-end" =>
            {
                break;
            }
            _ => {}
        }
    }
    assert!(fixture.runtime.automatic_wake_failure(root).is_none());

    // Only the operator's resume starts it again, and the report reaches it.
    fixture
        .model
        .add_keyed(
            "ROOT",
            [
                Ok(tool_response("after-stop", "inbox", serde_json::json!({}))),
                Ok(text_response("handled", FinishReason::Stop)),
            ],
        )
        .await;
    fixture
        .runtime
        .resume_chat(
            root,
            RunConfig {
                memory: Some(memory),
                ..Default::default()
            },
        )
        .unwrap();
    let _ = fixture.request_text(4).await;
    root_gate.notify_one();
    let after = fixture.model.wait_for_request(5).await;
    let serialized = serde_json::to_string(&after).unwrap();
    for report in ["unique held report", "unique late report"] {
        assert_eq!(
            serialized.matches(report).count(),
            1,
            "{report}: {serialized}"
        );
    }
    assert_eq!(fixture.runtime.automatic_wake_failure(root), None);
    fixture.runtime.cancel(root).unwrap();
    fixture.runtime.wait(root).await.unwrap();
}
