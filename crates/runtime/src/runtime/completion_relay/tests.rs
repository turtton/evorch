use super::*;
#[path = "terminal_tail_tests.rs"]
mod terminal_tail;

#[test]
fn release_reason_kind_is_a_fixed_diagnostic_category() {
    assert_eq!(release_reason_kind(None), "none");
    assert_eq!(
        release_reason_kind(Some(event_bus::CANCELLED_REASON)),
        "cancelled"
    );
    assert_eq!(
        release_reason_kind(Some(
            "the credential check refused the session: the sign-in is not a plan login"
        )),
        "auth_refusal"
    );
    assert_eq!(
        release_reason_kind(Some("panicked: secret diagnostic")),
        "panicked"
    );
    assert_eq!(release_reason_kind(Some("secret diagnostic")), "other");
}

struct PendingModel;

#[async_trait::async_trait]
impl AgentModel for PendingModel {
    async fn complete(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        std::future::pending().await
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "pending".into()
    }
}

#[tokio::test]
async fn terminal_replay_relays_once_without_final_output() {
    // Given: registered runs that have not produced any output.
    let bus = Arc::new(EventBus::new(128));
    let executor = Arc::new(ToolExecutor::with_standard_tools(
        Arc::clone(&bus),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    ));
    let runtime = AgentRuntime::new(bus, executor, Arc::new(PendingModel));
    let parent = runtime.delegate_background(
        Role::Orchestrator,
        "private parent".into(),
        RunConfig::default(),
    );
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "private child", RunConfig::default())
        .unwrap();
    let terminal = LifecycleEvent::AgentRunStateChanged {
        run_id: child.to_string(),
        from: AgentRunPhase::Running,
        to: AgentRunPhase::Done,
        reason: None,
        waiting: None,
    };
    // When: the terminal publication is replayed.
    runtime.publish_terminal(child, terminal.clone());
    runtime.publish_terminal(child, terminal);
    // Then: one metadata-only message survives both publications.
    let messages = runtime.take_inbox(parent).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].content, "completed without final output");
    assert_eq!(messages[0].sender_run_id, child.to_string());
    assert_eq!(messages[0].recipient_run_id, parent.to_string());
    assert_eq!(messages[0].kind, AgentMessageKind::Send);
    assert_eq!(messages[0].reply_to, None);
}

fn fixture() -> AgentRuntime {
    let bus = Arc::new(EventBus::new(128));
    let executor = Arc::new(ToolExecutor::with_standard_tools(
        Arc::clone(&bus),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    ));
    AgentRuntime::new(bus, executor, Arc::new(PendingModel))
}

fn publish(runtime: &AgentRuntime, run_id: RunId, to: AgentRunPhase) {
    runtime.publish_terminal(
        run_id,
        LifecycleEvent::AgentRunStateChanged {
            run_id: run_id.to_string(),
            from: AgentRunPhase::Running,
            to,
            reason: Some("operator stopped".into()),
            waiting: None,
        },
    );
}

#[tokio::test]
async fn foreground_handoff_and_terminal_publication_either_order_relay_once() {
    for terminal_first in [false, true] {
        let runtime = fixture();
        let parent =
            runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
        let (child, lease) = runtime
            .delegate_awaited_child(parent, (Role::Worker, "child".into(), RunConfig::default()))
            .unwrap();
        let active = lease.active.as_ref().unwrap().clone();
        let mut events = runtime.shared.bus.subscribe();
        if terminal_first {
            publish(&runtime, child, AgentRunPhase::Done);
            assert!(runtime.run_mailbox(parent).unwrap().is_empty());
            drop(lease);
        } else {
            drop(lease);
            assert!(runtime.run_mailbox(parent).unwrap().is_empty());
            publish(&runtime, child, AgentRunPhase::Done);
        }
        runtime.release_foreground_completion(parent, child, &active);
        let queue = runtime.run_mailbox(parent).unwrap().recovery_messages();
        assert_eq!(queue.len(), 1);
        let snapshot = runtime.run_output(parent, child).unwrap();
        assert!(queue[0].matches_completion(&snapshot.completion_notice.unwrap()));
        let mut terminal = 0;
        let mut legacy = 0;
        let mut delivered = 0;
        for event in events.drain_pending_snapshot() {
            match event.kind {
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to: AgentRunPhase::Done,
                    ..
                }) if run_id == child.to_string() => terminal += 1,
                EventKind::Lifecycle(LifecycleEvent::BackgroundTaskCompleted { task_id })
                    if task_id == child.to_string() =>
                {
                    legacy += 1
                }
                EventKind::AgentMessage(AgentMessageEvent::Delivered { message, .. })
                    if message.sender_run_id == child.to_string() =>
                {
                    delivered += 1
                }
                _ => {}
            }
        }
        assert_eq!(
            (terminal, legacy, delivered),
            (1, usize::from(!terminal_first), 1)
        );
    }
}

#[tokio::test]
async fn goal_reviewer_keeps_its_own_relay_suppression() {
    let runtime = fixture();
    let parent = runtime.delegate_background(
        Role::Orchestrator,
        "goal parent".into(),
        RunConfig::default(),
    );
    let child = runtime.reserve_child_run_id(parent).unwrap();
    runtime.spawn_goal_reviewer(parent, child, "goal review".into(), RunConfig::default());
    publish(&runtime, child, AgentRunPhase::Done);
    assert!(runtime.run_mailbox(parent).unwrap().is_empty());
}

#[tokio::test]
async fn handoff_while_the_child_is_in_admission_is_not_lost_at_registration() {
    #[derive(Default)]
    struct GatedAdmission {
        reached: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl AgentModel for GatedAdmission {
        fn requires_admission(&self) -> bool {
            true
        }
        async fn admit(
            &self,
            _: &crate::AgentInvocationContext,
            role: Role,
        ) -> Result<(), RuntimeError> {
            if role == Role::Worker {
                self.reached.notify_one();
                self.release.notified().await;
            }
            Ok(())
        }
        async fn complete(
            &self,
            _: &crate::AgentInvocationContext,
            role: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, RuntimeError> {
            if role == Role::Orchestrator {
                return std::future::pending().await;
            }
            Ok(providers::ChatResponse {
                message: providers::Message {
                    role: providers::Role::Assistant,
                    content: vec![providers::ContentBlock::Text {
                        text: "admitted child result".into(),
                    }],
                },
                usage: Default::default(),
                usage_reported: true,
                finish_reason: providers::FinishReason::Stop,
            })
        }
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "admission".into()
        }
    }
    let model = Arc::new(GatedAdmission::default());
    let bus = Arc::new(EventBus::new(128));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus.clone())),
        model.clone(),
    );
    let mut events = bus.subscribe();
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    while !matches!(events.recv().await.unwrap().kind,
        EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to: AgentRunPhase::Running, .. }) if run_id == parent.to_string()
    ) {}
    let (child, completion) = runtime
        .delegate_awaited_child(parent, (Role::Worker, "child".into(), RunConfig::default()))
        .unwrap();
    model.reached.notified().await;
    assert!(runtime.inspect_agent(child).is_err());
    drop(completion);
    model.release.notify_one();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    let queue = runtime.run_mailbox(parent).unwrap().recovery_messages();
    let [delivered] = queue.as_slice() else {
        panic!("expected one completion after admission")
    };
    assert_eq!(delivered.message.content, "admitted child result");
}

#[tokio::test]
async fn recovered_terminal_delegate_handoff_reuses_any_existing_queued_receipt() {
    for location in [None, Some(false), Some(true)] {
        let runtime = fixture();
        let parent =
            runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
        let (child, old_call) = runtime
            .delegate_awaited_child(parent, (Role::Worker, "child".into(), RunConfig::default()))
            .unwrap();
        publish(&runtime, child, AgentRunPhase::Done);
        old_call.retire();
        let notice = {
            let mut runs = lock_runs(&runtime.shared.runs);
            let entry = runs.get_mut(&child).unwrap();
            entry.completion_relay = CompletionRelay::RecoveredTerminal;
            entry.completion_notice.clone()
        };
        let mailbox = runtime.run_mailbox(parent).unwrap();
        if let Some(held) = location {
            let message = AgentMessage {
                message_id: "restored".into(),
                sender_run_id: child.to_string(),
                recipient_run_id: parent.to_string(),
                kind: AgentMessageKind::Send,
                content: "restored body".into(),
                reply_to: None,
            };
            if held {
                runtime.hold_queued_message(
                    parent,
                    crate::mailbox::QueuedMessage::completion(message, notice.clone()),
                );
            } else {
                mailbox
                    .try_push_completion(message, notice.clone())
                    .unwrap();
            }
        }
        drop(runtime.bind_recovered_delegate(parent, child).unwrap());
        assert_eq!(mailbox.len() + runtime.held_message_count(), 1);
        assert!(runtime.bind_recovered_delegate(parent, child).is_none());
        runtime.observe_completion(&notice);
        assert!(mailbox.is_empty());
        assert_eq!(runtime.held_message_count(), 0);
    }
}

#[tokio::test]
async fn an_old_foreground_call_cannot_release_a_new_lease_for_the_same_run_id() {
    let runtime = fixture();
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    let (child, old) = runtime
        .delegate_awaited_child(
            parent,
            (Role::Worker, "old child".into(), RunConfig::default()),
        )
        .unwrap();
    publish(&runtime, child, AgentRunPhase::Done);
    let new = Arc::new(AtomicBool::new(true));
    {
        let mut runs = lock_runs(&runtime.shared.runs);
        let entry = runs.get_mut(&child).unwrap();
        entry.completion_notice = crate::mailbox::CompletionNotice::new(
            Some(parent),
            child,
            entry.completion_notice.generation + 1,
        );
        entry.completion_relay = CompletionRelay::Foreground(new.clone());
    }
    drop(old);
    assert!(runtime.run_mailbox(parent).unwrap().is_empty());
    assert!(new.load(Ordering::Acquire));
    drop(runtime.foreground_completion(parent, child, new));
    assert_eq!(runtime.run_mailbox(parent).unwrap().len(), 1);
}

#[tokio::test]
async fn between_turn_stop_suppresses_relay_on_either_side_of_foreground_handoff() {
    use crate::escalation_review::support::{ScriptedModel, text_response};
    for release_first in [false, true] {
        let bus = Arc::new(EventBus::new(128));
        let model = Arc::new(ScriptedModel::new([]));
        model
            .gate_key("PARENT", Arc::new(tokio::sync::Notify::new()))
            .await;
        model
            .add_keyed(
                "CHILD",
                [Ok(text_response("interim", providers::FinishReason::Stop))],
            )
            .await;
        let runtime =
            AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus.clone())), model);
        let parent =
            runtime.delegate_background(Role::Orchestrator, "PARENT".into(), RunConfig::default());
        let mut events = bus.subscribe();
        let (child, lease) = runtime
            .delegate_awaited_child(
                parent,
                (
                    Role::Worker,
                    "CHILD".into(),
                    RunConfig {
                        interactive: true,
                        keep_alive: true,
                        ..Default::default()
                    },
                ),
            )
            .unwrap();
        while !matches!(events.recv().await.unwrap().kind,
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to: AgentRunPhase::Waiting, waiting: Some(event_bus::WaitingCause::TurnCompleted), .. }) if run_id == child.to_string()
        ) {}
        let mut lease = Some(lease);
        if release_first {
            drop(lease.take());
        }
        crate::quiesce::StopDelivery::new(&runtime, child, StopScope::SelfOnly)
            .between_turns_only()
            .deliver()
            .unwrap();
        assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Stopped);
        drop(lease);
        assert!(runtime.run_mailbox(parent).unwrap().is_empty());
    }
}

#[tokio::test]
async fn background_completion_survives_full_parent_mailbox() {
    let runtime = fixture();
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    for index in 0..crate::mailbox::MAILBOX_CAPACITY {
        runtime
            .send_agent_message(
                child,
                parent,
                AgentMessageKind::Send,
                index.to_string(),
                None,
            )
            .unwrap();
    }
    let mailbox = runtime.run_mailbox(parent).unwrap();
    let version = mailbox.subscribe_version();
    let before = *version.borrow();
    publish(&runtime, child, AgentRunPhase::Done);
    assert_ne!(
        *version.borrow(),
        before,
        "terminal relay dropped the completion"
    );
    assert_eq!(mailbox.len(), crate::mailbox::MAILBOX_CAPACITY + 1);
    assert!(
        runtime
            .send_agent_message(
                child,
                parent,
                AgentMessageKind::Send,
                "no ordinary slot",
                None
            )
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completion_accepted_after_final_flush_survives_mailbox_close() {
    use crate::escalation_review::support::{ScriptedModel, text_response};
    use providers::FinishReason;
    use tokio::sync::Notify;

    let bus = Arc::new(EventBus::new(128));
    let model = Arc::new(ScriptedModel::new([]));
    let parent_gate = Arc::new(Notify::new());
    model.gate_key("CLOSE-PARENT", parent_gate.clone()).await;
    model.gate_key("CLOSE-CHILD", Arc::new(Notify::new())).await;
    model
        .add_keyed(
            "CLOSE-PARENT",
            [Ok(text_response("finish", FinishReason::Stop))],
        )
        .await;
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone());
    let parent = runtime.delegate_background(
        Role::Orchestrator,
        "CLOSE-PARENT".into(),
        RunConfig::default(),
    );
    model.wait_for_request(0).await;
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "CLOSE-CHILD", RunConfig::default())
        .unwrap();
    model.wait_for_request(1).await;
    let (entered, closing) = tokio::sync::oneshot::channel();
    let release = Arc::new(std::sync::Barrier::new(2));
    let gate = release.clone();
    runtime.on_execution(
        cancellation::HookPoint::QuestionMailboxClosing,
        &runtime.execution_snapshot(parent).unwrap(),
        move || {
            entered.send(()).unwrap();
            gate.wait();
        },
    );
    parent_gate.notify_one();
    closing.await.unwrap();
    publish(&runtime, child, AgentRunPhase::Done);
    let queued = runtime.run_mailbox(parent).unwrap().len();
    release.wait();
    assert_eq!(
        queued, 1,
        "terminal publication reached the old live mailbox"
    );
    assert_eq!(runtime.wait(parent).await.unwrap(), AgentRunPhase::Done);
    assert_eq!(
        runtime.held_message_count(),
        1,
        "completion was stranded in the closed mailbox"
    );
}

#[tokio::test]
async fn restored_generation_relays_once_despite_old_output_ack() {
    use crate::escalation_review::support::{ScriptedModel, text_response};
    use providers::FinishReason;
    use tokio::sync::Notify;

    let directory = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: directory.path().join("completion.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(128));
    let model = Arc::new(ScriptedModel::new([]));
    model.gate_key("PARENT", Arc::new(Notify::new())).await;
    let gate = Arc::new(Notify::new());
    model.gate_key("CHILD", gate.clone()).await;
    model
        .add_keyed(
            "CHILD",
            (0..2).map(|_| Ok(text_response("same result", FinishReason::Stop))),
        )
        .await;
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    let parent =
        runtime.delegate_background(Role::Orchestrator, "PARENT".into(), RunConfig::default());
    model.wait_for_request(0).await;
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "CHILD", RunConfig::default())
        .unwrap();
    model.wait_for_request(1).await;
    gate.notify_one();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    let old = runtime
        .run_output(parent, child)
        .unwrap()
        .completion_notice
        .unwrap();
    assert!(!old.observed());
    publish(&runtime, child, AgentRunPhase::Done);
    assert_eq!(runtime.run_mailbox(parent).unwrap().len(), 1);

    runtime
        .send_agent_message(parent, child, AgentMessageKind::Send, "again", None)
        .unwrap();
    model.wait_for_request(2).await;
    // An output snapshot can be presented after same-ID registration replaced
    // its entry. Its ACK must retire only its original generation's queue item.
    runtime.observe_completion(&old);
    assert!(old.observed());
    assert!(runtime.take_inbox(parent).unwrap().is_empty());
    gate.notify_one();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    let new = runtime
        .run_output(parent, child)
        .unwrap()
        .completion_notice
        .unwrap();
    assert_ne!(new.generation, old.generation);
    assert!(!new.observed());
    runtime.observe_completion(&old);
    publish(&runtime, child, AgentRunPhase::Done);
    let messages = runtime.take_inbox(parent).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].content, "same result");
    assert!(new.observed());
    assert!(runtime.take_inbox(parent).unwrap().is_empty());
    runtime.cancel(parent).unwrap();
    runtime.wait(parent).await.unwrap();
}

#[tokio::test]
async fn stopped_child_publishes_terminal_output_and_relays_once_without_legacy_events() {
    let runtime = fixture();
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    let mut events = runtime.shared.bus.subscribe();

    publish(&runtime, child, AgentRunPhase::Stopped);
    publish(&runtime, child, AgentRunPhase::Stopped);
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Stopped);
    let output = serde_json::to_value(runtime.run_output(parent, child).unwrap()).unwrap();
    assert_eq!(output["phase"], "Stopped");
    assert_eq!(output["status"], "stopped");
    assert!(output["output"].is_null());
    assert_eq!(output["reason"], "operator stopped");
    assert!(matches!(
        runtime.send_message(child, "not a restore".into()),
        Err(RuntimeError::RunTerminated { .. })
    ));
    let messages = runtime.take_inbox(parent).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].content, "stopped");

    // A marker bounds the synchronous publication without polling or yielding to runs.
    runtime.shared.bus.emit(Event::new(LifecycleEvent::Started {
        session_id: "marker".into(),
    }));
    let mut terminals = 0;
    let mut deliveries = 0;
    loop {
        match events.recv().await.unwrap().kind {
            EventKind::Lifecycle(LifecycleEvent::Started { session_id })
                if session_id == "marker" =>
            {
                break;
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { to, .. }) => {
                assert_eq!(to, AgentRunPhase::Stopped);
                terminals += 1;
            }
            EventKind::AgentMessage(AgentMessageEvent::Delivered { .. }) => deliveries += 1,
            EventKind::Lifecycle(
                LifecycleEvent::BackgroundTaskCancelled { .. }
                | LifecycleEvent::BackgroundTaskCompleted { .. },
            ) => panic!("stopping must not emit a legacy terminal event"),
            _ => {}
        }
    }
    assert_eq!(terminals, 2);
    assert_eq!(deliveries, 1);
}

#[tokio::test]
async fn terminal_parents_hold_child_completion_without_mailbox_input() {
    for phase in [
        AgentRunPhase::Stopped,
        AgentRunPhase::Done,
        AgentRunPhase::Error,
    ] {
        let runtime = fixture();
        let parent =
            runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
        let child = runtime
            .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
            .unwrap();
        publish(&runtime, parent, phase);
        let version = runtime.run_mailbox(parent).unwrap().subscribe_version();
        publish(&runtime, child, AgentRunPhase::Stopped);
        assert!(!version.has_changed().unwrap());
        assert!(runtime.take_inbox(parent).unwrap().is_empty());
        assert_eq!(runtime.inspect_agent(parent).unwrap().phase, phase);
        assert_eq!(
            runtime.shared.held_messages.lock().unwrap()[&parent].len(),
            1
        );
    }
}

#[tokio::test]
async fn stop_scopes_follow_intents_and_registered_parents_without_hard_cancel() {
    let runtime = fixture();
    let root = runtime.delegate_background(Role::Orchestrator, "root".into(), RunConfig::default());
    let child = runtime
        .delegate_background_as_child(root, Role::Worker, "child", RunConfig::default())
        .unwrap();
    let grandchild = runtime
        .delegate_background_as_child(child, Role::Worker, "grandchild", RunConfig::default())
        .unwrap();
    let unrelated =
        runtime.delegate_background(Role::Worker, "unrelated".into(), RunConfig::default());
    // Traverse the root -> child edge only in runs and child -> grandchild only in intents.
    runtime.shared.spawn_intents.lock().unwrap().remove(&child);
    lock_runs(&runtime.shared.runs)
        .get_mut(&grandchild)
        .unwrap()
        .parent = None;
    publish(&runtime, child, AgentRunPhase::Done);
    assert_eq!(runtime.live_descendants(root), vec![grandchild]);
    assert_eq!(
        *runtime.entry(root).unwrap().execution.cancel_tx.borrow(),
        RunInterrupt::None
    );

    runtime.stop(root, StopScope::SelfOnly).unwrap();
    assert_eq!(
        *runtime.entry(root).unwrap().execution.cancel_tx.borrow(),
        RunInterrupt::Stop
    );
    assert_eq!(
        *runtime
            .entry(grandchild)
            .unwrap()
            .execution
            .cancel_tx
            .borrow(),
        RunInterrupt::None
    );
    runtime.stop(root, StopScope::Subtree).unwrap();
    for id in [root, child, grandchild] {
        assert_eq!(
            *runtime.entry(id).unwrap().execution.cancel_tx.borrow(),
            RunInterrupt::Stop
        );
    }
    assert_eq!(
        *runtime
            .entry(unrelated)
            .unwrap()
            .execution
            .cancel_tx
            .borrow(),
        RunInterrupt::None
    );
    assert!(!runtime.spawn_cancelled(root));
    runtime.cancel(root).unwrap();
    assert_eq!(
        *runtime.entry(root).unwrap().execution.cancel_tx.borrow(),
        RunInterrupt::Cancel
    );
    assert!(matches!(
        runtime.stop(RunId::new(u64::MAX), StopScope::Subtree),
        Err(RuntimeError::UnknownRun { .. })
    ));
}

#[tokio::test]
async fn stopping_registered_pending_run_is_terminal_and_distinct_from_cancel() {
    let runtime = fixture();
    for (interrupt, expected) in [
        (RunInterrupt::Stop, AgentRunPhase::Stopped),
        (RunInterrupt::Cancel, AgentRunPhase::Error),
    ] {
        let run = runtime.delegate_background(Role::Worker, "prompt".into(), RunConfig::default());
        assert_eq!(
            runtime.inspect_agent(run).unwrap().phase,
            AgentRunPhase::Pending
        );
        match interrupt {
            RunInterrupt::Stop => runtime.stop(run, StopScope::SelfOnly).unwrap(),
            RunInterrupt::Cancel => runtime.cancel(run).unwrap(),
            RunInterrupt::None => unreachable!(),
        }
        let phase = tokio::time::timeout(Duration::from_secs(2), runtime.wait(run))
            .await
            .expect("interrupted run must terminate")
            .unwrap();
        assert_eq!(phase, expected);
        assert_eq!(runtime.run_result(run).unwrap(), None);
    }
}

#[tokio::test]
async fn stop_cancels_pending_admission_for_self_and_subtree() {
    for admission in [false, true] {
        stop_cancels_pending_admission_for_self_and_subtree_with_admission(admission).await;
    }
}

async fn stop_cancels_pending_admission_for_self_and_subtree_with_admission(admission: bool) {
    for scope in [StopScope::SelfOnly, StopScope::Subtree] {
        let runtime = s2_fixture(admission);
        let root =
            runtime.delegate_background(Role::Orchestrator, "root".into(), RunConfig::default());
        if admission {
            runtime.wait_admission(root).await.unwrap();
        }
        let pending = runtime.reserve_child_run_id(root).unwrap();
        runtime.seed_spawn_intent(pending, &root.to_string());
        runtime.reserve_admission(pending, Some(root));
        let execution = runtime.execution_snapshot(pending).unwrap();
        {
            let _intents = runtime.shared.spawn_intents.lock().unwrap();
            runtime
                .admit_run(
                    pending,
                    Some(root),
                    Role::Worker,
                    "pending".into(),
                    RunConfig::default(),
                    RunContinuation::Fresh,
                    None,
                    execution,
                    &_intents,
                )
                .unwrap();
        }
        assert_eq!(runtime.live_descendants(root), vec![pending]);
        let target = if scope == StopScope::SelfOnly {
            pending
        } else {
            root
        };
        runtime.stop(target, scope).unwrap();
        assert!(
            runtime
                .shared
                .admissions
                .lock()
                .unwrap()
                .get(&pending)
                .unwrap()
                .cancelled
        );
        assert!(matches!(
            runtime.wait_admission(pending).await,
            Err(RuntimeError::RunTerminated { .. })
        ));
        assert!(runtime.live_descendants(root).is_empty());
        assert!(runtime.entry(pending).is_err());
    }
}

#[tokio::test]
async fn publish_terminal_emits_event_when_run_missing_from_registry() {
    let runtime = fixture();
    let mut events = runtime.shared.bus.subscribe();
    let missing = RunId::new(u64::MAX);
    for phase in [
        AgentRunPhase::Done,
        AgentRunPhase::Error,
        AgentRunPhase::Stopped,
    ] {
        publish(&runtime, missing, phase);
        assert!(matches!(events.recv().await.unwrap().kind,
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { to, .. }) if to == phase));
        // No legacy completion/cancel or parent mailbox delivery event.
        runtime.shared.bus.emit(Event::new(LifecycleEvent::Started {
            session_id: "marker".into(),
        }));
        assert!(matches!(events.recv().await.unwrap().kind,
            EventKind::Lifecycle(LifecycleEvent::Started { session_id }) if session_id == "marker"));
    }
    for phase in [
        AgentRunPhase::Pending,
        AgentRunPhase::Running,
        AgentRunPhase::Waiting,
    ] {
        publish(&runtime, missing, phase);
        runtime.shared.bus.emit(Event::new(LifecycleEvent::Started {
            session_id: "marker".into(),
        }));
        assert!(matches!(events.recv().await.unwrap().kind,
            EventKind::Lifecycle(LifecycleEvent::Started { session_id }) if session_id == "marker"));
    }
}

#[tokio::test]
async fn observing_old_snapshot_keeps_explicit_messages_and_same_id_new_completion() {
    let runtime = fixture();
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    // A terminal notification alone does not retire an executing incarnation.
    // Wait for the real lifecycle before trying to replace the same run ID.
    runtime.stop(child, StopScope::SelfOnly).unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Stopped);
    let old = runtime
        .run_output(parent, child)
        .unwrap()
        .completion_notice
        .unwrap();
    assert!(
        runtime
            .run_output(child, parent)
            .unwrap()
            .completion_notice
            .is_none()
    );
    runtime.spawn_run_with_handoff(
        child,
        Some(parent),
        Role::Worker,
        "continued".into(),
        RunConfig::default(),
        RunContinuation::Fresh,
        None,
    );
    publish(&runtime, child, AgentRunPhase::Done);
    let new = runtime
        .run_output(parent, child)
        .unwrap()
        .completion_notice
        .unwrap();
    assert_ne!(old.generation, new.generation);
    runtime
        .send_agent_message(
            child,
            parent,
            AgentMessageKind::Send,
            "completed without final output",
            None,
        )
        .unwrap();
    runtime.observe_completion(&old);
    let messages = runtime.run_mailbox(parent).unwrap().recovery_messages();
    assert_eq!(
        messages.len(),
        2,
        "new generation and explicit Send survive"
    );
    assert!(
        messages
            .iter()
            .all(|message| message.message.content == "completed without final output")
    );
    // Re-observing a stale snapshot cannot acknowledge the new receipt.
    runtime.observe_completion(&old);
    assert_eq!(runtime.run_mailbox(parent).unwrap().len(), 2);
    runtime.observe_completion(&new);
    let explicit = runtime.take_inbox(parent).unwrap();
    assert_eq!(explicit.len(), 1);
    assert_eq!(explicit[0].kind, AgentMessageKind::Send);
    assert!(runtime.run_mailbox(parent).unwrap().is_empty());
}

struct S2PendingModel {
    admission: bool,
}
#[async_trait::async_trait]
impl AgentModel for S2PendingModel {
    fn requires_admission(&self) -> bool {
        self.admission
    }
    async fn complete(
        &self,
        c: &crate::AgentInvocationContext,
        r: Role,
        m: &[providers::Message],
        t: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        PendingModel.complete(c, r, m, t).await
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "pending".into()
    }
}
fn s2_fixture(admission: bool) -> AgentRuntime {
    let bus = Arc::new(EventBus::new(128));
    let executor = Arc::new(ToolExecutor::with_standard_tools(
        bus.clone(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    ));
    AgentRuntime::new(bus, executor, Arc::new(S2PendingModel { admission }))
}
