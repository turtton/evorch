use super::*;

#[derive(Default)]
struct CompletingModel(std::sync::Mutex<Vec<crate::AgentInvocationContext>>);

#[async_trait::async_trait]
impl AgentModel for CompletingModel {
    async fn complete(
        &self,
        invocation: &crate::AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        self.0.lock().unwrap().push(invocation.clone());
        Ok(providers::ChatResponse {
            usage_reported: true,
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text {
                    text: "done".into(),
                }],
            },
            finish_reason: providers::FinishReason::Stop,
            usage: providers::Usage::default(),
        })
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }
}

#[tokio::test]
async fn live_delivery_restores_when_mailbox_closed_before_push() {
    test_support::isolated_state_dir();
    for phase in [AgentRunPhase::Done, AgentRunPhase::Running] {
        // Given: the completed snapshot/mailbox state at the live-to-terminal race seam.
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("race.sqlite3"),
            ..storage::StorageConfig::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(128));
        let executor = Arc::new(ToolExecutor::with_standard_tools(
            Arc::clone(&bus),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        ));
        let runtime = AgentRuntime::new(bus, executor, Arc::new(CompletingModel::default()))
            .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let parent =
            runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
        runtime.wait(parent).await.unwrap();
        let child = runtime
            .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
            .unwrap();
        runtime.wait(child).await.unwrap();
        lock_runs(&runtime.shared.runs)
            .get(&child)
            .unwrap()
            .phase_tx
            .send_replace(phase);
        // The deterministic seam is delivery after classification, not a scheduler-timed race.
        // When: the live delivery function reaches the now-closed mailbox.
        let result = runtime.prepare_delivery(
            parent,
            None,
            child,
            AgentMessageKind::Send,
            "resume".into(),
            None,
        );
        // Then: exactly one restored trigger is accepted and processed.
        let (_, _, disposition) = result.unwrap();
        assert_eq!(disposition, DeliveryDisposition::Restored);
        assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    }
}

#[tokio::test]
async fn message_driven_restore_ignores_quoted_huge_handles_and_preserves_history() {
    test_support::isolated_state_dir();
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("handles.sqlite3"),
        ..storage::StorageConfig::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(128));
    let model = Arc::new(CompletingModel::default());
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    runtime.wait(parent).await.unwrap();
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    runtime.wait(child).await.unwrap();
    let store = runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(child).unwrap().unwrap();
    let mut history: Vec<providers::Message> = serde_json::from_str(&record.messages_json).unwrap();
    history.insert(
        0,
        providers::Message {
            role: providers::Role::User,
            content: vec![providers::ContentBlock::Text {
                text: "saved job-42; review: job-4294967295 job-18446744073709551614 job-18446744073709551615 job-184467440737095516160".into(),
            }],
        },
    );
    record.messages_json = serde_json::to_string(&history).unwrap();
    storage.handle().upsert_run_context(&record).unwrap();
    let (_, _, disposition) = runtime
        .prepare_delivery(
            parent,
            None,
            child,
            AgentMessageKind::Send,
            "resume".into(),
            None,
        )
        .unwrap();
    assert_eq!(disposition, DeliveryDisposition::Restored);
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    let after = store.restore_record(child).unwrap().unwrap();
    let restored: Vec<providers::Message> = serde_json::from_str(&after.messages_json).unwrap();
    assert_eq!(&restored[..history.len()], history.as_slice());
    assert_eq!(model.0.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn cold_restore_distinguishes_a_root_parent_from_a_durable_subagent_parent() {
    test_support::isolated_state_dir();
    for (nested, legacy) in [(false, false), (false, true), (true, false), (true, true)] {
        let directory = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: directory.path().join("ancestry.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let make_runtime = |model: Arc<CompletingModel>| {
            let bus = Arc::new(EventBus::new(128));
            AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model)
                .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap())
        };
        let original = make_runtime(Arc::new(CompletingModel::default()));
        let root =
            original.delegate_background(Role::Orchestrator, "root".into(), RunConfig::default());
        original.wait(root).await.unwrap();
        let child = original
            .delegate_background_as_child(root, Role::Worker, "child", RunConfig::default())
            .unwrap();
        original.wait(child).await.unwrap();
        let recipient = if nested {
            let grandchild = original
                .delegate_background_as_child(child, Role::Worker, "nested", RunConfig::default())
                .unwrap();
            original.wait(grandchild).await.unwrap();
            grandchild
        } else {
            child
        };
        if legacy {
            let mut record = original
                .shared
                .run_store
                .get()
                .unwrap()
                .restore_record(recipient)
                .unwrap()
                .unwrap();
            let mut descriptor: RunRestoreDescriptor =
                serde_json::from_str(&record.config_json).unwrap();
            descriptor.restorable = false;
            descriptor.non_restorable_reason = Some("復元対象外の実行状態: ownership".into());
            record.restorable = false;
            record.config_json = serde_json::to_string(&descriptor).unwrap();
            storage.handle().upsert_run_context(&record).unwrap();
        }
        drop(original);
        let model = Arc::new(CompletingModel::default());
        let runtime = make_runtime(model.clone());
        // A live descendant may contact its durable parent without restoring the ancestors first.
        let sender = runtime.reserve_run_id();
        runtime
            .spawn_reserved(
                sender,
                Some(recipient),
                Role::Worker,
                "sender",
                RunConfig::default(),
            )
            .unwrap();
        runtime.wait(sender).await.unwrap();
        runtime
            .send_agent_message(sender, recipient, AgentMessageKind::Send, "resume", None)
            .unwrap();
        runtime.wait(recipient).await.unwrap();
        let observed = model.0.lock().unwrap();
        let turn = observed.last().unwrap().turn.as_ref().unwrap();
        assert!(turn.is_subagent);
        assert_eq!(turn.parent_subagent_id, nested.then(|| child.to_string()));
    }
}

#[tokio::test]
async fn restored_registration_has_a_fresh_completion_receipt() {
    test_support::isolated_state_dir();
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("generation.sqlite3"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(128));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        Arc::new(CompletingModel::default()),
    )
    .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    assert_eq!(runtime.wait(parent).await.unwrap(), AgentRunPhase::Done);
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    let old = runtime
        .run_output(parent, child)
        .unwrap()
        .completion_notice
        .unwrap();
    runtime.observe_completion(&old);
    runtime
        .send_agent_message(parent, child, AgentMessageKind::Send, "continue", None)
        .unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    let new = runtime
        .run_output(parent, child)
        .unwrap()
        .completion_notice
        .unwrap();
    assert_ne!(old.generation, new.generation);
    // The real terminal relay must have held the new report; fabricating one
    // here would hide a registration that accidentally inherited relay=true.
    runtime.observe_completion(&old);
    assert_eq!(
        runtime.shared.held_messages.lock().unwrap()[&parent].len(),
        1
    );
    runtime.observe_completion(&new);
    assert!(runtime.shared.held_messages.lock().unwrap()[&parent].is_empty());
}

#[tokio::test]
async fn restore_intent_failure_does_not_consume_checkpoint_or_admit_twice() {
    test_support::isolated_state_dir();
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("intent-failure.sqlite3"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(128));
    let model = Arc::new(CompletingModel::default());
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    runtime.wait(parent).await.unwrap();
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    runtime.wait(child).await.unwrap();
    let store = runtime.shared.run_store.get().unwrap();
    let before = store.restore_bundle(child).unwrap().unwrap();
    let conn = rusqlite::Connection::open(&config.db_path).unwrap();
    conn.execute_batch(&format!("CREATE TRIGGER reject_restore_intent BEFORE UPDATE ON resume_intents WHEN NEW.run_id = '{child}' BEGIN SELECT RAISE(ABORT, 'injected intent-only failure'); END;")).unwrap();
    assert!(
        runtime
            .send_agent_message(parent, child, AgentMessageKind::Send, "retry me", None)
            .is_err()
    );
    assert_eq!(store.restore_bundle(child).unwrap().unwrap(), before);
    assert_eq!(model.0.lock().unwrap().len(), 2);
    conn.execute_batch("DROP TRIGGER reject_restore_intent;")
        .unwrap();
    runtime
        .send_agent_message(parent, child, AgentMessageKind::Send, "retry me", None)
        .unwrap();
    // The successful retry is already admitted even before its task is polled.
    assert!(
        runtime
            .admit_intent(
                child,
                "duplicate".into(),
                Some(parent),
                Role::Worker,
                "duplicate",
                &RunConfig::default(),
                false,
                true
            )
            .is_err()
    );
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    assert_eq!(model.0.lock().unwrap().len(), 3);
    assert!(
        store
            .restore_bundle(child)
            .unwrap()
            .unwrap()
            .snapshot_revision
            > before.snapshot_revision
    );
}

/// Answers every request and says that every continuation goes to the Claude Agent SDK backend.
/// A Worker's request waits for `gate` when one is set.
#[derive(Default)]
pub(crate) struct SdkRoutedModel {
    requests: std::sync::Mutex<Vec<String>>,
    gate: Option<Arc<tokio::sync::Notify>>,
}

impl SdkRoutedModel {
    pub(crate) fn requests_of(&self, run: RunId) -> usize {
        let requests = self.requests.lock().unwrap();
        requests.iter().filter(|id| **id == run.to_string()).count()
    }
}

#[async_trait::async_trait]
impl AgentModel for SdkRoutedModel {
    async fn complete(
        &self,
        context: &crate::AgentInvocationContext,
        role: Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        self.requests.lock().unwrap().push(context.run_id.clone());
        if role == Role::Worker
            && let Some(gate) = &self.gate
        {
            gate.notified().await;
        }
        CompletingModel::default()
            .complete(context, role, messages, tools)
            .await
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    fn continuation_uses_sdk(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        _: &[crate::RoutePinRecord],
    ) -> Result<bool, RuntimeError> {
        Ok(true)
    }
}

/// The route pins a run saves once the SDK backend has answered in its history.
pub(crate) fn sdk_answered_pins() -> Vec<crate::RoutePinRecord> {
    [("@backend", 0, "agent-sdk"), ("@first-sdk-end", 2, "")]
        .into_iter()
        .map(|(chain, position, model)| crate::RoutePinRecord {
            chain: chain.into(),
            position,
            profile: "claude".into(),
            model: model.into(),
            attributes: config::ModelAttributes::default(),
        })
        .collect()
}

struct SdkFixture {
    _dir: tempfile::TempDir,
    storage: storage::Storage,
    runtime: AgentRuntime,
    model: Arc<SdkRoutedModel>,
}

impl SdkFixture {
    fn new(model: SdkRoutedModel) -> Self {
        test_support::isolated_state_dir();
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("sdk-child.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(256));
        let model = Arc::new(model);
        let runtime =
            AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
                .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        Self {
            _dir: dir,
            storage,
            runtime,
            model,
        }
    }

    /// Marks the saved history of `run` as one the SDK backend answered in.
    fn answered_on_sdk(&self, run: RunId) {
        let store = self.runtime.shared.run_store.get().unwrap();
        let mut record = store.restore_record(run).unwrap().unwrap();
        let mut descriptor: RunRestoreDescriptor =
            serde_json::from_str(&record.config_json).unwrap();
        descriptor.route_pins = sdk_answered_pins();
        record.config_json = serde_json::to_string(&descriptor).unwrap();
        self.storage.handle().upsert_run_context(&record).unwrap();
    }

    /// A parent chat that waits for its next input.
    async fn parent(&self) -> RunId {
        let mut events = self.runtime.shared.bus.subscribe();
        let parent = self
            .runtime
            .delegate_chat("thread", Role::Orchestrator, "parent".into(), chat_config())
            .unwrap();
        waiting(&mut events, parent).await;
        parent
    }

    fn token(&self, run: RunId) -> cancellation::PublicationToken {
        self.runtime.execution_snapshot(run).unwrap().publication()
    }

    fn refusal(
        &self,
        parent: RunId,
        token: &cancellation::PublicationToken,
        child: RunId,
    ) -> String {
        self.runtime
            .send_agent_message_as(parent, token, child, AgentMessageKind::Send, "go", None)
            .unwrap_err()
            .to_string()
    }

    fn assert_untouched(&self, child: RunId, requests: usize) {
        assert_eq!(self.model.requests_of(child), requests, "no model request");
        let store = self.runtime.shared.run_store.get().unwrap();
        let record = store.restore_record(child).unwrap().unwrap();
        assert!(record.restorable, "nothing consumed the snapshot");
    }
}

fn chat_config() -> RunConfig {
    RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

async fn waiting(events: &mut event_bus::EventReceiver, run: RunId) {
    use event_bus::{EventKind, LifecycleEvent};
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            events.recv().await.unwrap().kind
            && run_id == run.to_string()
            && to == AgentRunPhase::Waiting
        {
            return;
        }
    }
}

const SESSION_ENDED: &str = "its SDK session ended with it";
// Without host services the stop of the old session is never confirmed, which is only asked
// once the send has been taken as the parent's own.
const STOP_NOT_CONFIRMED: &str = "cause=not_recorded";

// Given: a finished SDK child of a parent chat whose execution was replaced by a resume
// When: it is sent to by the old execution, by the current one and by the public API
// Then: only the current execution gets past the refusal, as far as the stop of the old session
#[tokio::test]
async fn only_the_parents_current_execution_continues_a_finished_sdk_child() {
    let fixture = SdkFixture::new(SdkRoutedModel::default());
    let parent = fixture.parent().await;
    let old = fixture.token(parent);
    fixture
        .runtime
        .stop(parent, crate::StopScope::SelfOnly)
        .unwrap();
    fixture.runtime.wait(parent).await.unwrap();
    fixture.runtime.resume_chat(parent, chat_config()).unwrap();
    let current = fixture.token(parent);
    let child = fixture
        .runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    fixture.runtime.wait(child).await.unwrap();
    fixture.answered_on_sdk(child);
    let requests = fixture.model.requests_of(child);

    let stale = fixture.refusal(parent, &old, child);
    assert!(stale.contains(SESSION_ENDED), "{stale}");
    let public = fixture
        .runtime
        .send_agent_message(parent, child, AgentMessageKind::Send, "go", None)
        .unwrap_err()
        .to_string();
    assert!(public.contains(SESSION_ENDED), "{public}");
    let own = fixture.refusal(parent, &current, child);
    assert!(own.contains(STOP_NOT_CONFIRMED), "{own}");
    fixture.assert_untouched(child, requests);
}

// Given: a finished SDK child whose snapshot is saved and mailbox closed, but whose terminal
//        phase is not published yet
// When: its parent sends to it, and again after the publication
// Then: the first is refused as still being released, before anything is recorded for it; the
//       second gets as far as the stop of the old session
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_sdk_child_whose_end_is_unpublished_is_not_continued_yet() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let fixture = SdkFixture::new(SdkRoutedModel {
        gate: Some(gate.clone()),
        ..Default::default()
    });
    let parent = fixture.parent().await;
    let token = fixture.token(parent);
    let child = fixture
        .runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    let (entered, reached) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    fixture.runtime.on_execution(
        cancellation::HookPoint::TerminalRegistered,
        &fixture.runtime.execution_snapshot(child).unwrap(),
        move || {
            entered.send(()).unwrap();
            held.recv().unwrap();
        },
    );
    gate.notify_one();
    reached.await.unwrap();
    fixture.answered_on_sdk(child);
    let requests = fixture.model.requests_of(child);

    let early = fixture.refusal(parent, &token, child);
    release.send(()).unwrap();
    assert!(early.contains("still being released"), "{early}");
    fixture.runtime.wait(child).await.unwrap();
    fixture.assert_untouched(child, requests);
    let later = fixture.refusal(parent, &token, child);
    assert!(later.contains(STOP_NOT_CONFIRMED), "{later}");
}

// Given: a finished SDK child and its parent's current execution
// When: what reaches the child is not the parent's own message: a message another run sent, a
//       completion notice and a question notice
// Then: each is refused as before, whether or not an execution is named for it
#[tokio::test]
async fn only_the_parents_own_message_takes_a_finished_sdk_child_past_its_refusal() {
    use crate::mailbox::{CompletionNotice, QuestionNotice, QueuedMessage};
    let fixture = SdkFixture::new(SdkRoutedModel::default());
    let parent = fixture.parent().await;
    let token = fixture.token(parent);
    let child = fixture
        .runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    fixture.runtime.wait(child).await.unwrap();
    fixture.answered_on_sdk(child);
    let requests = fixture.model.requests_of(child);
    let message = |sender: RunId| AgentMessage {
        message_id: "held".into(),
        sender_run_id: sender.to_string(),
        recipient_run_id: child.to_string(),
        kind: AgentMessageKind::Send,
        content: "go".into(),
        reply_to: None,
    };
    let other = RunId::new(4242);
    let notice = CompletionNotice::new(Some(child), other, 1);
    let queued = [
        QueuedMessage::explicit(message(other)),
        QueuedMessage::completion(message(other), notice),
        QueuedMessage::question(
            message(parent),
            Arc::new(QuestionNotice::new("q".into(), child, other, true)),
        ),
    ];
    for proof in [None, Some(&token)] {
        for queued in &queued {
            let refused = fixture
                .runtime
                .restore_queued_and_deliver(parent, child, queued.clone(), proof)
                .unwrap_err()
                .to_string();
            assert!(refused.contains(SESSION_ENDED), "{refused}");
        }
    }
    fixture.assert_untouched(child, requests);
}
