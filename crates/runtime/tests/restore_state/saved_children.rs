// Most of these cases watch saved children through Linux-only process control (`HeldWorker`).
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
use crate::support::{ScriptedModel, text_response, tool_response};
use event_bus::{AgentMessageKind, AgentRunPhase, EventBus, EventKind, LifecycleEvent};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolResultContent, ToolSpec};
use runtime::{
    AgentInvocationContext, AgentModel, AgentRuntime, Role, RunConfig, RunId, RunStore,
    RuntimeError,
};
use sandbox::DirectSandbox;
use serde_json::{Value, json};
use std::sync::Arc;
use storage::{Database, Storage, StorageConfig};
use tokio::sync::Notify;
use tools::ToolExecutor;

struct Fixture {
    dir: tempfile::TempDir,
    config: StorageConfig,
    storage: Storage,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("saved.sqlite"),
            ..Default::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        Self {
            dir,
            config,
            storage,
        }
    }

    fn runtime(&self, model: Arc<dyn AgentModel>) -> AgentRuntime {
        let bus = Arc::new(EventBus::new(256));
        let tools = Arc::new(ToolExecutor::with_standard_tools(
            bus.clone(),
            Arc::new(DirectSandbox::new_unchecked()),
        ));
        AgentRuntime::new(bus, tools, model)
            .with_run_store(RunStore::open(&self.config, self.storage.handle()).unwrap())
    }
}

fn tool_value(messages: &[Message], id: &str) -> Value {
    let (body, is_error) = messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|b| {
            if let ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } = b
                && tool_call_id == id
                && let [ToolResultContent::Text { text }] = content.as_slice()
            {
                return Some((text, *is_error));
            }
            None
        })
        .unwrap_or_else(|| panic!("tool {id} was not returned to the provider"));
    assert!(!is_error, "{body}");
    serde_json::from_str(body).unwrap()
}

fn run_output(id: &str, run: RunId) -> ChatResponse {
    tool_response(id, "run_output", json!({"run_id":run.to_string()}))
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_excluded_active_shell_child_restarts_only_after_parent_send() {
    struct HeldWorker {
        command: String,
        entered: Notify,
    }

    #[async_trait::async_trait]
    impl AgentModel for HeldWorker {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "held-fixture".into()
        }
        async fn complete(
            &self,
            _: &AgentInvocationContext,
            role: Role,
            messages: &[Message],
            _: &[ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            if role == Role::Orchestrator {
                return Ok(text_response("first parent response", FinishReason::Stop));
            }
            if let Some(ContentBlock::ToolResult {
                content, is_error, ..
            }) = messages.last().and_then(|m| m.content.last())
            {
                assert!(!is_error, "{content:?}");
                self.entered.notify_one();
                return std::future::pending().await;
            }
            Ok(tool_response(
                "held-shell",
                "shell",
                json!({"command":self.command, "yield_ms":0}),
            ))
        }
    }

    let f = Fixture::new();
    use std::io::Read;
    use storage::recovery::restart::clean_stop::{ColdBoot, ColdBootIdentity};
    use storage::recovery::restart::{RestartMetadata, RestartMutation, RestartPurpose};

    let effect = f.dir.path().join("effect");
    let entered = f.dir.path().join("entered");
    let hold = f.dir.path().join("hold");
    assert!(
        std::process::Command::new("mkfifo")
            .args([&hold, &entered])
            .status()
            .unwrap()
            .success()
    );
    let old_model = Arc::new(HeldWorker {
        command: format!(
            "printf 'launch\\n' >> '{}'; printf 'entered\\n' > '{}'; read value < '{}'",
            effect.display(),
            entered.display(),
            hold.display()
        ),
        entered: Notify::new(),
    });
    let old = f.runtime(old_model.clone());
    let parent = old
        .delegate_chat(
            "saved",
            Role::Orchestrator,
            "old".into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_eq!(old.wait(parent).await.unwrap(), AgentRunPhase::Done);
    let child = old
        .delegate_background_as_child(parent, Role::Worker, "held", RunConfig::default())
        .unwrap();
    old_model.entered.notified().await;
    tokio::task::spawn_blocking(move || {
        let mut marker = String::new();
        std::fs::File::open(entered)
            .unwrap()
            .read_to_string(&mut marker)
            .unwrap();
        assert_eq!(marker, "entered\n");
    })
    .await
    .unwrap();
    let attempt = old.begin_clean_stop().unwrap();
    let owners = old
        .interrupt_clean_stop(
            &attempt,
            tokio::time::Instant::now() + std::time::Duration::from_secs(24 * 60 * 60),
        )
        .unwrap();
    assert!(owners.contains(&child), "worker's shell is still running");
    let capture = old.reserve_clean_stop_capture(&attempt).unwrap();
    old.retire_clean_stop(&attempt).unwrap();
    old.join_clean_stop_runs().await.unwrap();
    let db = Database::open_read_only(&f.config.db_path).unwrap();
    let storage_version = *storage::supported_schema_versions().unwrap().end();
    let metadata = RestartMetadata {
        restart_id: "shell-excluded".into(),
        capture_id: "shell-capture".into(),
        config_identity: "saved-child-config".into(),
        old_epoch: 1,
        old_build: core_instance::handoff::running_elf_identity().unwrap(),
        purpose: RestartPurpose::CleanStop,
        handoff_version: core_instance::HANDOFF_FORMAT_VERSION,
        storage_version,
        snapshot_version: 5,
        old_builtin_tool_names: old.restart_builtin_tool_names(),
        old_compiled_catalog_fingerprint: None,
        new_compiled_catalog_fingerprint: None,
        old_effective_tools_fingerprint: None,
        new_effective_tools_fingerprint: None,
    };
    let boot = ColdBoot::fixture(ColdBootIdentity {
        db_identity: db.retention_identity().unwrap(),
        config_identity: metadata.config_identity.clone(),
        epoch: 2,
        build: metadata.old_build.clone(),
        handoff_version: metadata.handoff_version,
        storage_version,
        snapshot_version: metadata.snapshot_version,
    });
    let tx = f
        .storage
        .handle()
        .mutate_restart(
            metadata.restart_id.clone(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    old.write_clean_stop_capture(
        &capture,
        &[(
            parent,
            runtime::quiesce::RecoveryRecipe {
                settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                policy: runtime::quiesce::ResumePolicy::CoreOwned,
                goal_id: None,
                lane: None,
                descriptor: None,
            },
        )]
        .into(),
        &Default::default(),
        &Default::default(),
        tx,
    )
    .unwrap();
    drop(old);
    let child_id = child.to_string();
    let row = db.run_context(&child_id).unwrap().unwrap();
    let intent = db.resume_intent(&child_id).unwrap().unwrap();
    let revision = db.resume_intent_revision(&child_id).unwrap();
    let child_snapshot = db.snapshot_bundle(&child_id).unwrap().unwrap();
    assert_eq!(row.terminal_phase, "Checkpoint");
    assert!(row.restorable, "child descriptor: {}", row.config_json);
    let decoded: runtime::quiesce::ResumeIntent = serde_json::from_str(&intent.payload).unwrap();
    assert!(decoded.active);
    assert_eq!(decoded.stop_reason, None);

    let model = Arc::new(ScriptedModel::new([
        Ok(run_output("saved-child", child)),
        Ok(text_response(
            "parent checked the child",
            FinishReason::Stop,
        )),
        Ok(run_output("running-child", child)),
        Ok(text_response(
            "parent checked the resumed child",
            FinishReason::Stop,
        )),
        Ok(run_output("completed-child", child)),
        Ok(text_response(
            "parent checked the new result",
            FinishReason::Stop,
        )),
    ]));
    let child_gate = Arc::new(Notify::new());
    model.gate_key("held", child_gate.clone()).await;
    model
        .add_keyed(
            "held",
            [Ok(text_response(
                "child continued once",
                FinishReason::Stop,
            ))],
        )
        .await;
    let fresh = f.runtime(model.clone());
    fresh.record_cold_excluded_children(db.cold_excluded_children(&boot, None).unwrap());
    let mut events = fresh.event_bus().subscribe();
    let mut restored_events = fresh.event_bus().subscribe();
    assert_eq!(
        fresh
            .continue_goal(parent, "new".into(), RunConfig::default())
            .unwrap(),
        parent
    );
    parent_turn(&mut events, parent).await;
    let messages = model.observed().await;
    assert_eq!(messages.len(), 2);
    let output = tool_value(&messages[1], "saved-child");
    assert_eq!(output["status"], "saved_not_restored");
    assert!(
        output["reason"]
            .as_str()
            .unwrap()
            .starts_with("shell active at end of natural wait"),
        "{output}"
    );
    assert!(output["phase"].is_null() && output["output"].is_null());
    for absent in [
        "output_ref",
        "output_bytes",
        "turn_generation",
        "continuation_blocked",
    ] {
        assert!(output.get(absent).is_none(), "{output}");
    }
    assert_eq!(output["continuable"], true, "{output}");
    assert!(fresh.inspect_agent(child).is_err());
    assert_eq!(db.resume_intent(&child_id).unwrap(), Some(intent));
    assert_eq!(db.resume_intent_revision(&child_id).unwrap(), revision);
    assert_eq!(
        db.snapshot_bundle(&child_id)
            .unwrap()
            .unwrap()
            .snapshot_revision,
        child_snapshot.snapshot_revision
    );

    // R3: only an explicit parent send may start this active, uncommitted child.
    fresh
        .send_agent_message(parent, child, AgentMessageKind::Send, "continue", None)
        .unwrap();
    model.wait_for_request(2).await;
    fresh
        .send_message(parent, "observe the running child".into())
        .unwrap();
    parent_turn(&mut events, parent).await;
    let running = tool_value(model.observed().await.last().unwrap(), "running-child");
    assert_eq!(running["status"], "still_running");
    assert!(running["reason"].is_null() && running.get("output_ref").is_none());
    child_gate.notify_one();
    assert_eq!(fresh.wait(child).await.unwrap(), AgentRunPhase::Done);
    parent_turn(&mut events, parent).await;
    let completed = tool_value(model.observed().await.last().unwrap(), "completed-child");
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["output"], "child continued once");
    assert!(completed["reason"].is_null());
    let observed = model.observed().await;
    let child_requests = observed
        .iter()
        .filter(|messages| {
            messages
                .iter()
                .find(|message| message.role == providers::Role::User)
                .is_some_and(|message| {
                    message.content.iter().any(|block| {
                        matches!(block,
            ContentBlock::Text { text } if text == "held")
                    })
                })
        })
        .count();
    assert_eq!(child_requests, 1);
    let mut restored = 0;
    loop {
        match restored_events.recv().await.unwrap().kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunRestored { run_id, .. })
                if run_id == child_id =>
            {
                restored += 1
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Done,
                ..
            }) if run_id == child_id => break,
            _ => (),
        }
    }
    assert_eq!(restored, 1);
    assert_eq!(std::fs::read_to_string(effect).unwrap(), "launch\n");
    fresh.cancel(parent).unwrap();
    fresh.wait(parent).await.unwrap();
}

async fn parent_turn(events: &mut event_bus::EventReceiver, parent: RunId) {
    parent_turn_after(events, parent, 0).await;
}

async fn parent_turn_after(
    events: &mut event_bus::EventReceiver,
    parent: RunId,
    previous_context_len: u64,
) {
    let wanted = parent.to_string();
    loop {
        match events.recv().await.unwrap().kind {
            EventKind::Lifecycle(LifecycleEvent::TurnCompleted {
                run_id,
                context_len,
            }) if run_id == wanted && context_len > previous_context_len => {
                break;
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Error,
                reason,
                ..
            }) if run_id == wanted => panic!("parent restore failed: {reason:?}"),
            _ => (),
        }
    }
}

struct WithReviewModels(Arc<ScriptedModel>);

#[async_trait::async_trait]
impl AgentModel for WithReviewModels {
    fn selected_model(&self, role: Role, hint: Option<&str>) -> String {
        self.0.selected_model(role, hint)
    }

    fn review_models(&self, _: Option<&str>) -> Result<runtime::ReviewCandidates, RuntimeError> {
        Ok(runtime::ReviewCandidates::new(vec![
            config::ChainEntryConfig::route("reviewer"),
        ]))
    }

    async fn complete(
        &self,
        ctx: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.0.complete(ctx, role, messages, tools).await
    }
}

#[tokio::test]
async fn same_id_chat_restores_observe_and_attach_a_nonrestorable_final_worker() {
    for route in ["followup", "resume", "wake"] {
        let f = Fixture::new();
        let mut response = text_response("  作業結果\r\n", FinishReason::Stop);
        response.message.content.push(ContentBlock::Text {
            text: "もう一行  ".into(),
        });
        let original = "  作業結果\r\n\nもう一行  ";
        let first = Arc::new(ScriptedModel::new([
            Ok(tool_response(
                "worker",
                "delegate",
                json!({"target":{"role":"worker"}, "prompt":"IMPLEMENT"}),
            )),
            Ok(response),
            Ok(text_response("Original parent turn", FinishReason::Stop)),
        ]));
        let old = f.runtime(first.clone());
        let parent = old
            .delegate_chat(
                "terminal-worker",
                Role::Orchestrator,
                "PARENT".into(),
                RunConfig::default(),
            )
            .unwrap();
        assert_eq!(old.wait(parent).await.unwrap(), AgentRunPhase::Done);
        let worker = old
            .list_agents()
            .into_iter()
            .find(|agent| agent.run_id != parent)
            .unwrap()
            .run_id;
        let before = first.observed().await;
        let saved = tool_value(before.last().unwrap(), "worker");
        assert_eq!(saved["output"], original);
        let old_ref = saved["output_ref"].as_str().unwrap();
        let db = Database::open_read_only(&f.config.db_path).unwrap();
        let worker_id = worker.to_string();
        let mut record = db.run_context(&worker_id).unwrap().unwrap();
        assert_eq!(record.terminal_phase, "Done");
        // A child with a saved memory refusal still has readable final output.
        let mut descriptor: runtime::restore::RunRestoreDescriptor =
            serde_json::from_str(&record.config_json).unwrap();
        let refusal = "復元対象外の実行状態: memory";
        descriptor.restorable = false;
        descriptor.non_restorable_reason = Some(refusal.into());
        record.restorable = false;
        record.config_json = serde_json::to_string(&descriptor).unwrap();
        f.storage.handle().upsert_run_context(&record).unwrap();
        let intent = db.resume_intent(&worker_id).unwrap();
        let parent_record = db.run_context(&parent.to_string()).unwrap().unwrap();
        let old_boundary = serde_json::from_str::<Vec<Message>>(&parent_record.messages_json)
            .unwrap()
            .iter()
            .filter(|message| message.role != providers::Role::System)
            .count() as u64;
        drop(old);

        let next = Arc::new(ScriptedModel::new([
            Ok(run_output("saved", worker)),
            Ok(tool_response(
                "review-with-attachment",
                "delegate",
                json!({
                    "target":{"role":"reviewer"}, "prompt":"REVIEW_SAVED", "review_of":worker_id,
                    "output_attachments":[{"run_id":worker_id,"output_ref":old_ref}]
                }),
            )),
            Ok(text_response("Restored parent turn", FinishReason::Stop)),
        ]));
        next.add_keyed(
            "REVIEW_SAVED",
            [Ok(text_response("Review recorded", FinishReason::Stop))],
        )
        .await;
        let fresh = f.runtime(Arc::new(WithReviewModels(next.clone())));
        let mut events = fresh.event_bus().subscribe();
        let authority = RunConfig::default();
        if route == "followup" {
            assert_eq!(
                fresh
                    .continue_goal(parent, "OBSERVE".into(), authority)
                    .unwrap(),
                parent
            );
        } else {
            let restored = if route == "resume" {
                fresh.resume_chat(parent, authority)
            } else {
                fresh.wake_chat(parent, authority)
            };
            assert_eq!(restored.unwrap(), parent);
            fresh.send_message(parent, "OBSERVE".into()).unwrap();
        }
        // Resume/Wake can re-publish the already-completed saved turn before
        // accepting OBSERVE. That old event says nothing about this test turn.
        parent_turn_after(&mut events, parent, old_boundary).await;
        let requests = next.observed().await;
        let reply = tool_value(&requests[1], "saved");
        assert_eq!(reply["status"], "completed", "{route}");
        assert_eq!(reply["output"], original, "{route}");
        assert_eq!(reply["output_ref"], old_ref, "{route}");
        assert_eq!(reply["output_bytes"], original.len());
        assert_eq!(reply["continuable"], false);
        assert_eq!(reply["continuation_blocked"], refusal);
        assert_eq!(
            tool_value(requests.last().unwrap(), "review-with-attachment")["status"],
            "completed"
        );
        let reviewer = &requests[2];
        assert!(reviewer.iter().flat_map(|m| &m.content).any(|b| matches!(b, ContentBlock::Text { text } if text.starts_with("REVIEW_SAVED") && text.contains(original))));
        assert!(fresh.inspect_agent(worker).is_err());
        assert_eq!(db.resume_intent(&worker_id).unwrap(), intent);
        fresh.cancel(parent).unwrap();
        fresh.wait(parent).await.unwrap();
    }
}
