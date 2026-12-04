use std::sync::{Arc, Mutex};

use event_bus::{AgentRunPhase, EventBus, EventKind, LifecycleEvent, ToolEvent};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use serde_json::json;

use super::LoopState;
use crate::runtime::HookPoint;
use crate::{
    AgentInvocationContext, AgentModel, AgentRuntime, Role, RunConfig, RuntimeError, StopScope,
};
use tools::{ToolExecutor, ToolResult};

impl LoopState {
    pub(super) fn tool_mutation_hook(&self, point: HookPoint) {
        if let Some(runtime) = self.runtime()
            && let Ok(execution) = runtime.execution_snapshot(self.caller_run_id())
        {
            runtime.execution_hook(point, &execution);
        }
    }
}

#[derive(Default)]
struct Model {
    batch: Mutex<Option<Vec<ContentBlock>>>,
    hold_worker: bool,
    input: Mutex<Option<crate::quiesce::ProviderInput>>,
}

#[async_trait::async_trait]
impl AgentModel for Model {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    fn checkpoint_provider_input(&self, run: &str) -> Option<crate::quiesce::ProviderInput> {
        self.input
            .lock()
            .unwrap()
            .as_ref()
            .filter(|input| input.affinity_key == run)
            .cloned()
    }

    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        if role == Role::Worker && self.hold_worker {
            return std::future::pending().await;
        }
        if role == Role::Orchestrator && self.hold_worker {
            *self.input.lock().unwrap() = Some(crate::quiesce::ProviderInput {
                profile: "test".into(),
                protocol: model::ApiProtocol::OpenAiCompletions,
                edit_tool: config::EditToolConfig::Edit,
                affinity_key: invocation.run_id.clone(),
                replay: None,
                request: providers::ChatRequest {
                    sdk_boundary: None,
                    model: "test".into(),
                    messages: messages.to_vec(),
                    tools: tools.to_vec(),
                    tool_choice: None,
                    temperature: None,
                    max_tokens: None,
                    reasoning_effort: None,
                    service_tier: None,
                    output_schema: None,
                    observation: None,
                    responses_replay: None,
                    access_program: None,
                },
            });
        }
        let batch = if role == Role::Orchestrator {
            self.batch.lock().unwrap().take()
        } else {
            None
        };
        let finish_reason = if batch.is_some() {
            FinishReason::ToolUse
        } else {
            FinishReason::Stop
        };
        Ok(ChatResponse {
            message: Message {
                role: providers::Role::Assistant,
                content: batch.unwrap_or_else(|| {
                    vec![ContentBlock::Text {
                        text: "done".into(),
                    }]
                }),
            },
            finish_reason,
            usage: Default::default(),
            usage_reported: true,
        })
    }
}

struct Read;

#[async_trait::async_trait]
impl tools::Tool for Read {
    fn name(&self) -> &'static str {
        "read"
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    fn permissions(&self) -> tools::Permissions {
        tools::Permissions::read_only()
    }
    async fn execute(&self, _: serde_json::Value) -> Result<ToolResult, tools::ToolError> {
        Ok(ToolResult::success("read complete"))
    }
}

#[tokio::test]
async fn stop_at_parked_wait_preserves_the_completed_read_in_terminal_snapshot() {
    assert_stopped_snapshot_after_parked_wait(
        crate::budget_tracker::BudgetSettings::default(),
        true,
    )
    .await;
}

#[tokio::test]
async fn stop_at_parked_wait_takes_precedence_over_stall_limit() {
    // This limit would reject even the first non-progress-reporting read;
    // exercise the distinct, post-result threshold of wait alone.
    assert_stopped_snapshot_after_parked_wait(
        crate::budget_tracker::BudgetSettings {
            max_identical_tool_call_repeats: 1,
            ..Default::default()
        },
        false,
    )
    .await;
}

async fn assert_stopped_snapshot_after_parked_wait(
    budget: crate::budget_tracker::BudgetSettings,
    includes_read: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("stop-at-wait.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(Arc::new(Read)).unwrap();
    let model = Arc::new(Model {
        hold_worker: true,
        ..Model::default()
    });
    let runtime = AgentRuntime::new(bus, Arc::new(executor), model.clone())
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    let parent = runtime.delegate_background(
        Role::Orchestrator,
        "tool batch".into(),
        RunConfig {
            budget,
            ..Default::default()
        },
    );
    // Both runs are registered before this current-thread test yields to them.
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "wait target", RunConfig::default())
        .unwrap();
    let mut batch = Vec::new();
    if includes_read {
        batch.push(ContentBlock::ToolUse {
            id: "completed-read".into(),
            name: "read".into(),
            input: json!({}),
        });
    }
    batch.push(ContentBlock::ToolUse {
        id: "pending-wait".into(),
        name: "wait".into(),
        input: json!({"run_id":child.to_string()}),
    });
    *model.batch.lock().unwrap() = Some(batch);

    let parent_id = parent.to_string();
    let incarnation = runtime
        .execution_snapshot(parent)
        .unwrap()
        .publication()
        .incarnation();
    let mut quiesce = runtime.shared.quiesce.subscribe();
    let parked = async {
        loop {
            let event = events.recv().await.unwrap();
            if matches!(
                event.kind,
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id, to: AgentRunPhase::Waiting, ..
                }) if run_id == parent_id
            ) {
                break;
            }
        }
        // Request quiesce only after the wait (and any preceding read) has started.
        runtime.request_quiesce();
        while !runtime.shared.quiesce.acknowledged(parent, &incarnation) {
            assert!(
                !matches!(
                    runtime.quiesce_state(),
                    crate::quiesce::QuiesceState::Failed { .. }
                ),
                "the healthy parent could not park"
            );
            quiesce.changed().await.unwrap();
        }
    };
    tokio::select! {
        () = parked => {}
        _ = runtime.wait(parent) => panic!("parent ended before the wait parked"),
    }

    runtime.stop(parent, StopScope::SelfOnly).unwrap();
    assert!(
        runtime.wait(parent).await.unwrap() == AgentRunPhase::Stopped,
        "the explicit Stop must complete"
    );
    runtime.cancel(child).unwrap();
    runtime.wait(child).await.unwrap();

    let record = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(parent)
        .unwrap()
        .unwrap();
    let snapshot = crate::restore::RestoredState::from_record(&record).unwrap();
    let has_result = |id: &str, failed: bool| {
        snapshot
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| {
                matches!(block, ContentBlock::ToolResult { tool_call_id, is_error, .. }
                if tool_call_id == id && *is_error == failed)
            })
    };
    assert!(
        record.terminal_phase == "Stopped",
        "the snapshot must be Stopped"
    );
    if includes_read {
        assert!(
            has_result("completed-read", false),
            "the stopped snapshot lost the completed read"
        );
    }
    assert!(
        has_result("pending-wait", true),
        "the stopped snapshot must close the batch with a wait error"
    );
}

async fn stop_at_fence(point: HookPoint) {
    let (name, input) = match point {
        HookPoint::BeforeNextDelegateValidation | HookPoint::BeforeDelegateWaveExitValidation => (
            "delegate",
            json!({"target": {"role": "worker"}, "prompt": "Complete the work"}),
        ),
        HookPoint::BeforeToolWaveExitValidation => ("read", json!({})),
        _ => ("inbox", json!({})),
    };
    let tool_call = |id: &str| ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input: input.clone(),
    };
    let mut batch = vec![tool_call("first")];
    if point == HookPoint::BeforeNextDelegateValidation {
        batch.push(tool_call("second"));
    }
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(Arc::new(Read)).unwrap();
    let runtime = AgentRuntime::new(
        bus,
        Arc::new(executor),
        Arc::new(Model {
            batch: Mutex::new(Some(batch)),
            ..Model::default()
        }),
    );
    let parent = runtime.delegate_background(
        Role::Orchestrator,
        "tool batch".into(),
        RunConfig::default(),
    );
    let execution = runtime.execution_snapshot(parent).unwrap();
    let weak = runtime.downgrade();
    // Deliver Stop inline right before the selected fence reads it. This also
    // pins the wave-exit race after the pre-fix code's earlier interrupt check.
    runtime.on_execution(point, &execution, move || {
        weak.upgrade()
            .unwrap()
            .stop(parent, StopScope::SelfOnly)
            .unwrap();
    });

    let phase = runtime.wait(parent).await.unwrap();
    if point == HookPoint::BeforeNextDelegateValidation {
        let children = runtime
            .list_agents()
            .into_iter()
            .filter(|agent| agent.parent_run_id == Some(parent))
            .collect::<Vec<_>>();
        assert_eq!(children.len(), 1, "do not start the second delegate");
        let child_phase = runtime.wait(children[0].run_id).await.unwrap();
        assert_eq!(
            (phase, child_phase),
            (AgentRunPhase::Stopped, AgentRunPhase::Done),
            "SelfOnly must not cancel the first delegate",
        );
    } else {
        assert_eq!(phase, AgentRunPhase::Stopped);
    }

    let parent = parent.to_string();
    let (events, lagged) = events.drain_pending_snapshot_counting_lag();
    assert_eq!(lagged, 0);
    let mut started = Vec::new();
    let mut completed = Vec::new();
    let mut stopped = false;
    for event in &events {
        match &event.kind {
            EventKind::Tool(ToolEvent::ToolStarted {
                run_id, call_id, ..
            }) if run_id.as_deref() == Some(&parent) => started.push(call_id.as_str()),
            EventKind::Tool(ToolEvent::ToolCompleted {
                run_id,
                call_id,
                is_error,
                ..
            }) if run_id.as_deref() == Some(&parent) => {
                completed.push((call_id.as_str(), *is_error))
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) if run_id == &parent && *to == AgentRunPhase::Stopped => {
                assert_eq!(reason.as_deref(), Some("stopped"));
                stopped = true;
            }
            _ => {}
        }
    }
    assert!(stopped);
    match point {
        HookPoint::BeforeNextDelegateValidation => assert_eq!(started, ["first"]),
        HookPoint::BeforeDelegateWaveExitValidation | HookPoint::BeforeToolWaveExitValidation => {
            assert_eq!(started, ["first"]);
            assert_eq!(completed, [("first", false)], "retain the completed result");
        }
        _ => {
            assert!(started.is_empty());
            assert!(completed.is_empty());
        }
    }
}

#[tokio::test]
async fn stop_before_next_delegate_does_not_cancel_first_child() {
    stop_at_fence(HookPoint::BeforeNextDelegateValidation).await;
}

#[tokio::test]
async fn stop_during_batch_validation() {
    stop_at_fence(HookPoint::BeforeToolBatchValidation).await;
}

#[tokio::test]
async fn stop_during_local_tool_validation() {
    stop_at_fence(HookPoint::BeforeLocalToolValidation).await;
}

#[tokio::test]
async fn stop_during_delegate_wave_exit_validation() {
    stop_at_fence(HookPoint::BeforeDelegateWaveExitValidation).await;
}

#[tokio::test]
async fn stop_during_tool_wave_exit_validation() {
    stop_at_fence(HookPoint::BeforeToolWaveExitValidation).await;
}
