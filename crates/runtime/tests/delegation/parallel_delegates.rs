use crate::support;

use std::sync::Arc;

use event_bus::{AgentRunPhase, EventBus, EventKind, EventReceiver, LifecycleEvent};
use providers::{ContentBlock, FinishReason};
use runtime::{AgentRuntime, Role, RunConfig, RunId, RuntimeError};
use serde_json::json;
use support::{ScriptedModel, text_response, tool_response, tool_responses};
use tokio::sync::Notify;
use tools::ToolExecutor;

struct Fixture {
    runtime: AgentRuntime,
    model: Arc<ScriptedModel>,
    events: EventReceiver,
    gates: [Arc<Notify>; 2],
}

impl Fixture {
    async fn new(first_fails: bool) -> Self {
        let bus = Arc::new(EventBus::new(256));
        let events = bus.subscribe();
        let model = Arc::new(ScriptedModel::new([]));
        model
            .add_keyed(
                "ROOT",
                [
                    Ok(tool_responses([
                        ("first", "delegate", json!({"target": {"role": "worker"},"prompt": "FIRST"})),
                        (
                            "second",
                            "delegate",
                            json!({"target": {"role": "worker"},"prompt": "SECOND", "background": false}),
                        ),
                    ])),
                    Ok(text_response("done", FinishReason::Stop)),
                ],
            )
            .await;
        let gates = [Arc::new(Notify::new()), Arc::new(Notify::new())];
        for (index, marker) in ["FIRST", "SECOND"].into_iter().enumerate() {
            model.gate_key(marker, gates[index].clone()).await;
            let response = if index == 0 && first_fails {
                Err(RuntimeError::Model {
                    reason: "child failed".into(),
                })
            } else {
                Ok(text_response(marker, FinishReason::Stop))
            };
            model.add_keyed(marker, [response]).await;
        }
        let runtime =
            AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
                .with_sequential_run_ids();
        Self {
            runtime,
            model,
            events,
            gates,
        }
    }

    async fn start_both(&mut self) -> RunId {
        let parent = self.runtime.delegate_background(
            Role::Orchestrator,
            "ROOT".into(),
            RunConfig::default(),
        );
        let mut started = Vec::new();
        while started.len() < 2 {
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStarted {
                run_id,
                parent_run_id,
                ..
            }) = self.events.recv().await.expect("start event").kind
                && parent_run_id.as_deref() == Some(parent.to_string().as_str())
            {
                eprintln!("awaited child started: {run_id}");
                started.push(run_id);
            }
        }
        assert_eq!(started, ["run-2", "run-3"]);
        parent
    }

    async fn assert_results(&self, first_status: &str, first_output: Option<&str>) {
        let observed = self.model.observed().await;
        let results: Vec<_> = observed
            .last()
            .expect("parent next turn")
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                } => content.first().map(|item| match item {
                    providers::ToolResultContent::Text { text } => {
                        (tool_call_id.as_str(), text.as_str(), *is_error)
                    }
                    providers::ToolResultContent::Image { .. }
                    | providers::ToolResultContent::Video { .. } => {
                        panic!("unexpected image result")
                    }
                }),
                _ => None,
            })
            .collect();
        let [("first", first, false), ("second", second, false)] = results[..] else {
            panic!("expected exactly two successful tools in call order: {results:?}");
        };
        let first: serde_json::Value = serde_json::from_str(first).unwrap();
        let second: serde_json::Value = serde_json::from_str(second).unwrap();
        assert_eq!(first["run_id"], "run-2");
        assert_eq!(first["status"], first_status);
        assert_eq!(first["output"].as_str(), first_output);
        assert_eq!(second["run_id"], "run-3");
        assert_eq!(second["status"], "completed");
        assert_eq!(second["output"], "SECOND");
    }
}

#[tokio::test]
async fn awaited_delegates_overlap_and_results_keep_call_order() {
    // Given: neither child can complete until the test releases its gate.
    let mut fixture = Fixture::new(false).await;
    // When: both start in one batch, then the second completes first.
    let parent = fixture.start_both().await;
    fixture.gates[1].notify_one();
    assert_eq!(
        fixture.runtime.wait(RunId::new(3)).await,
        Ok(AgentRunPhase::Done)
    );
    fixture.gates[0].notify_one();
    assert_eq!(fixture.runtime.wait(parent).await, Ok(AgentRunPhase::Done));
    // Then: completion order does not change result order.
    fixture.assert_results("completed", Some("FIRST")).await;
}

#[tokio::test]
async fn failed_awaited_child_does_not_prevent_sibling_result() {
    // Given: the first child fails after both have started.
    let mut fixture = Fixture::new(true).await;
    // When: release the failure before allowing the sibling to complete.
    let parent = fixture.start_both().await;
    fixture.gates[0].notify_one();
    assert_eq!(
        fixture.runtime.wait(RunId::new(2)).await,
        Ok(AgentRunPhase::Error)
    );
    fixture.gates[1].notify_one();
    assert_eq!(fixture.runtime.wait(parent).await, Ok(AgentRunPhase::Done));
    // The failed child and its successful sibling retain their own snapshots.
    fixture.assert_results("failed", None).await;
}

#[tokio::test]
async fn awaited_child_keeps_attention_snapshot_when_user_input_arrives() {
    // Given: a root Orchestrator awaiting its direct Worker child. The child stays
    // actively working: an idle interactive turn would end the wait by itself.
    let review_storage = support::ReviewStorage::new();
    let model = Arc::new(ScriptedModel::new([]));
    model
        .add_keyed(
            "ROOT",
            [
                Ok(tool_response(
                    "foreground",
                    "delegate",
                    json!({"target":{"role":"worker"}, "prompt":"CHILD"}),
                )),
                Ok(text_response("Parent handled input", FinishReason::Stop)),
            ],
        )
        .await;
    model
        .add_keyed(
            "CHILD",
            [Ok(text_response("child finished", FinishReason::Stop))],
        )
        .await;
    model.gate_key("CHILD", Arc::new(Notify::new())).await;
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_sequential_run_ids();
    let parent =
        runtime.delegate_background(Role::Orchestrator, "ROOT".into(), RunConfig::default());
    // The parent enters Waiting only while blocked in the awaited delegate.
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: AgentRunPhase::Waiting,
            ..
        }) = events.recv().await.unwrap().kind
            && run_id == parent.to_string()
        {
            break;
        }
    }
    review_storage.attach(&runtime);
    // When: user input arrives while the child is still running.
    runtime
        .send_message(parent, "New instruction".into())
        .unwrap();
    assert_eq!(runtime.wait(parent).await.unwrap(), AgentRunPhase::Done);
    runtime.cancel(RunId::new(2)).unwrap();
    runtime.wait(RunId::new(2)).await.unwrap();

    let observed = model.observed().await;
    let result = observed
        .last()
        .unwrap()
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } if tool_call_id == "foreground" => {
                let providers::ToolResultContent::Text { text } = content.first().unwrap() else {
                    panic!("expected text result");
                };
                assert!(!is_error, "{text}");
                Some(
                    serde_json::from_str::<serde_json::Value>(text)
                        .expect("nonterminal delegation retains its attention snapshot"),
                )
            }
            _ => None,
        })
        .unwrap();
    // Then: the delegate returns the still-running child's snapshot, not an error.
    assert_eq!(result["run_id"], "run-2");
    assert_eq!(result["phase"], "Running");
    assert_eq!(result["user_input_ready"], true);
    assert_eq!(result["needs_user_input"], false);
    assert_eq!(result["has_pending_question"], false);
    assert!(result.get("timed_out").is_none(), "{result}");
}

#[tokio::test]
async fn parent_cancellation_reaches_all_awaited_children() {
    // Given: both awaited children are blocked on their gates.
    let mut fixture = Fixture::new(false).await;
    let parent = fixture.start_both().await;
    // When: cancel the parent without releasing either child.
    fixture.runtime.cancel(parent).expect("cancel parent");
    // Then: the entire family terminates without a gate release.
    for run in [parent, RunId::new(2), RunId::new(3)] {
        assert_eq!(fixture.runtime.wait(run).await, Ok(AgentRunPhase::Error));
    }
}

#[tokio::test]
async fn cancelled_awaited_child_does_not_prevent_sibling_result() {
    // Given: two children have started and neither has completed.
    let mut fixture = Fixture::new(false).await;
    let parent = fixture.start_both().await;
    // When: cancel only the first, and let the sibling complete normally.
    fixture.runtime.cancel(RunId::new(2)).expect("cancel child");
    assert_eq!(
        fixture.runtime.wait(RunId::new(2)).await,
        Ok(AgentRunPhase::Error)
    );
    fixture.gates[1].notify_one();
    assert_eq!(fixture.runtime.wait(parent).await, Ok(AgentRunPhase::Done));
    // Then: cancellation retains the existing per-call phase result.
    fixture.assert_results("cancelled", None).await;
}

#[tokio::test]
async fn non_delegate_meta_op_remains_a_wave_barrier() {
    // Given: a list_agents effect separates an overlapping pair from a tail delegate.
    let mut fixture = Fixture::new(false).await;
    fixture
        .model
        .add_keyed(
            "ROOT",
            [
                Ok(tool_responses([
                    (
                        "first",
                        "delegate",
                        json!({"target": {"role": "worker"},"prompt": "FIRST"}),
                    ),
                    (
                        "second",
                        "delegate",
                        json!({"target": {"role": "worker"},"prompt": "SECOND"}),
                    ),
                    ("barrier", "list_agents", json!({})),
                    (
                        "tail",
                        "delegate",
                        json!({"target": {"role": "worker"},"prompt": "TAIL"}),
                    ),
                ])),
                Ok(text_response("done", FinishReason::Stop)),
            ],
        )
        .await;
    fixture
        .model
        .add_keyed("TAIL", [Ok(text_response("tail", FinishReason::Stop))])
        .await;
    // When: both children are blocked, then released in reverse order.
    let parent = fixture.start_both().await;
    assert_eq!(fixture.runtime.list_agents().len(), 3);
    fixture.gates[1].notify_one();
    assert_eq!(
        fixture.runtime.wait(RunId::new(3)).await,
        Ok(AgentRunPhase::Done)
    );
    fixture.gates[0].notify_one();
    assert_eq!(fixture.runtime.wait(parent).await, Ok(AgentRunPhase::Done));
    // Then: the barrier saw the completed pair, but not the tail child.
    let observed = fixture.model.observed().await;
    let results: Vec<_> = observed
        .last()
        .expect("parent turn")
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } => Some((tool_call_id.as_str(), content)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        ["first", "second", "barrier", "tail"]
    );
    let providers::ToolResultContent::Text { text } = &results[2].1[0] else {
        panic!("expected text result");
    };
    let agents: serde_json::Value = serde_json::from_str(text).expect("agent list");
    let agents = agents.as_array().expect("array");
    assert_eq!(agents.len(), 3);
    for child in &agents[1..] {
        assert_eq!(child["phase"], "Done");
    }
}
