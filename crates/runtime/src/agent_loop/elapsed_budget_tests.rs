use super::super::*;
use crate::budget_tracker::{BudgetContext, BudgetDecision, BudgetSettings, ResourceLimit};
use crate::escalation_review::support::SingleQuestion as _;
use event_bus::{AgentMessage, AgentMessageKind, EventKind, OrchestratorEvent};
use futures_util::poll;
use serde_json::json;
use std::time::Duration;

struct StartedModel(tokio::sync::mpsc::UnboundedSender<()>);

#[async_trait::async_trait]
impl AgentModel for StartedModel {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        let _ = self.0.send(());
        std::future::pending().await
    }

    fn requires_admission(&self) -> bool {
        false
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "blocked".into()
    }
}

pub(super) async fn child_fixture() -> (watch::Sender<RunInterrupt>, crate::AgentRuntime, LoopState)
{
    let (cancel, cancel_rx) = watch::channel(RunInterrupt::None);
    let (_template_runtime, mut state) = super::super::delegate_cleanup_tests::fixture(cancel_rx);
    let bus = Arc::new(EventBus::new(128));
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let runtime = crate::AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        Arc::new(StartedModel(started)),
    );
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    starts.recv().await.unwrap();
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    // Both live runs are inside the model before a test queues input or attaches
    // storage. Their startup drains cannot steal the test loop's input.
    starts.recv().await.unwrap();
    state.shared = loop_shared(&Arc::downgrade(&runtime.shared), None).unwrap();
    state.task.parent = Some(parent);
    state.task.run_id = child;
    state.task.role = Role::Worker;
    state.task.mailbox = runtime.run_mailbox(child).unwrap();
    state.channels.mailbox_version_rx = state.task.mailbox.subscribe_version();
    state.context = AgentContext::new(child, Role::Worker);
    state.budget = crate::budget_tracker::BudgetCounters::default();
    state.transition(AgentRunPhase::Running, None).unwrap();
    (cancel, runtime, state)
}

fn message(state: &LoopState, sender: RunId, kind: AgentMessageKind) -> AgentMessage {
    AgentMessage {
        message_id: "activity-reset".into(),
        sender_run_id: sender.to_string(),
        recipient_run_id: state.task.run_id.to_string(),
        kind,
        content: "new input".into(),
        reply_to: None,
    }
}

/// Check the public checkpoint contract without exposing the tracker's clock.
fn elapsed_ms(state: &mut LoopState, tool_calls: u32) -> u64 {
    let mut events = state.shared.bus.subscribe();
    let decision = state.budget.publish(
        tool_calls,
        &BudgetContext {
            bus: &state.shared.bus,
            run_id: &state.task.run_id.to_string(),
            task_id: "activity-reset",
            settings: &state.task.config.budget,
        },
    );
    assert_eq!(decision, BudgetDecision::Continue);
    events
        .drain_pending_snapshot()
        .into_iter()
        .find_map(|event| match event.kind {
            EventKind::Orchestrator(OrchestratorEvent::TaskCheckpoint { elapsed_ms, .. }) => {
                Some(elapsed_ms)
            }
            _ => None,
        })
        .expect("checkpoint")
}

#[tokio::test(start_paused = true)]
async fn running_parent_messages_reset_on_consumption_not_arrival() {
    for kind in [
        AgentMessageKind::Send,
        AgentMessageKind::Reply,
        AgentMessageKind::Steering,
    ] {
        let (_cancel, _runtime, mut state) = child_fixture().await;
        state.context.push_user("already sent prefix");
        let prefix = state.context.messages.clone();
        tokio::time::advance(Duration::from_secs(10)).await;
        state
            .task
            .mailbox
            .try_push(message(&state, state.task.parent.unwrap(), kind))
            .unwrap();
        assert_eq!(elapsed_ms(&mut state, 50), 10_000);
        tokio::time::advance(Duration::from_secs(5)).await;
        state.inject_parent_messages();
        assert_eq!(elapsed_ms(&mut state, 100), 0);
        assert_eq!(&state.context.messages[..prefix.len()], prefix);
        tokio::time::advance(Duration::from_secs(7)).await;
        state.inject_parent_messages();
        assert_eq!(elapsed_ms(&mut state, 150), 7_000);
    }
}

#[tokio::test(start_paused = true)]
async fn interactive_parent_turns_get_fresh_windows_and_still_exclude_waiting() {
    let (_cancel, _runtime, mut state) = child_fixture().await;
    // The default has no elapsed-time cap; an explicit one keeps the waiting exclusion observable.
    state.task.config.budget.max_elapsed = ResourceLimit::Bounded(Duration::from_secs(7_200));
    let (_input, input_rx) = tokio::sync::mpsc::channel(1);
    state.channels.inbox_rx = input_rx.into();
    for checkpoint in [50, 100] {
        tokio::time::advance(Duration::from_secs(3_600)).await;
        let input = message(&state, state.task.parent.unwrap(), AgentMessageKind::Send);
        let mailbox = state.task.mailbox.clone();
        {
            let waiting = state.wait_for_input_boundary(true);
            tokio::pin!(waiting);
            assert!(poll!(&mut waiting).is_pending());
            tokio::time::advance(Duration::from_secs(8 * 3_600)).await;
            mailbox.try_push(input).unwrap();
            assert!(waiting.await);
        }
        assert_eq!(elapsed_ms(&mut state, checkpoint), 0);
    }
    tokio::time::advance(Duration::from_secs(7_200)).await;
    assert_eq!(state.publish_budget(), BudgetDecision::Continue);
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(matches!(
        state.publish_budget(),
        BudgetDecision::Exhausted(_)
    ));
}

#[tokio::test(start_paused = true)]
async fn non_parent_messages_and_tool_results_do_not_renew_activity() {
    let (_cancel, _runtime, mut state) = child_fixture().await;
    let descendant = RunId::new(999);
    for (index, sender) in [state.task.run_id, descendant, RunId::new(998)]
        .into_iter()
        .enumerate()
    {
        tokio::time::advance(Duration::from_secs(10)).await;
        state
            .task
            .mailbox
            .try_push(message(&state, sender, AgentMessageKind::Send))
            .unwrap();
        assert!(state.flush_aside());
        assert_eq!(
            elapsed_ms(&mut state, (index as u32 + 1) * 50),
            (index as u64 + 1) * 10_000
        );
    }
    state
        .context
        .push_tool_result("tool", tools::ToolResult::success("result"));
    assert_eq!(elapsed_ms(&mut state, 200), 30_000);
}

#[tokio::test(start_paused = true)]
async fn trusted_child_input_is_parent_equivalent_but_internal_and_root_input_are_not() {
    let (_cancel, _runtime, mut state) = child_fixture().await;
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(state.take_user_input((
        "internal".into(),
        false,
        None,
        0,
        crate::ModelPreferenceUpdate::Keep
    )));
    assert_eq!(elapsed_ms(&mut state, 50), 10_000);
    assert!(state.take_user_input((
        "human".into(),
        true,
        None,
        0,
        crate::ModelPreferenceUpdate::Keep
    )));
    assert_eq!(elapsed_ms(&mut state, 100), 0);
    state.task.parent = None;
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(state.take_user_input((
        "root human".into(),
        true,
        None,
        0,
        crate::ModelPreferenceUpdate::Keep
    )));
    assert_eq!(elapsed_ms(&mut state, 150), 10_000);
}

#[tokio::test(start_paused = true)]
async fn message_receipts_renew_only_when_presented_not_when_snapshotted_or_dropped() {
    for (tool, explicit) in [("inbox", false), ("wait", false), ("wait", true)] {
        for kind in [
            AgentMessageKind::Send,
            AgentMessageKind::Reply,
            AgentMessageKind::Steering,
        ] {
            let (_cancel, runtime, mut state) = child_fixture().await;
            let parent = state.task.parent.unwrap();
            let caller = state.task.run_id;
            tokio::time::advance(Duration::from_secs(10)).await;
            let reply_to = (kind == AgentMessageKind::Reply).then(|| {
                runtime
                    .send_agent_message(caller, parent, AgentMessageKind::Send, "scope?", None)
                    .unwrap()
            });
            assert_eq!(elapsed_ms(&mut state, 50), 10_000);
            runtime
                .send_agent_message(parent, caller, kind, "scope", reply_to)
                .unwrap();
            let input = if explicit {
                json!({"run_ids": [parent.to_string()]})
            } else {
                json!({})
            };
            tokio::time::advance(Duration::from_secs(5)).await;
            let dropped = crate::meta::dispatch(&mut state, tool, input.clone()).await;
            assert!(!dropped.result.is_error, "{}", dropped.result.content);
            assert!(dropped.result.content.contains("scope"));
            assert_eq!(elapsed_ms(&mut state, 100), 15_000);
            drop(dropped);

            tokio::time::advance(Duration::from_secs(7)).await;
            let shown = crate::meta::dispatch(&mut state, tool, input).await;
            assert!(!shown.result.is_error, "{}", shown.result.content);
            assert!(shown.result.content.contains("scope"));
            assert_eq!(elapsed_ms(&mut state, 150), 22_000);
            state.context.push_tool_result("receive", shown.result);
            shown.observations.presented(&mut state);
            assert_eq!(elapsed_ms(&mut state, 200), 0);
            assert!(state.task.mailbox.is_empty());
            tokio::time::advance(Duration::from_secs(3)).await;
            state.inject_parent_messages();
            assert_eq!(elapsed_ms(&mut state, 250), 3_000);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn bounded_pages_of_grandchild_messages_do_not_renew_or_consume_the_omitted_parent() {
    for tool in ["inbox", "wait"] {
        let (_cancel, runtime, mut state) = child_fixture().await;
        let parent = state.task.parent.unwrap();
        let caller = state.task.run_id;
        let grandchild = runtime
            .delegate_background_as_child(
                caller,
                Role::Explorer,
                "grandchild",
                RunConfig::default(),
            )
            .unwrap();
        for _ in 0..8 {
            runtime
                .send_agent_message(grandchild, caller, AgentMessageKind::Send, "finding", None)
                .unwrap();
        }
        runtime
            .send_agent_message(parent, caller, AgentMessageKind::Send, "new scope", None)
            .unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        let page = crate::meta::dispatch(&mut state, tool, json!({})).await;
        assert!(!page.result.is_error, "{}", page.result.content);
        assert!(!page.result.content.contains("new scope"));
        state.context.push_tool_result("grandchildren", page.result);
        page.observations.presented(&mut state);
        assert_eq!(elapsed_ms(&mut state, 50), 10_000);
        assert_eq!(state.task.mailbox.recovery_messages().len(), 1);

        tokio::time::advance(Duration::from_secs(5)).await;
        let page = crate::meta::dispatch(&mut state, tool, json!({})).await;
        assert!(!page.result.is_error, "{}", page.result.content);
        assert!(page.result.content.contains("new scope"));
        assert_eq!(elapsed_ms(&mut state, 100), 15_000);
        state.context.push_tool_result("parent", page.result);
        page.observations.presented(&mut state);
        assert_eq!(elapsed_ms(&mut state, 150), 0);
        assert!(state.task.mailbox.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn parent_answers_reset_once_on_injection_not_when_stored() {
    let (_cancel, runtime, mut state) = child_fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("questions.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let runtime = runtime.with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    let question = runtime
        .request_user_question(state.task.run_id, "scope?".into(), vec![], false)
        .unwrap();
    tokio::time::advance(Duration::from_secs(10)).await;
    runtime
        .answer_subagent_question(state.task.parent.unwrap(), &question.id, "narrow scope")
        .await
        .unwrap();
    assert_eq!(elapsed_ms(&mut state, 50), 10_000);
    assert!(state.flush_user_answers().unwrap());
    assert_eq!(elapsed_ms(&mut state, 100), 0);
    tokio::time::advance(Duration::from_secs(7)).await;
    assert!(!state.flush_user_answers().unwrap());
    assert_eq!(elapsed_ms(&mut state, 150), 7_000);
}

/// The budgets a started root and its child resolve to at registration.
async fn started_root_and_child_budgets(
    config: Option<&config::Config>,
) -> (BudgetSettings, BudgetSettings) {
    let bus = Arc::new(EventBus::new(128));
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let mut runtime = crate::AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        Arc::new(StartedModel(started)),
    );
    if let Some(config) = config {
        runtime = runtime.with_model_resolution_and_catalog_cache(
            config,
            None,
            None,
            Arc::new(providers::CodexCatalogCache::new()),
        );
    }
    let root = runtime.delegate_background(Role::Orchestrator, "root".into(), RunConfig::default());
    starts.recv().await.unwrap();
    let child = runtime
        .delegate_background_as_child(root, Role::Worker, "child", RunConfig::default())
        .unwrap();
    starts.recv().await.unwrap();
    let budget = |id: RunId| {
        runtime
            .shared
            .runs
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .config
            .budget
            .clone()
    };
    (budget(root), budget(child))
}

#[tokio::test]
async fn configured_runtime_defaults_leave_root_and_child_without_an_elapsed_cap() {
    let (root, child) = started_root_and_child_budgets(Some(&config::Config::default())).await;
    for budget in [root, child] {
        assert_eq!(budget.max_elapsed, ResourceLimit::Unlimited);
        assert_eq!(budget.max_tool_calls, ResourceLimit::Bounded(1000));
    }
}

#[tokio::test]
async fn configured_elapsed_cap_applies_to_root_and_child() {
    let mut config = config::Config::default();
    config.budget.max_elapsed_secs = Some(600);
    let (root, child) = started_root_and_child_budgets(Some(&config)).await;
    for budget in [root, child] {
        assert_eq!(
            budget.max_elapsed,
            ResourceLimit::Bounded(Duration::from_secs(600))
        );
    }
}

#[tokio::test]
async fn runtime_without_configuration_leaves_root_and_child_without_an_elapsed_cap() {
    let (root, child) = started_root_and_child_budgets(None).await;
    for budget in [root, child] {
        assert_eq!(budget.max_elapsed, ResourceLimit::Unlimited);
    }
}
