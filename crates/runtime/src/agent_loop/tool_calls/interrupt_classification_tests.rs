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

struct Model(Mutex<Option<Vec<ContentBlock>>>);

#[async_trait::async_trait]
impl AgentModel for Model {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    async fn complete(
        &self,
        _: &AgentInvocationContext,
        role: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let batch = if role == Role::Orchestrator {
            self.0.lock().unwrap().take()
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
        Arc::new(Model(Mutex::new(Some(batch)))),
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
