use crate::support;
use crate::support::SingleQuestion as _;

use event_bus::{AgentRunPhase, EventBus, EventKind, LifecycleEvent};
use providers::FinishReason;
use runtime::{AgentRuntime, Role, RunConfig, RunId, RunStore};
use std::sync::Arc;
use storage::{Storage, StorageConfig};
use support::{ScriptedModel, text_response, tool_response};
use tools::ToolExecutor;

struct Fixture {
    bus: Arc<EventBus>,
    runtime: AgentRuntime,
    model: Arc<ScriptedModel>,
    parent: RunId,
    child: RunId,
    storage: Storage,
    config: StorageConfig,
    _dir: tempfile::TempDir,
}

async fn fixture(blocking: bool, bound: bool) -> Fixture {
    fixture_with_hook(blocking, bound, None).await
}

async fn fixture_with_hook(
    blocking: bool,
    bound: bool,
    hook: Option<Arc<dyn tools::post_edit::PostEditHook>>,
) -> Fixture {
    fixture_with_role(blocking, bound, hook, Role::Worker).await
}

async fn fixture_with_role(
    blocking: bool,
    bound: bool,
    hook: Option<Arc<dyn tools::post_edit::PostEditHook>>,
    role: Role,
) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("questions.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let model = Arc::new(ScriptedModel::new([]));
    model
        .gate_key("PARENT", Arc::new(tokio::sync::Notify::new()))
        .await;
    model
        .add_keyed(
            "CHILD",
            [
                Ok(tool_response(
                    "question",
                    "ask_user",
                    serde_json::json!({"title":"Which implementation?","questions":[{"heading":"Which implementation?","body":"Which implementation?","blocking":blocking}]}),
                )),
                Ok(text_response(
                    "Independent work completed",
                    FinishReason::Stop,
                )),
                Ok(text_response("Applied the answer", FinishReason::Stop)),
            ],
        )
        .await;
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus.clone()).with_post_edit_hook(hook)),
        model.clone(),
    )
    .with_sequential_run_ids()
    .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let parent =
        runtime.delegate_background(Role::Orchestrator, "PARENT".into(), RunConfig::default());
    if bound {
        runtime.bind_thread_root("thread", parent).unwrap();
    }
    model.wait_for_request(0).await;
    let child = runtime
        .delegate_background_as_child(parent, role, "CHILD", RunConfig::default())
        .unwrap();
    Fixture {
        bus,
        runtime,
        model,
        parent,
        child,
        storage,
        config,
        _dir: dir,
    }
}

#[derive(Default)]
struct FinalizationGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    used: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl tools::post_edit::PostEditHook for FinalizationGate {
    async fn check(
        &self,
        _: &tools::post_edit::PostEditInput,
    ) -> tools::post_edit::PostEditOutcome {
        tools::post_edit::PostEditOutcome::Pass
    }

    async fn drain(&self) {
        if !self.used.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
    }
}

#[tokio::test]
async fn parent_answer_during_natural_finalization_is_applied_once() {
    let gate = Arc::new(FinalizationGate::default());
    let fixture = fixture_with_hook(false, true, Some(gate.clone())).await;
    gate.entered.notified().await;
    assert_eq!(
        fixture.runtime.inspect_agent(fixture.child).unwrap().phase,
        AgentRunPhase::Running
    );
    let question = fixture
        .runtime
        .user_answers(fixture.child)
        .unwrap()
        .remove(0);
    let before = fixture.model.observed().await.len();
    let mut events = fixture.bus.subscribe();
    let runtime = fixture.runtime.clone();
    let parent = fixture.parent;
    let id = question.id.clone();
    let answering =
        tokio::spawn(async move { runtime.answer_subagent_question(parent, &id, "Use A").await });
    loop {
        if let EventKind::Tool(event_bus::ToolEvent::UserQuestionUpdated { question: updated }) =
            events.recv().await.unwrap().kind
            && updated.id == question.id
            && updated.answer.is_some()
        {
            break;
        }
    }
    gate.release.notify_one();
    answering.await.unwrap().unwrap();
    assert_eq!(
        fixture.runtime.wait(fixture.child).await.unwrap(),
        AgentRunPhase::Done
    );
    let observed = fixture.model.observed().await;
    assert_eq!(
        observed.len(),
        before + 1,
        "an answer accepted during finalization must reach a new model turn"
    );
    let injected = serde_json::to_string(observed.last().unwrap()).unwrap();
    assert_eq!(injected.matches("[parent-answer id=").count(), 1);
    // The origin is part of the tag: a parent's answer never reads as the user's.
    assert!(injected.contains(&format!("{} from={}]", question.id, fixture.parent)));
    assert!(!injected.contains("[user-answer"));
    fixture.runtime.cancel(fixture.parent).unwrap();
    fixture.runtime.wait(fixture.parent).await.unwrap();
}

#[tokio::test]
async fn caller_interruption_releases_finalization_wait_and_preserves_answer() {
    use futures_util::FutureExt;

    for cancel in [false, true] {
        let gate = Arc::new(FinalizationGate::default());
        let fixture = fixture_with_hook(false, true, Some(gate.clone())).await;
        gate.entered.notified().await;
        let question = fixture
            .runtime
            .user_answers(fixture.child)
            .unwrap()
            .remove(0);
        let answering =
            fixture
                .runtime
                .answer_subagent_question(fixture.parent, &question.id, "Use A");
        tokio::pin!(answering);
        assert!(answering.as_mut().now_or_never().is_none());
        if cancel {
            fixture.runtime.cancel(fixture.parent).unwrap();
        } else {
            fixture
                .runtime
                .stop(fixture.parent, runtime::StopScope::SelfOnly)
                .unwrap();
        }
        let outcome = answering.as_mut().now_or_never();
        assert!(
            outcome.is_some(),
            "caller interruption must release the wait before the child finishes cleanup"
        );
        assert!(outcome.unwrap().is_err());
        assert_eq!(
            fixture
                .runtime
                .user_question(&question.id)
                .unwrap()
                .unwrap()
                .answer
                .as_deref(),
            Some("Use A")
        );
        gate.release.notify_one();
        fixture.runtime.wait(fixture.parent).await.unwrap();
        fixture.runtime.wait(fixture.child).await.unwrap();
        if !cancel {
            fixture
                .runtime
                .resume_chat(fixture.parent, RunConfig::default())
                .unwrap();
            fixture
                .runtime
                .answer_subagent_question(fixture.parent, &question.id, "Use A")
                .await
                .unwrap();
            assert_eq!(
                fixture.runtime.wait(fixture.child).await.unwrap(),
                AgentRunPhase::Done
            );
            assert_eq!(
                fixture
                    .model
                    .observed()
                    .await
                    .iter()
                    .map(|history| serde_json::to_string(history)
                        .unwrap()
                        .matches("[parent-answer id=")
                        .count())
                    .sum::<usize>(),
                1
            );
            fixture.runtime.cancel(fixture.parent).unwrap();
            fixture.runtime.wait(fixture.parent).await.unwrap();
        }
    }
}

#[tokio::test]
async fn interruption_during_finalization_prevents_answer_continuation() {
    for cancel in [false, true] {
        let gate = Arc::new(FinalizationGate::default());
        let fixture = fixture_with_hook(false, true, Some(gate.clone())).await;
        gate.entered.notified().await;
        let question = fixture
            .runtime
            .user_answers(fixture.child)
            .unwrap()
            .remove(0);
        let before = fixture.model.observed().await.len();
        let mut events = fixture.bus.subscribe();
        let runtime = fixture.runtime.clone();
        let parent = fixture.parent;
        let id = question.id.clone();
        let answering =
            tokio::spawn(
                async move { runtime.answer_subagent_question(parent, &id, "Use A").await },
            );
        loop {
            if let EventKind::Tool(event_bus::ToolEvent::UserQuestionUpdated { question: updated }) =
                events.recv().await.unwrap().kind
                && updated.id == question.id
                && updated.answer.is_some()
            {
                break;
            }
        }
        if cancel {
            fixture.runtime.cancel(fixture.child).unwrap();
        } else {
            fixture
                .runtime
                .stop(fixture.child, runtime::StopScope::SelfOnly)
                .unwrap();
        }
        gate.release.notify_one();
        let expected = if cancel {
            runtime::RunRestoreFailure::Cancelled
        } else {
            runtime::RunRestoreFailure::StoppedByOperator
        };
        let error = answering.await.unwrap().unwrap_err();
        assert!(error.contains(&expected.to_string()), "{error}");
        fixture.runtime.wait(fixture.child).await.unwrap();
        assert_eq!(fixture.model.observed().await.len(), before);
        fixture.runtime.cancel(fixture.parent).unwrap();
        fixture.runtime.wait(fixture.parent).await.unwrap();
    }
}

#[tokio::test]
async fn delayed_parent_answer_resumes_done_child_once_with_saved_history() {
    for bound in [false, true] {
        let Fixture {
            runtime,
            model,
            parent,
            child,
            storage: _storage,
            _dir,
            ..
        } = fixture(false, bound).await;
        assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
        let question = runtime.user_answers(child).unwrap().remove(0);
        let before = model.observed().await;

        runtime
            .answer_subagent_question(parent, &question.id, "Use A")
            .await
            .unwrap();
        runtime
            .answer_subagent_question(parent, &question.id, "Use A")
            .await
            .unwrap();
        assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);

        let observed = model.observed().await;
        assert_eq!(
            observed.len(),
            before.len() + 1,
            "the answer starts one new turn"
        );
        let last = observed.last().unwrap();
        assert!(last.starts_with(before.last().unwrap()));
        let history = serde_json::to_string(last).unwrap();
        assert!(history.contains("Independent work completed"));
        assert!(history.contains("Use A"));
        assert_eq!(history.matches("[parent-answer id=").count(), 1);

        runtime
            .answer_subagent_question(parent, &question.id, "Use A")
            .await
            .unwrap();
        assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
        assert_eq!(model.observed().await.len(), observed.len());
        runtime.cancel(parent).unwrap();
        runtime.wait(parent).await.unwrap();
    }
}

#[tokio::test]
async fn live_waiting_child_reads_parent_answer_once() {
    let fixture = fixture(true, true).await;
    let mut events = fixture.bus.subscribe();
    while fixture.runtime.inspect_agent(fixture.child).unwrap().phase != AgentRunPhase::Waiting {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            events.recv().await.unwrap().kind
            && run_id == fixture.child.to_string()
            && matches!(
                to,
                AgentRunPhase::Done | AgentRunPhase::Stopped | AgentRunPhase::Error
            )
        {
            panic!("child ended before waiting: {to:?}");
        }
    }
    let question = fixture
        .runtime
        .user_answers(fixture.child)
        .unwrap()
        .remove(0);
    fixture
        .runtime
        .answer_subagent_question(fixture.parent, &question.id, "Use A")
        .await
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(fixture.child).await.unwrap(),
        AgentRunPhase::Done
    );
    let observed = fixture.model.observed().await;
    let last = serde_json::to_string(observed.last().unwrap()).unwrap();
    assert_eq!(last.matches("[parent-answer id=").count(), 1);
    assert!(last.contains("Use A"));
    fixture.runtime.cancel(fixture.parent).unwrap();
    fixture.runtime.wait(fixture.parent).await.unwrap();
}

// Explorer and WebResearcher keep ask_user but no wait/user_answers: the question reaches the
// parent, whose answer is delivered to the same child without the child polling for it.
#[tokio::test]
async fn investigator_children_ask_the_parent_and_continue_with_its_answer() {
    for role in [Role::Explorer, Role::WebResearcher] {
        for blocking in [true, false] {
            let fixture = fixture_with_role(blocking, true, None, role).await;
            let question = waiting_question_or_done(&fixture).await;
            assert_eq!(question.group_title, "Which implementation?");
            assert_eq!(question.blocking, blocking);
            let before = fixture.model.observed().await;
            fixture
                .runtime
                .answer_subagent_question(fixture.parent, &question.id, "Use A")
                .await
                .unwrap();
            assert_eq!(
                fixture.runtime.wait(fixture.child).await.unwrap(),
                AgentRunPhase::Done,
                "{role:?} blocking={blocking}"
            );
            let observed = fixture.model.observed().await;
            let last = serde_json::to_string(observed.last().unwrap()).unwrap();
            assert_eq!(last.matches("[parent-answer id=").count(), 1);
            assert!(last.contains("Use A"));
            assert!(
                observed.len() > before.len(),
                "the same child ran a turn on the answer"
            );
            fixture.runtime.cancel(fixture.parent).unwrap();
            fixture.runtime.wait(fixture.parent).await.unwrap();
        }
    }
}

async fn waiting_question_or_done(fixture: &Fixture) -> event_bus::UserQuestion {
    let mut events = fixture.bus.subscribe();
    loop {
        let phase = fixture.runtime.inspect_agent(fixture.child).unwrap().phase;
        if matches!(phase, AgentRunPhase::Waiting | AgentRunPhase::Done) {
            return fixture
                .runtime
                .user_answers(fixture.child)
                .unwrap()
                .remove(0);
        }
        events.recv().await.unwrap();
    }
}

#[tokio::test]
async fn failed_child_restore_reports_error_and_identical_answer_can_retry() {
    for table in ["run_contexts", "resume_intents"] {
        let fixture = fixture(false, false).await;
        assert_eq!(
            fixture.runtime.wait(fixture.child).await.unwrap(),
            AgentRunPhase::Done
        );
        let question = fixture
            .runtime
            .user_answers(fixture.child)
            .unwrap()
            .remove(0);
        let before = fixture.model.observed().await.len();
        let connection = rusqlite::Connection::open(&fixture.config.db_path).unwrap();
        let condition = if table == "run_contexts" {
            "NEW.restorable = 0".into()
        } else {
            format!("NEW.run_id = '{}'", fixture.child)
        };
        let before_record = storage::Database::open(&fixture.config)
            .unwrap()
            .run_context(&fixture.child.to_string())
            .unwrap();
        connection.execute_batch(&format!("CREATE TRIGGER reject_consume BEFORE UPDATE ON {table} WHEN {condition} BEGIN SELECT RAISE(ABORT, 'injected consume failure'); END;")).unwrap();
        let error = fixture
            .runtime
            .answer_subagent_question(fixture.parent, &question.id, "Use A")
            .await
            .unwrap_err();
        assert!(error.contains("injected consume failure"), "{error}");
        assert_eq!(
            fixture
                .runtime
                .user_question(&question.id)
                .unwrap()
                .unwrap()
                .answer
                .as_deref(),
            Some("Use A")
        );
        assert_eq!(fixture.model.observed().await.len(), before);
        assert_eq!(
            storage::Database::open(&fixture.config)
                .unwrap()
                .run_context(&fixture.child.to_string())
                .unwrap(),
            before_record
        );
        connection
            .execute_batch("DROP TRIGGER reject_consume")
            .unwrap();
        fixture
            .runtime
            .answer_subagent_question(fixture.parent, &question.id, "Use A")
            .await
            .unwrap();
        assert_eq!(
            fixture.runtime.wait(fixture.child).await.unwrap(),
            AgentRunPhase::Done
        );
        assert_eq!(fixture.model.observed().await.len(), before + 1);
        fixture.runtime.cancel(fixture.parent).unwrap();
        fixture.runtime.wait(fixture.parent).await.unwrap();
    }
}

fn child_intent(fixture: &Fixture) -> runtime::quiesce::ResumeIntent {
    fixture
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == fixture.child)
        .unwrap()
}

async fn fixture_with_retirement_failure() -> (Fixture, rusqlite::Connection) {
    let gate = Arc::new(FinalizationGate::default());
    let fixture = fixture_with_hook(false, true, Some(gate.clone())).await;
    let child = fixture.child;
    gate.entered.notified().await;
    let old_incarnation = child_intent(&fixture).incarnation;
    let connection = rusqlite::Connection::open(&fixture.config.db_path).unwrap();
    // The final snapshot and answer persistence still succeed. Only the
    // active-to-inactive write for this incarnation fails, including on retry.
    connection
        .execute_batch(&format!(
            "CREATE TRIGGER reject_retirement BEFORE UPDATE ON resume_intents
             WHEN OLD.run_id = '{child}' AND OLD.incarnation = '{old_incarnation}'
               AND NEW.incarnation = OLD.incarnation
               AND json_extract(OLD.payload, '$.active') = 1
               AND json_extract(NEW.payload, '$.active') = 0
             BEGIN SELECT RAISE(ABORT, 'injected retirement failure'); END;"
        ))
        .unwrap();
    gate.release.notify_one();
    assert_eq!(
        fixture.runtime.wait(child).await.unwrap(),
        AgentRunPhase::Done
    );
    assert!(child_intent(&fixture).active);
    (fixture, connection)
}

#[tokio::test]
async fn answered_child_retries_terminal_retirement_before_consuming_snapshot() {
    let (fixture, connection) = fixture_with_retirement_failure().await;
    let (runtime, parent, child) = (&fixture.runtime, fixture.parent, fixture.child);
    let intent = || child_intent(&fixture);
    let old_incarnation = intent().incarnation;
    let snapshot = || {
        storage::Database::open(&fixture.config)
            .unwrap()
            .snapshot_bundle(&child.to_string())
            .unwrap()
            .unwrap()
    };
    let saved = snapshot();
    assert!(saved.record.restorable);
    assert_eq!(saved.record.terminal_phase, "Done");
    let question = runtime.user_answers(child).unwrap().remove(0);
    let before = fixture.model.observed().await;
    let mut events = fixture.bus.subscribe();
    let answer = || runtime.answer_subagent_question(parent, &question.id, "Use A");
    let error = answer().await.unwrap_err();
    assert!(error.contains("injected retirement failure"), "{error}");
    assert_eq!(
        runtime
            .user_question(&question.id)
            .unwrap()
            .unwrap()
            .answer
            .as_deref(),
        Some("Use A")
    );
    let after_failure = snapshot();
    assert_eq!(after_failure.record, saved.record);
    assert_eq!(after_failure.snapshot_revision, saved.snapshot_revision);
    assert_eq!(intent().incarnation, old_incarnation);
    assert!(intent().active);
    assert_eq!(fixture.model.observed().await.len(), before.len());

    connection
        .execute_batch("DROP TRIGGER reject_retirement")
        .unwrap();
    answer().await.unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    let successor = intent().incarnation;
    assert_ne!(successor, old_incarnation);
    answer().await.unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    assert_eq!(intent().incarnation, successor);
    let observed = fixture.model.observed().await;
    assert_eq!(observed.len(), before.len() + 1);
    let history = serde_json::to_string(observed.last().unwrap()).unwrap();
    assert_eq!(
        history
            .matches(&format!("[parent-answer id={} from={parent}]", question.id))
            .count(),
        1
    );
    assert!(history.contains("Use A"));
    assert_eq!(
        events
            .drain_pending_snapshot()
            .into_iter()
            .filter(|event| matches!(&event.kind,
                EventKind::Lifecycle(LifecycleEvent::AgentRunRestored { run_id, .. })
                if run_id == &child.to_string()))
            .count(),
        1
    );
    runtime.cancel(parent).unwrap();
    runtime.wait(parent).await.unwrap();
}

#[tokio::test]
async fn answered_child_refuses_superseded_terminal_retirement_on_repeated_answer() {
    let (fixture, _connection) = fixture_with_retirement_failure().await;
    let (runtime, parent, child) = (&fixture.runtime, fixture.parent, fixture.child);
    let mut successor = child_intent(&fixture);
    let old_incarnation = std::mem::replace(
        &mut successor.incarnation,
        runtime.reserve_run_id().to_string(),
    );
    fixture
        .storage
        .handle()
        .save_resume_intent(
            storage::resume_intent::ResumeIntentRecord {
                run_id: child.to_string(),
                incarnation: successor.incarnation.clone(),
                payload: serde_json::to_string(&successor).unwrap(),
            },
            Some(old_incarnation),
        )
        .unwrap();

    let question = runtime.user_answers(child).unwrap().remove(0);
    let answer = || runtime.answer_subagent_question(parent, &question.id, "Use A");
    assert!(
        answer()
            .await
            .unwrap_err()
            .contains("stale resume intent incarnation")
    );
    assert_eq!(child_intent(&fixture), successor);
    let repeated = answer().await;
    assert_eq!(
        child_intent(&fixture).incarnation,
        successor.incarnation,
        "repeating the answer must not replace the durable successor"
    );
    assert!(
        repeated.is_err(),
        "the old terminal incarnation must still be refused"
    );
    assert_eq!(child_intent(&fixture), successor);
    runtime.cancel(parent).unwrap();
    runtime.wait(parent).await.unwrap();
}

#[tokio::test]
async fn stopped_and_cancelled_children_are_not_restarted_by_answers() {
    for (stop, expected) in [
        (true, runtime::RunRestoreFailure::StoppedByOperator),
        (false, runtime::RunRestoreFailure::Cancelled),
    ] {
        let fixture = fixture(true, false).await;
        let question = waiting_question(&fixture).await;
        if stop {
            fixture
                .runtime
                .stop(fixture.child, runtime::StopScope::SelfOnly)
                .unwrap();
        } else {
            fixture.runtime.cancel(fixture.child).unwrap();
        }
        let phase = fixture.runtime.wait(fixture.child).await.unwrap();
        let before = fixture.model.observed().await.len();
        let error = fixture
            .runtime
            .answer_subagent_question(fixture.parent, &question.id, "Use A")
            .await
            .unwrap_err();
        assert!(error.contains(&expected.to_string()), "{error}");
        assert_eq!(
            fixture.runtime.inspect_agent(fixture.child).unwrap().phase,
            phase
        );
        assert_eq!(fixture.model.observed().await.len(), before);
        fixture.runtime.cancel(fixture.parent).unwrap();
        fixture.runtime.wait(fixture.parent).await.unwrap();
    }
}

#[tokio::test]
async fn failed_child_resumes_with_the_answer_under_its_current_parent() {
    // Given: a thread-bound child that failed while waiting for its question.
    let fixture = fixture(true, true).await;
    let question = waiting_question(&fixture).await;
    fixture
        .model
        .add_keyed(
            "CHILD",
            [Err(runtime::RuntimeError::Model {
                reason: "injected failure".into(),
            })],
        )
        .await;
    fixture
        .runtime
        .send_message(fixture.child, "continue independently".into())
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(fixture.child).await.unwrap(),
        AgentRunPhase::Error
    );
    fixture
        .model
        .add_keyed(
            "CHILD",
            [Ok(text_response("Applied the answer", FinishReason::Stop))],
        )
        .await;
    // When: the parent answers.
    fixture
        .runtime
        .answer_subagent_question(fixture.parent, &question.id, "Use A")
        .await
        .unwrap();
    // Then: the same child continues with its history and the answer.
    assert_eq!(
        fixture.runtime.wait(fixture.child).await.unwrap(),
        AgentRunPhase::Done
    );
    let last = serde_json::to_string(fixture.model.observed().await.last().unwrap()).unwrap();
    assert!(last.contains("Which implementation?"), "{last}");
    assert!(last.contains("continue independently"), "{last}");
    assert_eq!(last.matches("[parent-answer id=").count(), 1);
    fixture.runtime.cancel(fixture.parent).unwrap();
    fixture.runtime.wait(fixture.parent).await.unwrap();
}

async fn waiting_question(fixture: &Fixture) -> event_bus::UserQuestion {
    let mut events = fixture.bus.subscribe();
    while fixture.runtime.inspect_agent(fixture.child).unwrap().phase != AgentRunPhase::Waiting {
        events.recv().await.unwrap();
    }
    fixture
        .runtime
        .user_answers(fixture.child)
        .unwrap()
        .remove(0)
}

#[tokio::test]
async fn child_continuation_requires_a_live_parent_and_allows_explicit_resume() {
    let fixture = fixture(false, true).await;
    assert_eq!(
        fixture.runtime.wait(fixture.child).await.unwrap(),
        AgentRunPhase::Done
    );
    let question = fixture
        .runtime
        .user_answers(fixture.child)
        .unwrap()
        .remove(0);
    fixture
        .runtime
        .stop(fixture.parent, runtime::StopScope::SelfOnly)
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(fixture.parent).await.unwrap(),
        AgentRunPhase::Stopped
    );
    let error = fixture
        .runtime
        .answer_subagent_question(fixture.parent, &question.id, "Use A")
        .await
        .unwrap_err();
    assert_eq!(
        error,
        runtime::RuntimeError::RunTerminated {
            run_id: fixture.parent.to_string()
        }
        .to_string()
    );
    assert!(
        fixture
            .runtime
            .user_question(&question.id)
            .unwrap()
            .unwrap()
            .answer
            .is_none()
    );
    fixture
        .runtime
        .resume_chat(fixture.parent, RunConfig::default())
        .unwrap();
    fixture
        .runtime
        .answer_subagent_question(fixture.parent, &question.id, "Use A")
        .await
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(fixture.child).await.unwrap(),
        AgentRunPhase::Done
    );
    let observed = fixture.model.observed().await;
    assert!(
        observed
            .iter()
            .any(|history| serde_json::to_string(history).unwrap().contains("Use A"))
    );
    fixture.runtime.cancel(fixture.parent).unwrap();
    fixture.runtime.wait(fixture.parent).await.unwrap();
}

#[tokio::test]
async fn delayed_answer_resumes_legacy_oracle_child_snapshot() {
    for legacy in ["Oracle", "oracle"] {
        let fixture = fixture_with_role(false, false, None, Role::Advisor).await;
        assert_eq!(
            fixture.runtime.wait(fixture.child).await.unwrap(),
            AgentRunPhase::Done
        );
        let database = storage::Database::open(&fixture.config).unwrap();
        let mut record = database
            .run_context(&fixture.child.to_string())
            .unwrap()
            .unwrap();
        let mut descriptor: serde_json::Value = serde_json::from_str(&record.config_json).unwrap();
        descriptor["role"] = serde_json::json!(legacy);
        record.role = legacy.into();
        record.config_json = descriptor.to_string();
        fixture
            .storage
            .handle()
            .upsert_run_context(&record)
            .unwrap();
        let question = fixture
            .runtime
            .user_answers(fixture.child)
            .unwrap()
            .remove(0);
        fixture
            .runtime
            .answer_subagent_question(fixture.parent, &question.id, "Use A")
            .await
            .unwrap();
        assert_eq!(
            fixture.runtime.wait(fixture.child).await.unwrap(),
            AgentRunPhase::Done
        );
        let observed = fixture.model.observed().await;
        let history = serde_json::to_string(observed.last().unwrap()).unwrap();
        assert!(history.contains("Independent work completed"));
        assert!(history.contains("Use A"));
        assert_eq!(
            database
                .run_context(&fixture.child.to_string())
                .unwrap()
                .unwrap()
                .role,
            "Advisor"
        );
        fixture.runtime.cancel(fixture.parent).unwrap();
        fixture.runtime.wait(fixture.parent).await.unwrap();
    }
}
