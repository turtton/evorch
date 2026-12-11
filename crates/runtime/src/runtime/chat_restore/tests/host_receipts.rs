use super::*;

struct MissingProvider;
#[async_trait::async_trait]
impl AgentModel for MissingProvider {
    async fn complete(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        Err(RuntimeError::Model {
            reason: "provider not registered".into(),
        })
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "missing".into()
    }
}

#[tokio::test]
async fn immediate_provider_error_still_delivers_the_committed_initial_prompt() {
    let fixture = Fixture::with_model(Arc::new(MissingProvider));
    let run = fixture
        .runtime
        .delegate_chat(
            "receipts",
            Role::Worker,
            "initial input".into(),
            RunConfig {
                initial_prompt_id: Some("initial".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Error
    );
    let receipt = fixture
        .runtime
        .host_input_receipts(&["initial".into()])
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(receipt.status, storage::HostInputStatus::Delivered);
    let record = fixture
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    assert!(record.messages_json.contains("initial input"));
    assert_eq!(record.host_inputs_json, r#"["initial"]"#);
}

#[tokio::test]
async fn failure_before_spawn_drops_the_accepted_prompt() {
    let fixture = Fixture::new();
    // Empty thread IDs fail root binding after the accepted transaction.
    assert!(
        fixture
            .runtime
            .delegate_chat(
                "",
                Role::Worker,
                "never spawned".into(),
                RunConfig {
                    initial_prompt_id: Some("spawn-failed".into()),
                    ..Default::default()
                }
            )
            .is_err()
    );
    let receipt = fixture
        .runtime
        .host_input_receipts(&["spawn-failed".into()])
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(receipt.status, storage::HostInputStatus::Dropped);
    assert_eq!(receipt.reason.as_deref(), Some("spawn_failed"));
    assert!(fixture.runtime.list_agents().is_empty());
}

#[tokio::test]
async fn same_run_restore_reconciles_old_receipts_before_inserting_the_new_input() {
    let fixture = Fixture::new();
    let run = fixture
        .runtime
        .delegate_chat(
            "receipts",
            Role::Worker,
            "initial input".into(),
            RunConfig {
                initial_prompt_id: Some("initial".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );
    let handle = fixture.storage.handle();
    let old = storage::HostInputReceipt {
        provenance: storage::HostInputProvenance::User,
        prompt_id: "old".into(),
        run_id: run.to_string(),
        root_run_id: run.to_string(),
        text: "left behind".into(),
        status: storage::HostInputStatus::Accepted,
        reason: None,
        accepted_at_ns: 1,
        status_at_ns: 1,
        evidence_id: None,
    };
    handle
        .append_host_input_accepted(&[], &[], None, &old)
        .unwrap();
    // Simulate a delivered receipt from an earlier incarnation whose snapshot was lost.
    let mut record = fixture
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    record.host_inputs_json = "[]".into();
    handle.upsert_run_context(&record).unwrap();
    fixture
        .runtime
        .continue_goal(
            run,
            "new input".into(),
            RunConfig {
                initial_prompt_id: Some("new".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let receipts = fixture
        .runtime
        .host_input_receipts(&["initial".into(), "old".into(), "new".into()])
        .unwrap();
    assert_eq!(
        receipts
            .iter()
            .map(|receipt| receipt.status)
            .collect::<Vec<_>>(),
        [
            storage::HostInputStatus::Unknown,
            storage::HostInputStatus::Unknown,
            storage::HostInputStatus::Delivered
        ]
    );
    let record = fixture
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    assert_eq!(record.host_inputs_json, r#"["new"]"#);
    // Before the executor runs the resumed loop, the restored prompt is already durable once.
    assert_eq!(record.messages_json.matches("new input").count(), 1);
    fixture
        .runtime
        .stop(run, crate::StopScope::SelfOnly)
        .unwrap();
    fixture.runtime.wait(run).await.unwrap();
}

#[tokio::test]
async fn rejected_provider_admission_drops_a_fresh_input_but_keeps_a_restored_delivery() {
    let model = Arc::new(super::registration::AdmissionModel {
        admission: true,
        reject: AtomicBool::new(true),
    });
    let fixture = Fixture::with_model(model.clone());
    let run = fixture
        .runtime
        .delegate_chat(
            "receipts",
            Role::Worker,
            "not admitted".into(),
            RunConfig {
                initial_prompt_id: Some("not-admitted".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(fixture.runtime.wait_admission(run).await.is_err());
    let receipt = fixture
        .runtime
        .host_input_receipts(&["not-admitted".into()])
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(receipt.status, storage::HostInputStatus::Dropped);
    model.reject.store(false, Ordering::Relaxed);
    let run = fixture
        .runtime
        .delegate_chat(
            "receipts",
            Role::Worker,
            "admitted".into(),
            RunConfig {
                initial_prompt_id: Some("admitted".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );
    model.reject.store(true, Ordering::Relaxed);
    fixture
        .runtime
        .continue_goal(
            run,
            "saved before admission".into(),
            RunConfig {
                initial_prompt_id: Some("restored".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(fixture.runtime.wait_admission(run).await.is_err());
    assert_eq!(
        fixture
            .runtime
            .host_input_receipts(&["restored".into()])
            .unwrap()[0]
            .status,
        storage::HostInputStatus::Delivered
    );
}

fn damaged_guard_world(
    fixture: &Fixture,
) -> (
    storage::pull_requests::PullRequestKey,
    storage::pull_requests::PullRequestKey,
) {
    use storage::pull_request_auto_fix::PrGuardSignal;
    use storage::pull_requests::{LinkPullRequest, PullRequestKey};
    let handle = fixture.storage.handle();
    let (a, b) = (
        PullRequestKey::github("o/r", 1).unwrap(),
        PullRequestKey::github("o/r", 2).unwrap(),
    );
    for (number, key) in [(1_u64, &a), (2, &b)] {
        handle
            .link_pull_request(LinkPullRequest {
                thread_id: "receipts".into(),
                key: key.clone(),
                expected_revision: number - 1,
                at_ns: 1,
            })
            .unwrap();
        handle
            .update_pr_wake_guard(
                key.clone(),
                0,
                PrGuardSignal::WakeBatch {
                    batch_id: format!("batch-{number}"),
                },
            )
            .unwrap();
    }
    assert_eq!(
        handle.pr_wake_guard(a.clone()).unwrap().no_progress_batches,
        1
    );
    let sql = rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3")).unwrap();
    sql.execute(
        "UPDATE pr_auto_fix_state SET wake_guard_json = 'not json' \
         WHERE pr_key = json_array('github','github.com','o/r',2)",
        [],
    )
    .unwrap();
    (a, b)
}

fn guard_skip_diagnostics(events: &[event_bus::Event]) -> Vec<event_bus::DiagnosticEvent> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            event_bus::EventKind::Diagnostic(diagnostic)
                if diagnostic.detail.starts_with("kind=pull_request_auto_fix") =>
            {
                Some(diagnostic.clone())
            }
            _ => None,
        })
        .collect()
}

// Given: a thread that links two pull requests, one with a damaged wake guard
// When: the user continues the chat with an input that carries a prompt ID
// Then: the input is committed, the other guard is reset and one diagnostic with the thread and
// the new run says how many guards were skipped; an input with nothing damaged says nothing
#[tokio::test]
async fn a_damaged_pull_request_guard_is_reported_once_after_a_continued_input_commits() {
    let fixture = Fixture::new();
    let run = fixture
        .runtime
        .delegate_chat(
            "receipts",
            Role::Worker,
            "initial input".into(),
            RunConfig {
                initial_prompt_id: Some("initial".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );
    let (a, _b) = damaged_guard_world(&fixture);
    let mut events = fixture.runtime.shared.bus.subscribe();

    let resumed = fixture
        .runtime
        .delegate_chat(
            "receipts",
            Role::Worker,
            "new input".into(),
            RunConfig {
                initial_prompt_id: Some("new".into()),
                ..Default::default()
            },
        )
        .unwrap();

    let receipt = fixture
        .runtime
        .host_input_receipts(&["new".into()])
        .unwrap()
        .pop()
        .unwrap();
    assert!(matches!(
        receipt.status,
        storage::HostInputStatus::Accepted | storage::HostInputStatus::Delivered
    ));
    let handle = fixture.storage.handle();
    assert_eq!(handle.pr_wake_guard(a).unwrap().no_progress_batches, 0);
    let diagnostics = guard_skip_diagnostics(&events.drain_pending_snapshot());
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].detail, "kind=pull_request_auto_fix count=1");
    assert_eq!(diagnostics[0].thread_id.as_deref(), Some("receipts"));
    assert_eq!(
        diagnostics[0].run_id.as_deref(),
        Some(resumed.to_string().as_str())
    );

    // Nothing damaged: no diagnostic.
    fixture
        .runtime
        .stop(resumed, crate::StopScope::SelfOnly)
        .unwrap();
    fixture.runtime.wait(resumed).await.unwrap();
    let sql = rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3")).unwrap();
    sql.execute("UPDATE pr_auto_fix_state SET wake_guard_json = '{}'", [])
        .unwrap();
    let mut events = fixture.runtime.shared.bus.subscribe();
    let again = fixture
        .runtime
        .delegate_chat(
            "receipts",
            Role::Worker,
            "another input".into(),
            RunConfig {
                initial_prompt_id: Some("another".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(guard_skip_diagnostics(&events.drain_pending_snapshot()).is_empty());
    fixture
        .runtime
        .stop(again, crate::StopScope::SelfOnly)
        .unwrap();
    fixture.runtime.wait(again).await.unwrap();
}

// Given: a thread that links two pull requests, one with a damaged wake guard
// When: the goal is continued with an input (the path that resets the guards through the lane
// delivery's user-progress step)
// Then: the other guard is reset and the damaged one is reported once, without a run
#[tokio::test]
async fn a_damaged_pull_request_guard_is_reported_once_by_the_user_progress_reset() {
    let fixture = Fixture::new();
    let run = fixture
        .runtime
        .delegate_chat(
            "receipts",
            Role::Worker,
            "initial input".into(),
            RunConfig {
                initial_prompt_id: Some("initial".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );
    let (a, _b) = damaged_guard_world(&fixture);
    let mut events = fixture.runtime.shared.bus.subscribe();
    fixture
        .runtime
        .continue_goal(
            run,
            "new input".into(),
            RunConfig {
                initial_prompt_id: Some("new".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        fixture
            .storage
            .handle()
            .pr_wake_guard(a)
            .unwrap()
            .no_progress_batches,
        0
    );
    let diagnostics = guard_skip_diagnostics(&events.drain_pending_snapshot());
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].detail, "kind=pull_request_auto_fix count=1");
    assert_eq!(diagnostics[0].thread_id.as_deref(), Some("receipts"));
    fixture
        .runtime
        .stop(run, crate::StopScope::SelfOnly)
        .unwrap();
    fixture.runtime.wait(run).await.unwrap();
}
