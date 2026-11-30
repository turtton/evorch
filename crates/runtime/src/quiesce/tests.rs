use super::fixture::*;
use super::*;
use crate::{Role, RunConfig};
use event_bus::AgentRunPhase;
use providers::{ContentBlock, Message};
use std::sync::atomic::Ordering;

fn pin_resume_intent_reader(fixture: &Fixture) -> rusqlite::Connection {
    let reader = rusqlite::Connection::open(&fixture.config.db_path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let count: i64 = reader
        .query_row("SELECT COUNT(*) FROM resume_intents", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
    reader
}

#[test]
fn resume_intent_with_pinned_reader() {
    let fixture = Fixture::new(1);
    let reader = pin_resume_intent_reader(&fixture);
    let run = RunId::new(1);
    assert!(
        fixture
            .runtime
            .admit_intent(
                run,
                "new-incarnation".into(),
                None,
                Role::Worker,
                "queued prompt",
                &RunConfig::default(),
                false,
                true,
            )
            .unwrap()
    );
    let intent = fixture.intent(run);
    assert_eq!(intent.incarnation, "new-incarnation");
    assert_eq!(intent.initial_input.unwrap().text, "queued prompt");
    reader.execute_batch("ROLLBACK").unwrap();
}

fn snapshot_write_for(run: RunId) -> storage::thread_index::SnapshotWrite {
    use storage::thread_index::*;
    SnapshotWrite {
        record: storage::RunContextRecord {
            run_id: run.to_string(),
            role: "Worker".into(),
            name: "snapshot admission test".into(),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Checkpoint".into(),
            restorable: true,
            updated_at_ns: 10,
            host_inputs_json: "[]".into(),
        },
        expected_snapshot_revision: None,
        binding: None,
        status: ProvenanceStatus::Verified {
            evidence: ProvenanceEvidence::CompletePositionMap,
        },
        map: ProvenanceMap {
            version: PROVENANCE_FORMAT_VERSION,
            raw_message_count: 0,
            checkpoint_count: 0,
            messages: vec![],
        },
    }
}

#[test]
fn snapshot_resume_intent_with_pinned_reader() {
    let fixture = Fixture::new(1);
    let reader = pin_resume_intent_reader(&fixture);
    let run = RunId::new(1);
    let write = snapshot_write_for(run);
    // Put an unrelated committed frame past the reader's end mark, so even
    // the old snapshot admission's *pre*-checkpoint cannot complete.
    fixture
        ._storage
        .handle()
        .upsert_run_context(&storage::RunContextRecord {
            run_id: RunId::new(2).to_string(),
            ..write.record.clone()
        })
        .unwrap();
    let (start, receipt) = fixture
        .runtime
        .admit_intent_with_snapshot(
            run,
            "snapshot-incarnation".into(),
            None,
            Role::Worker,
            "snapshot prompt",
            &RunConfig::default(),
            false,
            true,
            Some((&write).into()),
        )
        .unwrap();
    assert!(start);
    let intent = fixture.intent(run);
    assert_eq!(intent.incarnation, "snapshot-incarnation");
    assert_eq!(intent.initial_input.unwrap().text, "snapshot prompt");
    let db = storage::Database::open(&fixture.config).unwrap();
    let bundle = db.snapshot_bundle(&run.to_string()).unwrap().unwrap();
    let receipt = receipt.unwrap();
    assert_eq!(bundle.record, write.record);
    assert_eq!(bundle.snapshot_revision, receipt.snapshot_revision);
    assert_eq!(bundle.source_revision, receipt.source_revision);
    assert_eq!(
        bundle.provenance.unwrap().snapshot_sha256,
        receipt.snapshot_sha256
    );
    reader.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn usage_failure_releases_intent_admission_but_snapshot_write_failure_retains_it() {
    use event_bus::{BucketKey, UsageBucket, UsageSink as _};
    use storage::{
        StorageError, resume_intent::ResumeIntentRecord, thread_index::SnapshotApiError,
    };

    let fixture = Fixture::new(1);
    let sql = rusqlite::Connection::open(&fixture.config.db_path).unwrap();
    let unrelated_scope = "t:unrelated-thread";
    let gate = || {
        let stamp = fixture.runtime.retention_gate_stamp(unrelated_scope);
        (stamp.pending, stamp.failed)
    };
    let admit = |run| {
        fixture.runtime.admit_intent_with_snapshot(
            run,
            "snapshot-incarnation".into(),
            None,
            Role::Worker,
            "snapshot prompt",
            &RunConfig::default(),
            false,
            true,
            Some((&snapshot_write_for(run)).into()),
        )
    };
    sql.execute_batch(
        "CREATE TRIGGER reject_usage BEFORE INSERT ON downsampled_metrics
         BEGIN SELECT RAISE(ABORT, 'usage unavailable'); END;",
    )
    .unwrap();
    let handle = fixture._storage.handle();
    handle.submit(vec![UsageBucket {
        key: BucketKey {
            window_start: 60,
            provider: "test".into(),
            model: "test".into(),
        },
        input_tokens: 1,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_hits: 0,
        cache_misses: 0,
        request_count: 1,
    }]);
    let run = RunId::new(1);
    let usage_failure = admit(run).unwrap_err();
    let plain = ResumeIntentRecord {
        run_id: RunId::new(3).to_string(),
        incarnation: "plain-incarnation".into(),
        payload: r#"{"active":false,"resume_requested":false,"stop_reason":"operator_stopped"}"#
            .into(),
    };
    for result in [
        handle.save_resume_intent(plain.clone(), None),
        handle.retire_resume_intent(plain.clone()).map(|_| ()),
        handle.stop_unregistered_resume_intent(plain).map(|_| ()),
    ] {
        assert!(matches!(
            result,
            Err(StorageError::Sqlite(error)) if error.to_string().contains("usage unavailable")
        ));
    }
    sql.execute_batch("DROP TRIGGER reject_usage").unwrap();
    assert!(admit(run).unwrap().1.is_some());
    assert_eq!(gate(), (0, 0), "usage failure left a global admission");
    assert!(
        matches!(
            usage_failure,
            AdmissionError::Storage(StorageError::Sqlite(error))
                if error.to_string().contains("usage unavailable")
        ),
        "pre-flush failure must keep its storage classification"
    );

    sql.execute_batch(
        "CREATE TRIGGER reject_intent BEFORE INSERT ON resume_intents
         BEGIN SELECT RAISE(ABORT, 'snapshot intent unavailable'); END;",
    )
    .unwrap();
    assert!(matches!(
        admit(RunId::new(2)),
        Err(AdmissionError::Snapshot(SnapshotApiError::Storage(StorageError::Sqlite(error))))
            if error.to_string().contains("snapshot intent unavailable")
    ));
    assert_eq!(gate(), (1, 1), "failed snapshot writes remain sticky");
}

#[test]
fn unsent_snapshot_admission_does_not_retain_global_guard() {
    let fixture = Fixture::new(1);
    fixture._storage.close();
    let run = RunId::new(1);
    let error = fixture
        .runtime
        .admit_intent_with_snapshot(
            run,
            "unsent-incarnation".into(),
            None,
            Role::Worker,
            "snapshot prompt",
            &RunConfig::default(),
            false,
            true,
            Some((&snapshot_write_for(run)).into()),
        )
        .unwrap_err();
    let stamp = fixture.runtime.retention_gate_stamp("t:unrelated-thread");
    assert_eq!((stamp.pending, stamp.failed), (0, 0), "{error:?}");
    assert!(
        matches!(
            error,
            AdmissionError::Storage(storage::StorageError::WriterClosed)
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn before_model_request_parks_without_consuming_durable_queue() {
    for admission in [false, true] {
        before_model_request_parks_without_consuming_durable_queue_with_admission(admission).await;
    }
}

async fn before_model_request_parks_without_consuming_durable_queue_with_admission(
    admission: bool,
) {
    let fixture = Fixture::for_s2(1, admission);
    if admission {
        let weak = fixture.runtime.downgrade();
        *fixture
            .runtime
            .shared
            .admission_registration_hook
            .lock()
            .unwrap() = Some(std::sync::Arc::new(move |run| {
            let runtime = weak.upgrade().unwrap();
            runtime.request_quiesce();
            runtime
                .send_user_input(run, "queued".into(), Some("queued-id".into()))
                .unwrap();
        }));
    }
    let run = fixture.start();
    if admission {
        fixture.runtime.wait_admission(run).await.unwrap();
    } else {
        fixture.runtime.request_quiesce();
        fixture
            .runtime
            .send_user_input(run, "queued".into(), Some("queued-id".into()))
            .unwrap();
    }
    fixture.runtime.wait_quiesced().await.unwrap();
    assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 0);
    let intent = fixture.intent(run);
    assert_eq!(intent.inputs.len(), 1);
    assert_eq!(intent.inputs[0].text, "queued");
    assert!(intent.active && intent.checkpoint.is_some());
    assert_eq!(intent.stop_reason, None);
    // A new admission is durable but cannot start a turn after quiescing.
    let queued = fixture.start();
    assert_eq!(fixture.intent(queued).wait, ResumeWait::AdmissionQueued);
    assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 0);
    fixture.cleanup(run).await;
}

#[tokio::test]
async fn provider_wait_and_parallel_partial_results_never_allow_exit() {
    let mut fixture = Fixture::new(2);
    let run = fixture.start();
    fixture.model.entered.notified().await;
    fixture.runtime.request_quiesce();
    let wait = fixture.runtime.wait_quiesced();
    tokio::pin!(wait);
    assert!(futures_util::poll!(&mut wait).is_pending());
    fixture.model.release.add_permits(1);
    let mut started = vec![
        fixture.entered.recv().await.unwrap(),
        fixture.entered.recv().await.unwrap(),
    ];
    started.sort();
    assert_eq!(started, vec![0, 1]);
    assert_eq!(fixture.intent(run).tool_intent.len(), 2);
    fixture.release[0].add_permits(1);
    assert_eq!(fixture.completed.recv().await, Some(0));
    assert!(futures_util::poll!(&mut wait).is_pending());
    assert_eq!(
        fixture.runtime.quiesce_state(),
        QuiesceState::WaitingForSafePoints
    );
    assert!(fixture.intent(run).checkpoint.is_none());
    fixture.release[1].add_permits(1);
    wait.await.unwrap();
    let intent = fixture.intent(run);
    assert_eq!(
        intent.checkpoint.as_ref().unwrap().boundary,
        crate::checkpoint::CheckpointBoundary::ToolsApplied
    );
    assert!(intent.tool_intent.is_empty());
    let record = storage::Database::open(&fixture.config)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap();
    assert!(intent.checkpoint.unwrap().snapshot.available(Some(&record)));
    let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    let ids: Vec<_> = messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, vec!["call-0", "call-1"]);
    assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 1);
    fixture.cleanup(run).await;
}

#[tokio::test]
async fn snapshot_intent_and_barrier_failures_never_publish_checkpointed() {
    for admission in [false, true] {
        snapshot_intent_and_barrier_failures_with_admission(admission).await;
    }
}

async fn snapshot_intent_and_barrier_failures_with_admission(admission: bool) {
    for step in [
        StorageStep::Snapshot,
        StorageStep::Save,
        StorageStep::Barrier,
    ] {
        let fixture = Fixture::for_s2(1, admission);
        let run = fixture.start();
        if admission {
            let weak = fixture.runtime.downgrade();
            *fixture
                .runtime
                .shared
                .admission_registration_hook
                .lock()
                .unwrap() = Some(std::sync::Arc::new(move |_| {
                let runtime = weak.upgrade().unwrap();
                *runtime.shared.quiesce.fault.lock().unwrap() = Some(step);
                runtime.request_quiesce();
            }));
        } else {
            *fixture.runtime.shared.quiesce.fault.lock().unwrap() = Some(step);
            fixture.runtime.request_quiesce();
        }
        assert!(fixture.runtime.wait_quiesced().await.is_err());
        assert!(matches!(
            fixture.runtime.quiesce_state(),
            QuiesceState::Failed { .. }
        ));
        assert_eq!(
            fixture.intent(run).checkpoint.is_some(),
            step == StorageStep::Barrier
        );
        assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 0);
        fixture.cleanup(run).await;
    }
}

#[tokio::test]
async fn duplicate_admission_cannot_replace_the_active_incarnation() {
    for admission in [false, true] {
        duplicate_admission_cannot_replace_the_active_incarnation_with_admission(admission).await;
    }
}

async fn duplicate_admission_cannot_replace_the_active_incarnation_with_admission(admission: bool) {
    let fixture = Fixture::for_s2(1, admission);
    let run = fixture.start();
    let old = fixture.intent(run);
    assert!(
        fixture
            .runtime
            .admit_intent(
                run,
                "second-incarnation".into(),
                None,
                Role::Worker,
                "duplicate",
                &RunConfig::default(),
                false,
                true
            )
            .is_err()
    );
    assert_eq!(fixture.intent(run).incarnation, old.incarnation);
    fixture.runtime.request_quiesce();
    fixture.runtime.wait_quiesced().await.unwrap();
    assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 0);
    fixture.cleanup(run).await;
}

#[tokio::test]
async fn stop_reasons_are_independent_of_safe_point_quiesce() {
    for admission in [false, true] {
        stop_reasons_are_independent_of_safe_point_quiesce_with_admission(admission).await;
    }
}

async fn stop_reasons_are_independent_of_safe_point_quiesce_with_admission(admission: bool) {
    for reason in [
        StopReason::OperatorStopped,
        StopReason::CliDisconnected,
        StopReason::Cancelled,
    ] {
        let fixture = Fixture::for_s2(1, admission);
        let run = fixture.start();
        if reason == StopReason::CliDisconnected {
            fixture.runtime.record_cli_disconnected(run).unwrap();
        }
        if reason == StopReason::Cancelled {
            fixture.runtime.cancel(run).unwrap();
        } else {
            fixture
                .runtime
                .stop(run, crate::StopScope::SelfOnly)
                .unwrap();
        }
        let phase = fixture.runtime.wait(run).await;
        assert!(
            matches!(phase, Ok(AgentRunPhase::Stopped | AgentRunPhase::Error))
                || (admission && matches!(phase, Err(crate::RuntimeError::RunTerminated { .. })))
        );
        let intent = fixture.intent(run);
        assert_eq!(intent.stop_reason, Some(reason));
        assert!(!intent.active);
        assert_eq!(fixture.runtime.quiesce_state(), QuiesceState::Running);
    }
}

#[tokio::test]
async fn provider_admission_is_durable_once_and_quiesce_waits_for_its_actual_result() {
    for admission in [false, true] {
        provider_admission_is_durable_once_and_quiesce_waits_for_its_actual_result_with_admission(
            admission,
        )
        .await;
    }
}

async fn provider_admission_is_durable_once_and_quiesce_waits_for_its_actual_result_with_admission(
    admission: bool,
) {
    let fixture = Fixture::with_admission(1, admission);
    let run = fixture.start();
    if admission {
        fixture.model.admission_entered.notified().await;
    }
    assert!(fixture.intent(run).active);
    assert_eq!(fixture.intent(run).wait, ResumeWait::Admission);
    // An actual duplicate entry, not merely the schema helper, must not invoke
    // the provider's admission again while the first invocation is pending.
    assert_eq!(
        fixture
            .runtime
            .spawn_reserved(run, None, Role::Worker, "duplicate", RunConfig::default())
            .unwrap(),
        run
    );
    fixture.runtime.request_quiesce();
    let wait = fixture.runtime.wait_quiesced();
    tokio::pin!(wait);
    assert!(futures_util::poll!(&mut wait).is_pending());
    fixture.model.admission_release.add_permits(1);
    wait.await.unwrap();
    assert_eq!(
        fixture.model.admission_calls.load(Ordering::SeqCst),
        usize::from(admission)
    );
    assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 0);
    fixture.cleanup(run).await;
}

#[tokio::test]
async fn queued_admission_stop_is_durable_without_a_provider_or_a_loop() {
    for admission in [false, true] {
        queued_admission_stop_is_durable_without_a_provider_or_a_loop_with_admission(admission)
            .await;
    }
}

async fn queued_admission_stop_is_durable_without_a_provider_or_a_loop_with_admission(
    admission: bool,
) {
    for reason in [StopReason::OperatorStopped, StopReason::Cancelled] {
        let fixture = Fixture::for_s2(1, admission);
        fixture.runtime.quiesce().await.unwrap();
        let run = fixture.start();
        if reason == StopReason::Cancelled {
            fixture.runtime.cancel(run).unwrap();
        } else {
            fixture
                .runtime
                .stop(run, crate::StopScope::SelfOnly)
                .unwrap();
        }
        assert!(fixture.runtime.wait(run).await.is_err());
        let intent = fixture.intent(run);
        assert!(!intent.active);
        assert_eq!(intent.stop_reason, Some(reason));
        assert!(intent.initial_input.is_some());
        assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn history_only_readmission_keeps_an_initial_input_it_did_not_consume() {
    for admission in [false, true] {
        history_only_readmission_keeps_an_initial_input_it_did_not_consume_with_admission(
            admission,
        )
        .await;
    }
}

async fn history_only_readmission_keeps_an_initial_input_it_did_not_consume_with_admission(
    admission: bool,
) {
    let fixture = Fixture::for_s2(1, admission);
    fixture.runtime.quiesce().await.unwrap();
    let run = fixture.start();
    fixture
        .runtime
        .stop(run, crate::StopScope::SelfOnly)
        .unwrap();
    let old = fixture.intent(run);
    let initial = old.initial_input.clone().unwrap();
    let mut next = old;
    next.incarnation = "next-incarnation".into();
    next.active = true;
    next.wait = ResumeWait::Admission;
    next.initial_input = None;
    next.checkpoint = None;
    fixture
        .runtime
        .shared
        .quiesce
        .admit(next, fixture.runtime.shared.run_store.get(), false, None)
        .unwrap();
    let next = fixture.intent(run);
    assert!(next.initial_input.is_none());
    assert_eq!(next.inputs, vec![initial]);
    assert!(next.checkpoint.is_none());
}

#[tokio::test]
async fn setup_failure_retires_intent_before_terminal_publication() {
    for admission in [false, true] {
        setup_failure_retires_intent_before_terminal_publication_with_admission(admission).await;
    }
}

async fn setup_failure_retires_intent_before_terminal_publication_with_admission(admission: bool) {
    let fixture = Fixture::for_s2(1, admission);
    // Invalid team setup fails before LoopState/finalization exists.
    let run = fixture.runtime.delegate_background(
        Role::Worker,
        "work".into(),
        RunConfig {
            topology: crate::CoordinationTopology::DynamicTeam { max_workers: 1 },
            ..Default::default()
        },
    );
    assert_eq!(
        fixture.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Error
    );
    let intent = fixture.intent(run);
    assert!(!intent.active);
    assert_eq!(intent.stop_reason, Some(StopReason::Terminal));
    assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 0);
    fixture.runtime.quiesce().await.unwrap();
}

#[tokio::test]
async fn terminal_snapshot_failure_during_quiesce_never_allows_exit() {
    for admission in [false, true] {
        terminal_snapshot_failure_during_quiesce_never_allows_exit_with_admission(admission).await;
    }
}

async fn terminal_snapshot_failure_during_quiesce_never_allows_exit_with_admission(
    admission: bool,
) {
    let fixture = Fixture::for_s2(1, admission);
    let run = fixture.start();
    fixture.model.entered.notified().await;
    let conn = rusqlite::Connection::open(&fixture.config.db_path).unwrap();
    conn.execute_batch("CREATE TRIGGER reject_terminal_update BEFORE UPDATE ON run_contexts WHEN NEW.terminal_phase = 'Stopped' BEGIN SELECT RAISE(ABORT, 'injected terminal snapshot failure'); END;
        CREATE TRIGGER reject_terminal_insert BEFORE INSERT ON run_contexts WHEN NEW.terminal_phase = 'Stopped' BEGIN SELECT RAISE(ABORT, 'injected terminal snapshot failure'); END;").unwrap();
    fixture.runtime.request_quiesce();
    // Operator stop is allowed to end the task, but cannot certify a restart.
    fixture
        .runtime
        .stop(run, crate::StopScope::SelfOnly)
        .unwrap();
    assert_eq!(
        fixture.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Stopped
    );
    assert!(fixture.runtime.wait_quiesced().await.is_err());
    assert!(matches!(
        fixture.runtime.quiesce_state(),
        QuiesceState::Failed { .. }
    ));
}

#[tokio::test]
async fn normal_persistence_failure_does_not_quiesce_other_runs() {
    for admission in [false, true] {
        normal_persistence_failure_does_not_quiesce_other_runs_with_admission(admission).await;
    }
}

async fn normal_persistence_failure_does_not_quiesce_other_runs_with_admission(admission: bool) {
    let mut fixture = Fixture::for_s2(1, admission);
    let first = fixture.start();
    fixture.model.entered.notified().await;
    *fixture.runtime.shared.quiesce.fault.lock().unwrap() = Some(StorageStep::Save);
    assert!(
        fixture
            .runtime
            .send_user_input(first, "save fails".into(), Some("failed-input".into()))
            .is_err()
    );
    assert!(matches!(
        fixture.runtime.quiesce_state(),
        QuiesceState::Failed { .. }
    ));
    let other = fixture.start();
    // Admission is an observable durable gate: only an explicit restart request
    // may queue this unrelated run. No timeout is needed to detect the regression.
    assert_ne!(fixture.intent(other).wait, ResumeWait::AdmissionQueued);
    fixture.model.entered.notified().await;
    assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 2);
    // Already-running turns also pass their next post-tool/model safe point.
    fixture.model.release.add_permits(2);
    fixture.entered.recv().await.unwrap();
    fixture.entered.recv().await.unwrap();
    fixture.release[0].add_permits(2);
    fixture.completed.recv().await.unwrap();
    fixture.completed.recv().await.unwrap();
    while fixture.model.calls.load(Ordering::SeqCst) < 4 {
        fixture.model.entered.notified().await;
    }
    fixture.runtime.request_quiesce();
    assert!(fixture.runtime.wait_quiesced().await.is_err());
    fixture.cleanup(first).await;
    fixture.cleanup(other).await;
}

#[tokio::test]
async fn cancel_before_registration_is_durably_cancelled() {
    for admission in [false, true] {
        cancel_before_registration_is_durably_cancelled_with_admission(admission).await;
    }
}

async fn cancel_before_registration_is_durably_cancelled_with_admission(admission: bool) {
    let fixture = Fixture::for_s2(1, admission);
    let run = fixture.runtime.reserve_run_id();
    fixture.runtime.reserve_admission(run, None);
    fixture.runtime.cancel(run).unwrap();
    fixture
        .runtime
        .spawn_reserved(run, None, Role::Worker, "never start", RunConfig::default())
        .unwrap();
    assert!(fixture.runtime.wait(run).await.is_err());
    assert_eq!(fixture.intent(run).stop_reason, Some(StopReason::Cancelled));
    assert!(!fixture.intent(run).active);
    assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 0);
    assert!(fixture.runtime.wait(run).await.is_err());
}

#[tokio::test]
async fn queued_lane_admissions_are_busy_but_not_drained_by_restart() {
    for admission in [false, true] {
        queued_lane_admissions_are_busy_but_not_drained_by_restart_with_admission(admission).await;
    }
}

async fn queued_lane_admissions_are_busy_but_not_drained_by_restart_with_admission(
    admission: bool,
) {
    let fixture = Fixture::for_s2(1, admission);
    fixture.runtime.quiesce().await.unwrap();
    let lane = fixture.runtime.delegate_background(
        Role::Worker,
        "lane queued".into(),
        RunConfig {
            lane_scope: Some(event_bus::LaneScope::Lane),
            ..Default::default()
        },
    );
    let ordinary = fixture.start();
    assert_eq!(fixture.runtime.pending_lane_admissions(), vec![lane]);
    fixture.runtime.quiesce().await.unwrap();
    assert_eq!(fixture.runtime.pending_lane_admissions(), vec![lane]);
    assert_eq!(fixture.intent(lane).wait, ResumeWait::AdmissionQueued);
    assert!(fixture.intent(lane).active);
    assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 0);
    fixture.runtime.cancel(lane).unwrap();
    fixture.runtime.cancel(ordinary).unwrap();
    assert!(fixture.runtime.pending_lane_admissions().is_empty());
}

#[tokio::test]
async fn queued_lane_admissions_are_operator_drained_without_provider_tasks() {
    for admission in [false, true] {
        queued_lane_admissions_are_operator_drained_without_provider_tasks_with_admission(
            admission,
        )
        .await;
    }
}

async fn queued_lane_admissions_are_operator_drained_without_provider_tasks_with_admission(
    admission: bool,
) {
    let fixture = Fixture::for_s2(1, admission);
    fixture.runtime.quiesce().await.unwrap();
    let lane = fixture.runtime.delegate_background(
        Role::Worker,
        "lane queued".into(),
        RunConfig {
            lane_scope: Some(event_bus::LaneScope::Lane),
            ..Default::default()
        },
    );
    let ordinary = fixture.start();
    let input = fixture.intent(lane).initial_input;
    assert!(fixture.runtime.list_agents().is_empty());
    fixture.runtime.drain_lane_admissions().await.unwrap();
    let intent = fixture.intent(lane);
    assert_eq!(
        (intent.active, intent.stop_reason),
        (false, Some(StopReason::Cancelled))
    );
    assert_eq!(intent.initial_input, input);
    assert!(fixture.runtime.wait(lane).await.is_err());
    assert!(fixture.runtime.list_agents().is_empty());
    assert!(fixture.runtime.pending_lane_admissions().is_empty());
    assert_eq!(fixture.intent(ordinary).wait, ResumeWait::AdmissionQueued);
    assert!(fixture.intent(ordinary).active);
    assert_eq!(fixture.model.admission_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.model.calls.load(Ordering::SeqCst), 0);
    fixture.runtime.cancel(ordinary).unwrap();
}

#[tokio::test]
async fn stopped_intent_keeps_provider_settings_but_not_its_message_prefix() {
    // Given: a checkpointed run whose intent holds the exact provider input
    let mut f = Fixture::new(1);
    let run = f.start();
    f.model.entered.notified().await;
    f.runtime.request_quiesce();
    f.model.release.add_permits(1);
    f.entered.recv().await.unwrap();
    f.release[0].add_permits(1);
    f.completed.recv().await.unwrap();
    f.runtime.wait_quiesced().await.unwrap();
    let live = f.intent(run).provider_input.unwrap();
    assert!(!live.request.messages.is_empty());

    // When: the run stops
    f.cleanup(run).await;

    // Then: the durable intent drops only the message prefix
    let stopped = f.intent(run);
    assert!(!stopped.active);
    let input = stopped.provider_input.unwrap();
    assert!(input.request.messages.is_empty());
    assert_eq!(input.edit_tool, live.edit_tool);
    assert_eq!(input.request.tools, live.request.tools);
}
