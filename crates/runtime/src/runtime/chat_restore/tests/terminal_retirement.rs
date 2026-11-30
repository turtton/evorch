use super::admission_retry::waiting;
use super::*;
use crate::quiesce::QuiesceState;
use crate::runtime::cancellation::HookPoint;
use std::sync::mpsc;
use tokio::sync::{Notify, oneshot};

#[derive(Default)]
struct FailNextTurn {
    fail: AtomicBool,
    entered: Notify,
    release: Notify,
    requests: Mutex<Vec<Vec<providers::Message>>>,
}

#[async_trait::async_trait]
impl AgentModel for FailNextTurn {
    async fn complete(
        &self,
        context: &crate::AgentInvocationContext,
        role: Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        self.requests.lock().unwrap().push(messages.to_vec());
        if self.fail.swap(false, Ordering::Relaxed) {
            self.entered.notify_one();
            self.release.notified().await;
            return Err(RuntimeError::Model {
                reason: "mock provider failed".into(),
            });
        }
        CompletingModel
            .complete(context, role, messages, tools)
            .await
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }
}

pub(super) fn store(fixture: &Fixture) -> &crate::RunStore {
    fixture.runtime.shared.run_store.get().unwrap()
}

pub(super) fn install_retirement_failure(
    conn: &rusqlite::Connection,
    run: RunId,
    incarnation: &str,
) {
    conn.execute_batch(&format!(
        "CREATE TABLE full_probe(id INTEGER PRIMARY KEY AUTOINCREMENT);
         INSERT INTO full_probe(id) VALUES(9223372036854775807);
         CREATE TRIGGER retire_full BEFORE UPDATE ON resume_intents
         WHEN OLD.run_id = '{run}' AND OLD.incarnation = '{incarnation}'
            AND NEW.incarnation = OLD.incarnation
            AND json_extract(OLD.payload, '$.active') = 1
            AND json_extract(NEW.payload, '$.active') = 0
         BEGIN INSERT INTO full_probe(id) VALUES(NULL); END;"
    ))
    .unwrap();
    // Check the actual trigger and bundled SQLite code before releasing the mock.
    let error = conn
        .execute(
            "UPDATE resume_intents SET payload = json_set(payload, '$.active', json('false'))
             WHERE run_id = ?1 AND incarnation = ?2",
            rusqlite::params![run.to_string(), incarnation],
        )
        .unwrap_err();
    assert_eq!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DiskFull)
    );
}

async fn fail_retirement(
    fixture: &Fixture,
    model: &FailNextTurn,
    run: RunId,
) -> (String, rusqlite::Connection) {
    model.entered.notified().await;
    let incarnation = incarnation(&fixture.runtime, run);
    let conn = rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3")).unwrap();
    install_retirement_failure(&conn, run, &incarnation);
    model.release.notify_one();
    assert_failed_retirement(fixture, run, &incarnation).await;
    (incarnation, conn)
}

async fn assert_failed_retirement(fixture: &Fixture, run: RunId, incarnation: &str) {
    assert_eq!(
        fixture.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Error
    );
    let intent = fixture
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap();
    assert_eq!(intent.incarnation, incarnation);
    assert!(intent.active);
    assert!(
        store(fixture)
            .restore_bundle(run)
            .unwrap()
            .unwrap()
            .record
            .restorable
    );
}

pub(super) fn allow_retirement(conn: &rusqlite::Connection) {
    conn.execute_batch("DROP TRIGGER retire_full;").unwrap();
}

fn assert_disk_full(error: RuntimeError) {
    let reason = error.to_string();
    assert!(reason.contains("database or disk is full"), "{reason}");
    assert!(!reason.contains("already admitted"), "{reason}");
    assert!(!reason.contains("still active"), "{reason}");
}

fn incarnation(runtime: &AgentRuntime, run: RunId) -> String {
    runtime
        .execution_snapshot(run)
        .unwrap()
        .publication()
        .incarnation()
}

pub(super) fn restored_events(events: &[event_bus::Event], run: RunId) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(&event.kind,
                EventKind::Lifecycle(LifecycleEvent::AgentRunRestored { run_id, .. })
                if *run_id == run.to_string())
        })
        .count()
}

#[tokio::test]
async fn gui_continue_retries_retirement_without_writing_input_during_failure() {
    let model = Arc::new(FailNextTurn::default());
    let fixture = Fixture::with_model(model.clone());
    let runtime = &fixture.runtime;
    model.fail.store(true, Ordering::Relaxed);
    let run = runtime
        .delegate_chat(
            "retry-retirement",
            Role::Worker,
            "initial".into(),
            Default::default(),
        )
        .unwrap();
    let (old, conn) = fail_retirement(&fixture, &model, run).await;
    let store = store(&fixture);
    let bundle = store.restore_bundle(run).unwrap().unwrap();
    let inputs = || {
        store
            .with_database(|db| {
                Ok((
                    db.review_evidence_for_target(&run.to_string())?,
                    db.host_input_receipts_for_run(&run.to_string())?,
                ))
            })
            .unwrap()
    };
    let before = inputs();
    let failed = runtime.quiesce_state();
    assert!(matches!(failed, QuiesceState::Failed { .. }));
    let mut events = runtime.shared.bus.subscribe();
    let resume = || {
        runtime.resume_chat_observed(run, RunConfig::default(), runtime.observe_chat_resume(run))
    };

    assert_disk_full(resume().unwrap_err());
    assert_disk_full(
        runtime
            .continue_goal(run, "not yet accepted".into(), RunConfig::default())
            .unwrap_err(),
    );
    assert_eq!(incarnation(runtime, run), old);
    assert_eq!(store.restore_bundle(run).unwrap().unwrap(), bundle);
    assert_eq!(inputs(), before);
    assert_eq!(model.requests.lock().unwrap().len(), 1);

    allow_retirement(&conn);
    assert_eq!(resume().unwrap(), run);
    waiting(runtime, run).await;
    assert_ne!(incarnation(runtime, run), old);
    assert_eq!(restored_events(&events.drain_pending_snapshot(), run), 1);
    assert_eq!(runtime.quiesce_state(), failed);
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    runtime.wait(run).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn send_to_terminal_child_retries_retirement_before_consuming_snapshot() {
    let model = Arc::new(FailNextTurn::default());
    let fixture = Fixture::with_model(model.clone());
    let runtime = &fixture.runtime;
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    assert_eq!(runtime.wait(parent).await.unwrap(), AgentRunPhase::Done);
    model.fail.store(true, Ordering::Relaxed);
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    let message = "retry to the same child";
    let send = || runtime.send_agent_message(parent, child, AgentMessageKind::Send, message, None);
    model.entered.notified().await;
    let execution = runtime.execution_snapshot(child).unwrap();
    let old = execution.publication().incarnation();
    let conn = rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3")).unwrap();
    install_retirement_failure(&conn, child, &old);
    let (arrived, arrived_rx) = oneshot::channel();
    let (release, release_rx) = mpsc::channel();
    runtime.on_execution(HookPoint::TerminalIntentRetired, &execution, move || {
        arrived.send(()).unwrap();
        let _ = release_rx.recv();
    });
    model.release.notify_one();
    arrived_rx.await.unwrap();
    // The mailbox is closed and retirement has failed, but the terminal phase
    // is not yet published. This must still be an ordinary duplicate refusal.
    let reason = send().unwrap_err().to_string();
    assert!(reason.contains("already admitted"), "{reason}");
    release.send(()).unwrap();
    assert_failed_retirement(&fixture, child, &old).await;

    let store = store(&fixture);
    let bundle = store.restore_bundle(child).unwrap().unwrap();
    let failed = runtime.quiesce_state();
    assert!(matches!(failed, QuiesceState::Failed { .. }));
    let mut events = runtime.shared.bus.subscribe();
    let next_message = runtime.shared.next_message_id.load(Ordering::Relaxed);

    assert_disk_full(send().unwrap_err());
    assert_eq!(incarnation(runtime, child), old);
    assert_eq!(store.restore_bundle(child).unwrap().unwrap(), bundle);
    assert_eq!(
        runtime.shared.next_message_id.load(Ordering::Relaxed),
        next_message
    );
    assert_eq!(model.requests.lock().unwrap().len(), 2);

    allow_retirement(&conn);
    let id = send().unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    assert_ne!(incarnation(runtime, child), old);
    assert_eq!(runtime.quiesce_state(), failed);
    let observed = events.drain_pending_snapshot();
    assert_eq!(restored_events(&observed, child), 1);
    let delivered: Vec<_> = observed
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::AgentMessage(AgentMessageEvent::Delivered {
                message,
                disposition,
            }) if message.recipient_run_id == child.to_string() => {
                Some((&message.message_id, disposition))
            }
            _ => None,
        })
        .collect();
    assert_eq!(delivered, vec![(&id, &DeliveryDisposition::Restored)]);
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let accepted = requests[2]
        .iter()
        .flat_map(|request| &request.content)
        .filter(|block| matches!(block, providers::ContentBlock::Text { text } if text.contains(message)))
        .count();
    assert_eq!(accepted, 1);
}

#[tokio::test]
async fn gui_continue_refuses_when_pending_retirement_has_been_superseded() {
    let model = Arc::new(FailNextTurn::default());
    let fixture = Fixture::with_model(model.clone());
    let runtime = &fixture.runtime;
    model.fail.store(true, Ordering::Relaxed);
    let run = runtime
        .delegate_chat(
            "replaced-retirement",
            Role::Worker,
            "initial".into(),
            Default::default(),
        )
        .unwrap();
    let (old, _conn) = fail_retirement(&fixture, &model, run).await;
    let mut successor = runtime.resume_intents().unwrap().pop().unwrap();
    successor.incarnation = runtime.reserve_run_id().to_string();
    fixture
        .storage
        .handle()
        .save_resume_intent(
            storage::resume_intent::ResumeIntentRecord {
                run_id: run.to_string(),
                incarnation: successor.incarnation.clone(),
                payload: serde_json::to_string(&successor).unwrap(),
            },
            Some(old.clone()),
        )
        .unwrap();
    let store = store(&fixture);
    let revision = || {
        store
            .with_database(|db| db.resume_intent_revision(&run.to_string()))
            .unwrap()
    };
    let saved_revision = revision();
    let bundle = store.restore_bundle(run).unwrap().unwrap();

    let error = runtime.resume_chat(run, RunConfig::default()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("stale resume intent incarnation"),
        "{error}"
    );
    assert_eq!(incarnation(runtime, run), old);
    assert_eq!(runtime.resume_intents().unwrap(), vec![successor]);
    assert_eq!(revision(), saved_revision);
    assert_eq!(store.restore_bundle(run).unwrap().unwrap(), bundle);
    assert_eq!(model.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn gui_continue_and_child_send_register_only_one_successor() {
    let model = Arc::new(FailNextTurn::default());
    let fixture = Fixture::with_model(model.clone());
    let runtime = &fixture.runtime;
    model.fail.store(true, Ordering::Relaxed);
    let root = runtime
        .delegate_chat(
            "race-retirement",
            Role::Worker,
            "initial".into(),
            Default::default(),
        )
        .unwrap();
    let (old, conn) = fail_retirement(&fixture, &model, root).await;
    let child = runtime
        .delegate_background_as_child(
            root,
            Role::Worker,
            "sender",
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    waiting(runtime, child).await;
    allow_retirement(&conn);
    let mut events = runtime.shared.bus.subscribe();
    let execution = runtime.execution_snapshot(root).unwrap();
    let (release, release_rx) = mpsc::channel();
    let (arrived, arrived_rx) = oneshot::channel();
    runtime.on_execution(HookPoint::RootRestoreValidated, &execution, move || {
        arrived.send(()).unwrap();
        let _ = release_rx.recv();
    });
    let resume_runtime = runtime.clone();
    let observation = runtime.observe_chat_resume(root);
    let resume = tokio::task::spawn_blocking(move || {
        resume_runtime.resume_chat_observed(root, RunConfig::default(), observation)
    });
    arrived_rx.await.unwrap();
    let send_runtime = runtime.clone();
    let (started, started_rx) = oneshot::channel();
    let send = tokio::task::spawn_blocking(move || {
        started.send(()).unwrap();
        send_runtime.send_agent_message(child, root, AgentMessageKind::Send, "delivered live", None)
    });
    started_rx.await.unwrap();
    release.send(()).unwrap();
    assert_eq!(resume.await.unwrap().unwrap(), root);
    let id = send.await.unwrap().unwrap();
    waiting(runtime, root).await;
    assert_ne!(incarnation(runtime, root), old);
    let observed = events.drain_pending_snapshot();
    assert_eq!(restored_events(&observed, root), 1);
    assert!(observed.iter().any(|event| matches!(&event.kind,
        EventKind::AgentMessage(AgentMessageEvent::Delivered {
            message,
            disposition: DeliveryDisposition::Wake | DeliveryDisposition::Aside | DeliveryDisposition::Steering,
        })
        if message.message_id == id
    )));
    runtime.stop(root, StopScope::Subtree).unwrap();
    runtime.wait(root).await.unwrap();
    runtime.wait(child).await.unwrap();
}
