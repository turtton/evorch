use super::*;
use crate::AgentRuntime;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{mpsc, oneshot};

#[derive(Default)]
struct BlockedModel {
    // Spawn admission is the synchronous seam between two delegate spawns of a wave.
    interrupt_after_first_child: Mutex<Option<(watch::Sender<RunInterrupt>, RunInterrupt)>>,
    spawns: AtomicUsize,
    completion_started: Mutex<Option<oneshot::Sender<()>>>,
    child_output: Mutex<Option<(oneshot::Receiver<()>, String)>>,
}

impl BlockedModel {
    fn interrupting(sender: watch::Sender<RunInterrupt>, interrupt: RunInterrupt) -> Self {
        Self {
            interrupt_after_first_child: Mutex::new(Some((sender, interrupt))),
            ..Self::default()
        }
    }
}

#[async_trait::async_trait]
impl AgentModel for BlockedModel {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        role: Role,
        _: &[providers::Message],
        _: &[ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        if role == Role::Worker {
            let output = self.child_output.lock().unwrap().take();
            if let Some((release, text)) = output {
                release.await.expect("release child completion");
                return Ok(crate::escalation_review::support::text_response(
                    &text,
                    providers::FinishReason::Stop,
                ));
            }
        }
        if let Some(started) = self
            .completion_started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = started.send(());
        }
        std::future::pending().await
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "blocked".into()
    }

    fn requires_admission(&self) -> bool {
        // The fixture parent is the first spawn; the first delegated child is the second.
        if self.spawns.fetch_add(1, Ordering::SeqCst) == 1
            && let Some((sender, interrupt)) = self
                .interrupt_after_first_child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        {
            sender.send_replace(interrupt);
        }
        false
    }
}

pub(crate) async fn started_fixture(
    cancel_rx: watch::Receiver<RunInterrupt>,
) -> (AgentRuntime, LoopState) {
    started_fixture_with_child(cancel_rx, None).await
}

pub(super) async fn started_fixture_with_child(
    cancel_rx: watch::Receiver<RunInterrupt>,
    child_output: Option<(oneshot::Receiver<()>, String)>,
) -> (AgentRuntime, LoopState) {
    let (started, startup) = oneshot::channel();
    let fixture = fixture_with_model(
        cancel_rx,
        BlockedModel {
            completion_started: Mutex::new(Some(started)),
            child_output: Mutex::new(child_output),
            ..Default::default()
        },
    );
    // The live parent shares the test state's run ID. Its initial checkpoint
    // must finish before a caller attaches a store for the test state.
    startup
        .await
        .expect("fixture parent entered model completion");
    fixture
}

pub(super) fn fixture(cancel_rx: watch::Receiver<RunInterrupt>) -> (AgentRuntime, LoopState) {
    fixture_with_model(cancel_rx, BlockedModel::default())
}

fn fixture_with_model(
    cancel_rx: watch::Receiver<RunInterrupt>,
    model: BlockedModel,
) -> (AgentRuntime, LoopState) {
    let bus = Arc::new(EventBus::new(128));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        Arc::new(model),
    );
    fixture_for_runtime(cancel_rx, runtime)
}

/// The parent fixture on a runtime that has a durable run store, as question tools need.
pub(super) fn store_fixture(
    cancel_rx: watch::Receiver<RunInterrupt>,
    store: crate::RunStore,
) -> (AgentRuntime, LoopState) {
    let bus = Arc::new(EventBus::new(128));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        Arc::new(BlockedModel::default()),
    )
    .with_run_store(store);
    fixture_for_runtime(cancel_rx, runtime)
}

fn fixture_for_runtime(
    cancel_rx: watch::Receiver<RunInterrupt>,
    runtime: AgentRuntime,
) -> (AgentRuntime, LoopState) {
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    let mailbox = Arc::new(RunMailbox::new());
    let state = LoopState {
        intent_activity_failed: Default::default(),
        persistence_failure: None,
        recorded_restart_checkpoint: Default::default(),
        clean_retired: false,
        input_selection_transition: None,
        recovery_waits: Vec::new(),
        delegate_wait_calls: Vec::new(),
        video: Default::default(),
        foreground_completions: Vec::new(),
        last_provider_input: None,
        initial_provider_reservation: None,
        provider_request_started: false,
        cache_observation: providers::cache_observation::AgentCacheObservation::new("run", "boot"),
        cache_candidate: None,
        sdk_boundary: Default::default(),
        consumed_intent_inputs: Vec::new(),
        input_adoptions: Vec::new(),
        wake_adoption: None,
        idle_settled: None,
        lane_failure_episode: "test-execution".into(),
        lane_failure: None,
        meta_call_id: None,
        thread_id: None,
        file_touch: None,
        turn: providers::RequestTurnContext::unattributed(false),
        boundary_pending: false,
        continuity: Default::default(),
        mcp_lease: None,
        mcp_cancellation: None,
        inherited_mcp_snapshot: None,
        tool_descriptions: None,
        image_targets: Default::default(),
        task: RunTask {
            startup_failure: None,
            recovery_model: None,
            publication: runtime.execution_snapshot(parent).unwrap().publication(),
            ancestry: Default::default(),
            turn: providers::RequestTurnContext::unattributed(false),
            run_id: parent,
            role: Role::Orchestrator,
            prompt: "parent".into(),
            start: RunStart::WithInput,
            config: RunConfig::default(),
            parent: None,
            mailbox: mailbox.clone(),
            handoff: None,
            restored: None,
            initial_prompt_id: None,
        },
        shared: loop_shared(&Arc::downgrade(&runtime.shared), None).expect("runtime"),
        channels: LoopChannels {
            phase_tx: watch::channel(AgentRunPhase::Pending).0,
            message_count_tx: watch::channel(0).0,
            inbox_rx: mpsc::channel(1).1.into(),
            user_inbox: Arc::new(crate::runtime::user_inbox::UserInbox::default()),
            cancel_rx,
            mailbox_version_rx: mailbox.subscribe_version(),
            compact_rx: watch::channel(0).1,
            model_preference_rx: watch::channel(None).1,
            compaction_busy: Arc::new(AtomicBool::new(false)),
            result_tx: watch::channel(None).0,
        },
        run_state: RunState::new(),
        context: AgentContext::new(parent, Role::Orchestrator),
        image_model: Arc::clone(&runtime.shared.model),
        policy: runtime.execution_policy(Role::Orchestrator),
        tool_specs: Vec::new(),
        rules_session: None,
        compaction: CompactionLoopState::default(),
        last_usage: None,
        answered_questions: Default::default(),
        resumed: false,
        completed_turn_end: None,
        wake: Default::default(),
        sdk_finished: None,
        sdk_wake: Default::default(),
        sdk_safe_stop: None,
        sdk_batch_return_unknown: None,
        sdk_unattended_boundary: false,
        sdk_user_origin: false,
        unactivated_batch: None,
        first_sdk_ends: Default::default(),
        pending_user_messages: Vec::new(),
        host_input_ledger: Default::default(),
        initial_prompt_pending: None,
        goal_wake_pending: false,
        plan_notice: Default::default(),
        plan_reminder: Default::default(),
        boundary_context_deferred: false,
        sdk_unsent_basis: false,
        cloud_interruptions: None,
        cloud_routed: false,
        previous_end_cause: None,
        unsent_first_pending: false,
        release_next: false,
        model_switches: 0,
        last_switch_failure: None,
        current_activity: std::sync::Mutex::new(event_bus::RunActivity::Idle),
        pending_escalation: None,
        escalation_detector: EscalationDetector::default(),
        budget: crate::budget_tracker::BudgetCounters::default(),
        identical_calls: identical_calls::IdenticalCalls::default(),
        run_js_unconfirmed: Arc::default(),
        unobserved_job_reminders: 0,
        shell_result_batch_open: false,
        presented_shell_results: Default::default(),
        pending_shell_acks: Default::default(),
        total_job_reminders: 0,
        reminded_jobs: std::collections::BTreeSet::new(),
        reported_questions: std::collections::HashSet::new(),
        last_tool: None,
        retracted_delegates: retracted_delegates::RetractedDelegates::default(),
        durable_task: None,
        pending_terminal: None,
        terminal_dispatch: None,
        scratch: None,
        allowed_directories: None,
        thread_read_dirs: Vec::new(),
        attachment_directories: Vec::new(),
        worker_base: None,
        delegated_thread_dirs: Default::default(),
        told_directories: Default::default(),
        allowed_instructions: Default::default(),
        project_rule_injections: Default::default(),
        allowed_skill_origins: Default::default(),
        restart_place: None,
    };
    (runtime, state)
}

#[tokio::test]
async fn cancellation_between_delegate_spawns_drains_first_child() {
    // Given: spawn admission cancels after the first child spawn, before the second check.
    let (cancel, cancel_rx) = watch::channel(RunInterrupt::None);
    let (runtime, mut state) = fixture_with_model(
        cancel_rx,
        BlockedModel::interrupting(cancel, RunInterrupt::Cancel),
    );
    state
        .transition(AgentRunPhase::Running, None)
        .expect("running");
    // When: execute a two-delegate wave without yielding between the spawns.
    assert!(
        !state
            .execute_tools(
                vec![
                    (
                        "first".into(),
                        "delegate".into(),
                        serde_json::json!({"target": {"role": "worker"},"prompt":"first"})
                    ),
                    (
                        "second".into(),
                        "delegate".into(),
                        serde_json::json!({"target": {"role": "worker"},"prompt":"second"})
                    ),
                ],
                &crate::AgentInvocationContext::default(),
                &BlockedModel::default()
            )
            .await
    );
    // Then: returning from the wave already implies child termination, not merely cancellation requested.
    let agents = runtime.list_agents();
    assert_eq!(agents.len(), 2);
    assert_eq!(agents[1].phase, AgentRunPhase::Error);
    runtime
        .cancel(state.caller_run_id())
        .expect("stop fixture parent");
    runtime
        .wait(state.caller_run_id())
        .await
        .expect("parent stopped");
}

#[tokio::test]
async fn rejected_waiting_transition_drains_all_spawned_children() {
    // Given: a Pending LoopState rejects Waiting; real children use the existing spawn path.
    let (_cancel, cancel_rx) = watch::channel(RunInterrupt::None);
    let (runtime, mut state) = fixture(cancel_rx);
    let first = crate::meta::spawn_delegate(
        &mut state,
        &runtime,
        serde_json::json!({"target": {"role": "worker"},"prompt":"first"}),
    );
    let second = crate::meta::spawn_delegate(
        &mut state,
        &runtime,
        serde_json::json!({"target": {"role": "worker"},"prompt":"second"}),
    );
    assert!(first.is_ok() && second.is_ok());
    // When: the parent cannot enter Waiting, with a pre-existing per-call rejection interleaved.
    let results = crate::meta::wait_delegates(
        &mut state,
        &runtime,
        vec![
            first,
            Err(crate::meta::DispatchResult {
                observations: Default::default(),
                result: tools::ToolResult::error("invalid child"),
                live_content: None,
                terminal: crate::meta::Terminal::Continue,
            }),
            second,
        ],
    )
    .await;
    // Then: both children are terminal on return and the original error order is retained.
    assert_eq!(
        results
            .iter()
            .map(|result| (result.result.content.as_str(), result.result.is_error))
            .collect::<Vec<_>>(),
        [
            ("parent run could not enter Waiting", true),
            ("invalid child", true),
            ("parent run could not enter Waiting", true),
        ]
    );
    let agents = runtime.list_agents();
    assert_eq!(agents.len(), 3);
    assert!(
        agents[1..]
            .iter()
            .all(|child| child.phase == AgentRunPhase::Error),
        "children must be drained before returning: {agents:?}"
    );
    runtime
        .cancel(state.caller_run_id())
        .expect("stop fixture parent");
    runtime
        .wait(state.caller_run_id())
        .await
        .expect("parent stopped");
}

#[tokio::test]
async fn stop_between_delegate_spawns_preserves_first_child_and_defers_terminal_publication() {
    let (interrupt, interrupt_rx) = watch::channel(RunInterrupt::None);
    let (runtime, mut state) = fixture_with_model(
        interrupt_rx,
        BlockedModel::interrupting(interrupt, RunInterrupt::Stop),
    );
    state.transition(AgentRunPhase::Running, None).unwrap();
    assert!(
        !state
            .execute_tools(
                vec![
                    (
                        "first".into(),
                        "delegate".into(),
                        serde_json::json!({"target": {"role": "worker"},"prompt":"first"})
                    ),
                    (
                        "second".into(),
                        "delegate".into(),
                        serde_json::json!({"target": {"role": "worker"},"prompt":"second"})
                    ),
                ],
                &crate::AgentInvocationContext::default(),
                &BlockedModel::default()
            )
            .await
    );
    let agents = runtime.list_agents();
    assert_eq!(agents.len(), 2);
    assert!(matches!(
        agents[1].phase,
        AgentRunPhase::Pending | AgentRunPhase::Running
    ));
    assert_eq!(state.run_state.phase(), AgentRunPhase::Stopped);
    assert_eq!(*state.channels.phase_tx.borrow(), AgentRunPhase::Running);
    assert_eq!(*state.channels.result_tx.borrow(), None);
    assert!(
        matches!(state.pending_terminal.as_ref(), Some((_, LifecycleEvent::AgentRunStateChanged {
        to: AgentRunPhase::Stopped, reason: Some(reason), ..
    })) if reason == "stopped")
    );
    // The test LoopState is independent of the fixture runtime's real parent loop.
    for run in agents {
        runtime.cancel(run.run_id).unwrap();
        runtime.wait(run.run_id).await.unwrap();
    }
}

#[tokio::test]
async fn stopped_wait_keeps_awaited_child_and_preserves_wait_error_contract() {
    let (interrupt, interrupt_rx) = watch::channel(RunInterrupt::None);
    let (runtime, mut state) = fixture(interrupt_rx);
    state.transition(AgentRunPhase::Running, None).unwrap();
    let child = crate::meta::spawn_delegate(
        &mut state,
        &runtime,
        serde_json::json!({"target": {"role": "worker"},"prompt":"child"}),
    )
    .ok()
    .unwrap();
    interrupt.send_replace(RunInterrupt::Stop);
    let results = crate::meta::wait_delegates(&mut state, &runtime, vec![Ok(child)]).await;
    assert_eq!(results.len(), 1);
    assert!(results[0].result.is_error);
    assert_eq!(results[0].result.content, "wait cancelled");
    assert!(matches!(
        runtime.inspect_agent(child).unwrap().phase,
        AgentRunPhase::Pending | AgentRunPhase::Running
    ));
    for run in [child, state.caller_run_id()] {
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();
    }
}

#[tokio::test]
async fn goal_resume_after_paused_boundary_survives_post_boundary_inbox_drain() {
    let (_, cancel_rx) = watch::channel(RunInterrupt::None);
    let (runtime, mut state) = fixture(cancel_rx);
    state.turn = crate::request_turn::initial(Default::default(), true, true, false, None);
    let human_turn = state.turn.clone();
    let root = state.task.run_id;
    runtime.bind_thread_root("resume-race", root).unwrap();
    let goal = runtime
        .create_thread_goal("resume-race", root, "Work".into(), vec!["Evidence".into()])
        .unwrap();
    runtime
        .set_goal_checks_paused("resume-race", &goal.goal_id, true)
        .unwrap();
    state.transition(AgentRunPhase::Running, None).unwrap();
    // Precisely interleave Resume between boundary=false and the post-boundary
    // flush used by both natural Stop and explicit finish, without a timed race.
    assert!(!state.thread_goal_boundary().await);
    runtime
        .set_goal_checks_paused("resume-race", &goal.goal_id, false)
        .unwrap();
    state.queue_user_message((
        crate::thread_goals::CHECKS_WAKE.into(),
        false,
        None,
        0,
        crate::ModelPreferenceUpdate::Keep,
    ));
    assert!(!state.flush_aside());
    assert!(state.goal_wake_pending);
    assert_eq!(state.turn, human_turn, "a wake alone is not input");
    assert!(
        state.wait_for_input().await,
        "the root must check before parking"
    );
    assert_eq!(
        runtime.thread_goal("resume-race").unwrap().phase,
        event_bus::ThreadGoalPhase::Checking
    );
    assert!(!state.goal_wake_pending);
    assert_ne!(state.turn.prompt_id, human_turn.prompt_id);
    assert_eq!(state.turn.origin, None);
    assert_eq!(
        (state.turn.prompt_index, state.turn.turn_index),
        (None, None)
    );
    runtime.cancel(root).unwrap();
    runtime.wait(root).await.unwrap();
}

#[tokio::test]
async fn partial_delegate_wave_records_its_wait_then_the_skipped_tail_in_call_order() {
    use crate::quiesce::{
        DurableWait, DurableWaitMode, LifecycleInterrupt, WaitContinuation, WaitKind, WaitPayload,
    };
    use providers::{ContentBlock, Message};
    let (_cancel, cancel_rx) = watch::channel(RunInterrupt::None);
    let (runtime, mut state) = fixture(cancel_rx);
    let run = state.caller_run_id();
    let child =
        runtime.delegate_background(Role::Worker, "original child".into(), RunConfig::default());
    let call = |id: &str, name: &str, input| ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    };
    state.context.messages.push(Message {
        role: providers::Role::Assistant,
        content: vec![
            call(
                "first",
                "delegate",
                serde_json::json!({"target":{"role":"worker"},"prompt":"first"}),
            ),
            call(
                "skipped",
                "delegate",
                serde_json::json!({"target":{"role":"worker"},"prompt":"second"}),
            ),
        ],
    });
    state
        .delegate_wait_calls
        .push(crate::quiesce::DelegateWaitCall {
            tool_call_id: "first".into(),
            child,
        });
    // No complete ACK is possible while the original wait is unresolved.
    assert!(
        crate::restore::waiting::validate_wait_messages(run, &state.context.messages, &[]).is_err()
    );
    let (finished, finish) = oneshot::channel();
    let outcome = tokio::spawn(async move {
        let dispatch = finish.await.unwrap();
        state.finish_delegate_wave(
            [("first".into(), dispatch)],
            [("skipped".into(), LifecycleInterrupt::Restart)],
        );
        state
    });
    finished
        .send(crate::meta::DispatchResult {
            result: tools::ToolResult::success("Done"),
            observations: Default::default(),
            live_content: None,
            terminal: crate::meta::Terminal::Continue,
        })
        .ok()
        .unwrap();
    let state = outcome.await.unwrap();
    let messages = &state.context.messages;
    crate::restore::waiting::validate_wait_messages(run, messages, &[]).unwrap();
    let ids = messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(ids, ["first", "skipped"]);
    assert!(state.delegate_wait_calls.is_empty());
    // The restorer validates earlier results even when saving a later wait.
    let mut next = messages.clone();
    let input = serde_json::json!({"run_ids":[child.to_string()], "mode":"all"});
    next.push(Message {
        role: providers::Role::Assistant,
        content: vec![call("later-wait", "wait", input.clone())],
    });
    let wait = DurableWait {
        requester: run,
        targets: vec![child],
        mode: DurableWaitMode::All,
        tool_call_id: "later-wait".into(),
        completions: vec![],
        questions: vec![],
        answers: vec![],
        continuation: WaitContinuation {
            tool_name: "wait".into(),
            legacy_result: false,
            consume_mailbox: true,
            payload: Some(WaitPayload {
                position: 2,
                input,
                kind: WaitKind::Runs,
            }),
        },
    };
    crate::restore::waiting::validate_wait_messages(run, &next, &[wait]).unwrap();
    runtime.cancel(child).unwrap();
    runtime.cancel(run).unwrap();
    runtime.wait(child).await.unwrap();
    runtime.wait(run).await.unwrap();
}
