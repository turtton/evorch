use super::admission_retry::waiting;
use super::terminal_retirement::{
    allow_retirement, install_retirement_failure, restored_events, store,
};
use super::*;
use crate::quiesce::QuiesceState;
use crate::runtime::cancellation::HookPoint;
use storage::thread_index::SnapshotBundle;

pub(super) async fn waiting_chat(runtime: &AgentRuntime) -> (RunId, event_bus::EventReceiver) {
    let mut events = runtime.shared.bus.subscribe();
    let run = runtime
        .delegate_chat(
            "stop-pending",
            Role::Orchestrator,
            "coordinate".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap();
    loop {
        if matches!(events.recv().await.unwrap().kind,
            event_bus::EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to: AgentRunPhase::Waiting, .. }) if run_id == run.to_string())
        {
            break;
        }
    }
    runtime.bind_thread_root("stop-pending", run).unwrap();
    runtime
        .open_lane(
            run,
            "stop-lane",
            event_bus::LaneBrief {
                verification_requirements: Default::default(),
                objective: "independent deliverable".into(),
                inputs: vec![],
                deliverables: vec!["artifact".into()],
                acceptance_criteria: vec!["review".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: event_bus::LanePolicy::Attached,
            },
        )
        .unwrap();
    (run, events)
}

#[tokio::test]
async fn continue_after_stop_diagnostic_starts_a_new_incarnation() {
    for admission in [false, true] {
        continue_after_stop_diagnostic_starts_a_new_incarnation_with_admission(admission).await;
    }
}

async fn continue_after_stop_diagnostic_starts_a_new_incarnation_with_admission(admission: bool) {
    for revoke in ["continue", "stop", "cancel", "late-cancel"] {
        let fixture = Fixture::for_s2(admission);
        let runtime = &fixture.runtime;
        let (run, mut events) = waiting_chat(runtime).await;
        let old = runtime.execution_snapshot(run).unwrap();
        if revoke == "late-cancel" {
            let cancelling = runtime.clone();
            runtime.on_execution(
                crate::runtime::cancellation::HookPoint::RootRestoreValidated,
                &old,
                move || cancelling.cancel(run).unwrap(),
            );
        }
        // No await between Stop, its synchronous ledger diagnostic and Continue:
        // this executor cannot finish the old run in the interval.
        runtime.stop(run, StopScope::SelfOnly).unwrap();
        assert!(
            events
                .drain_pending_snapshot()
                .iter()
                .any(|event| matches!(&event.kind,
            event_bus::EventKind::Diagnostic(d) if d.code == "lane_delivery_stopped"))
        );
        assert_eq!(
            runtime.inspect_agent(run).unwrap().phase,
            AgentRunPhase::Waiting
        );
        runtime.resume_chat(run, RunConfig::default()).unwrap();
        // Duplicate scheduling requests coalesce into one new admission.
        runtime.resume_chat(run, RunConfig::default()).unwrap();
        assert!(
            runtime
                .resume_intents()
                .unwrap()
                .iter()
                .find(|intent| intent.run_id == run)
                .unwrap()
                .resume_requested
        );
        match revoke {
            "stop" => runtime.stop(run, StopScope::SelfOnly).unwrap(),
            "cancel" => runtime.cancel(run).unwrap(),
            _ => {}
        }
        assert_eq!(
            runtime.wait(run).await.unwrap(),
            if revoke == "cancel" {
                AgentRunPhase::Error
            } else {
                AgentRunPhase::Stopped
            }
        );
        let new = runtime.execution_snapshot(run).unwrap();
        assert_eq!(
            !Arc::ptr_eq(&old, &new),
            revoke == "continue",
            "Continue was discarded or a revoked request restarted: {revoke}"
        );
        assert!(
            !runtime
                .resume_intents()
                .unwrap()
                .iter()
                .find(|intent| intent.run_id == run)
                .unwrap()
                .resume_requested
        );
        if revoke == "late-cancel" {
            let pending = events.drain_pending_snapshot();
            assert!(pending.iter().any(|event| matches!(&event.kind,
                event_bus::EventKind::Diagnostic(d) if d.code == "chat_resume_failed")));
            assert!(!pending.iter().any(|event| matches!(&event.kind,
                event_bus::EventKind::Diagnostic(d) if d.code == "lane_delivery_resumed")));
        }
        if revoke == "continue" {
            loop {
                if matches!(events.recv().await.unwrap().kind,
                    event_bus::EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to: AgentRunPhase::Waiting, .. }) if run_id == run.to_string())
                {
                    break;
                }
            }
        }
        let descendants = runtime.live_descendants(run);
        runtime.stop(run, StopScope::Subtree).unwrap();
        runtime.wait(run).await.unwrap();
        for child in descendants {
            runtime.wait(child).await.unwrap();
        }
    }
}

#[tokio::test]
async fn deferred_continue_save_failure_is_not_accepted() {
    for admission in [false, true] {
        deferred_continue_save_failure_is_not_accepted_with_admission(admission).await;
    }
}

async fn deferred_continue_save_failure_is_not_accepted_with_admission(admission: bool) {
    let fixture = Fixture::for_s2(admission);
    let runtime = &fixture.runtime;
    let (run, _) = waiting_chat(runtime).await;
    let old = runtime.execution_snapshot(run).unwrap();
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3")).unwrap().execute_batch(
        "CREATE TRIGGER reject_deferred_resume BEFORE UPDATE ON resume_intents WHEN json_extract(NEW.payload, '$.resume_requested')=1 BEGIN SELECT RAISE(ABORT, 'deferred resume rejected'); END;"
    ).unwrap();
    assert!(runtime.resume_chat(run, RunConfig::default()).is_err());
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Stopped);
    assert!(Arc::ptr_eq(&old, &runtime.execution_snapshot(run).unwrap()));
    let descendants = runtime.live_descendants(run);
    runtime.stop(run, StopScope::Subtree).unwrap();
    for child in descendants {
        runtime.wait(child).await.unwrap();
    }
}

#[tokio::test]
async fn continue_during_hard_cancel_does_not_resume_lane_delivery() {
    for admission in [false, true] {
        continue_during_hard_cancel_does_not_resume_lane_delivery_with_admission(admission).await;
    }
}

async fn continue_during_hard_cancel_does_not_resume_lane_delivery_with_admission(admission: bool) {
    let fixture = Fixture::for_s2(admission);
    let runtime = &fixture.runtime;
    let (run, mut events) = waiting_chat(runtime).await;
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    assert!(runtime.graceful_stop_requested(run));
    runtime.cancel(run).unwrap();
    assert!(!runtime.graceful_stop_requested(run));
    assert!(matches!(
        runtime.resume_chat(run, RunConfig::default()),
        Err(RuntimeError::RunTerminated { .. })
    ));
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Error);
    assert!(!events.drain_pending_snapshot().iter().any(|event| matches!(&event.kind, event_bus::EventKind::Diagnostic(d) if d.code == "lane_delivery_resumed")));
    let descendants = runtime.live_descendants(run);
    runtime.stop(run, StopScope::Subtree).unwrap();
    for child in descendants {
        runtime.wait(child).await.unwrap();
    }
}

// Only used on Tokio's current-thread runtime. Once Waiting is observed,
// there is no yield from Stop through acceptance and installation of the hooks.
async fn deferred_retirement_fixture(
    fixture: &Fixture,
) -> (RunId, event_bus::EventReceiver, rusqlite::Connection) {
    let runtime = &fixture.runtime;
    let (run, mut events) = waiting_chat(runtime).await;
    events.drain_pending_snapshot();
    let old = runtime
        .execution_snapshot(run)
        .unwrap()
        .publication()
        .incarnation();
    let conn = rusqlite::Connection::open(fixture._dir.path().join("goal.sqlite3")).unwrap();
    install_retirement_failure(&conn, run, &old);
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    runtime.resume_chat(run, RunConfig::default()).unwrap();
    let intent = stored_intent(runtime, run);
    assert!(intent.resume_requested && intent.active, "{intent:?}");
    assert_eq!(intent.incarnation, old);
    (run, events, conn)
}

fn stored_intent(runtime: &AgentRuntime, run: RunId) -> crate::quiesce::ResumeIntent {
    runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap()
}

// A terminal phase on the same run ID only proves publication, not that the
// relay's deferred replay has returned. Join the original task, even if replay
// has already installed a different task under the same run ID.
fn take_stopping_task(runtime: &AgentRuntime, run: RunId) -> tokio::task::JoinHandle<()> {
    lock_runs(&runtime.shared.runs)
        .get_mut(&run)
        .unwrap()
        ._join
        .take()
        .unwrap()
}

fn assert_stop_retirement_failed(runtime: &AgentRuntime, run: RunId, old: &str) {
    assert_eq!(
        runtime.inspect_agent(run).unwrap().phase,
        AgentRunPhase::Waiting
    );
    let intent = stored_intent(runtime, run);
    assert_eq!(intent.incarnation, old);
    assert!(intent.active && intent.resume_requested, "{intent:?}");
    assert!(matches!(
        runtime.quiesce_state(),
        QuiesceState::Failed { .. }
    ));
}

async fn finish_failed_retirement<T: Send + 'static>(
    fixture: &Fixture,
    run: RunId,
    before_publish: impl FnOnce(&AgentRuntime) -> T + Send + 'static,
) -> (SnapshotBundle, QuiesceState, T) {
    let runtime = &fixture.runtime;
    let execution = runtime.execution_snapshot(run).unwrap();
    let old = execution.publication().incarnation();
    let (failed, mut failure) = tokio::sync::oneshot::channel();
    let hooked = runtime.clone();
    runtime.on_execution(HookPoint::TerminalIntentRetired, &execution, move || {
        assert_stop_retirement_failed(&hooked, run, &old);
        let bundle = hooked
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_bundle(run)
            .unwrap()
            .unwrap();
        assert!(bundle.record.restorable);
        let captured = (bundle, hooked.quiesce_state(), before_publish(&hooked));
        assert!(failed.send(captured).is_ok());
    });
    take_stopping_task(runtime, run).await.unwrap();
    failure
        .try_recv()
        .expect("the stopping task passed TerminalIntentRetired")
}

fn assert_no_deferred_launch(events: &mut event_bus::EventReceiver, run: RunId) -> Vec<String> {
    let observed = events.drain_pending_snapshot();
    assert_eq!(restored_events(&observed, run), 0);
    assert!(!observed.iter().any(|event| matches!(&event.kind,
        EventKind::Diagnostic(d) if d.code == "lane_delivery_resumed")));
    observed
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(d) if d.code == "chat_resume_failed" => Some(d.detail),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn deferred_continue_retries_retirement_after_storage_recovers() {
    for duplicate in [false, true] {
        let fixture = Fixture::for_s2(duplicate);
        let runtime = &fixture.runtime;
        let (run, mut events, conn) = deferred_retirement_fixture(&fixture).await;
        let execution = runtime.execution_snapshot(run).unwrap();
        if duplicate {
            runtime.resume_chat(run, RunConfig::default()).unwrap();
        }
        let (_, failed, ()) =
            finish_failed_retirement(&fixture, run, move |_| allow_retirement(&conn)).await;
        runtime.wait_admission(run).await.unwrap();
        assert_eq!(restored_events(&events.drain_pending_snapshot(), run), 1);
        waiting(runtime, run).await;
        let new = runtime.execution_snapshot(run).unwrap();
        assert!(!Arc::ptr_eq(&execution, &new));
        let intent = stored_intent(runtime, run);
        assert_eq!(intent.incarnation, new.publication().incarnation());
        assert!(intent.active && !intent.resume_requested);
        assert_eq!(runtime.quiesce_state(), failed);
        runtime.stop(run, StopScope::SelfOnly).unwrap();
        runtime.wait(run).await.unwrap();
    }
}

#[derive(Clone, Copy, Debug)]
enum Revoke {
    Stop,
    Cancel,
    LateCancel,
    ReplaceExecution,
}

#[tokio::test]
async fn deferred_continue_does_not_retire_after_revocation() {
    for revoke in [
        Revoke::Stop,
        Revoke::Cancel,
        Revoke::LateCancel,
        Revoke::ReplaceExecution,
    ] {
        let fixture = Fixture::new();
        let runtime = &fixture.runtime;
        let (run, mut events, conn) = deferred_retirement_fixture(&fixture).await;
        let execution = runtime.execution_snapshot(run).unwrap();
        let old = execution.publication().incarnation();
        if matches!(revoke, Revoke::LateCancel | Revoke::ReplaceExecution) {
            let hooked = runtime.clone();
            runtime.on_execution(
                HookPoint::RootRestoreValidated,
                &execution,
                move || match revoke {
                    Revoke::LateCancel => hooked.cancel(run).unwrap(),
                    Revoke::ReplaceExecution => {
                        // Replace the live execution index but leave the old
                        // published terminal entry available as a retirement target.
                        hooked
                            .shared
                            .spawn_intents
                            .lock()
                            .unwrap()
                            .get_mut(&run)
                            .unwrap()
                            .execution = Some(ExecutionControl::new(false));
                    }
                    _ => unreachable!(),
                },
            );
        }
        let (bundle, failed, ()) = finish_failed_retirement(&fixture, run, move |hooked| {
            allow_retirement(&conn);
            match revoke {
                Revoke::Stop => hooked.stop(run, StopScope::SelfOnly).unwrap(),
                Revoke::Cancel => hooked.cancel(run).unwrap(),
                Revoke::LateCancel | Revoke::ReplaceExecution => {}
            }
        })
        .await;
        let intent = stored_intent(runtime, run);
        assert_eq!(intent.incarnation, old, "{revoke:?}");
        assert!(
            intent.active,
            "a revoked request retired the intent: {revoke:?}"
        );
        assert_eq!(
            store(&fixture).restore_bundle(run).unwrap().unwrap(),
            bundle
        );
        assert!(
            store(&fixture)
                .handle
                .lane_delivery_destination("stop-pending".into())
                .unwrap()
                .unwrap()
                .stopped
        );
        let diagnostics = assert_no_deferred_launch(&mut events, run);
        if matches!(revoke, Revoke::LateCancel | Revoke::ReplaceExecution) {
            assert_eq!(
                diagnostics,
                [RuntimeError::RunTerminated {
                    run_id: run.to_string()
                }
                .to_string()]
            );
        } else {
            assert!(diagnostics.is_empty(), "{revoke:?}: {diagnostics:?}");
        }
        assert_eq!(runtime.quiesce_state(), failed);
        if matches!(revoke, Revoke::LateCancel) {
            // Revocation fenced the old request, not a newly observed Continue.
            runtime.resume_chat(run, RunConfig::default()).unwrap();
            waiting(runtime, run).await;
            assert!(!Arc::ptr_eq(
                &execution,
                &runtime.execution_snapshot(run).unwrap()
            ));
            assert_eq!(restored_events(&events.drain_pending_snapshot(), run), 1);
            runtime.stop(run, StopScope::SelfOnly).unwrap();
            runtime.wait(run).await.unwrap();
        }
    }
}

#[tokio::test]
async fn deferred_continue_reports_persistent_disk_full_once_without_rearming() {
    let fixture = Fixture::new();
    let runtime = &fixture.runtime;
    let (run, mut events, conn) = deferred_retirement_fixture(&fixture).await;
    let saved_input = move |runtime: &AgentRuntime| {
        runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .with_database(|db| {
                let run = run.to_string();
                Ok((
                    db.resume_intent(&run)?,
                    db.host_input_receipts_for_run(&run)?,
                    db.review_evidence_for_target(&run)?,
                ))
            })
            .unwrap()
    };
    let (bundle, failed, input) = finish_failed_retirement(&fixture, run, saved_input).await;
    let diagnostics = assert_no_deferred_launch(&mut events, run);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(
        diagnostics[0].contains("database or disk is full"),
        "{diagnostics:?}"
    );
    assert!(runtime.accepted_chat_resumes().is_empty());

    allow_retirement(&conn);
    runtime.resume_deferred_chat(run);
    assert!(assert_no_deferred_launch(&mut events, run).is_empty());
    assert_eq!(saved_input(runtime), input);
    assert_eq!(
        store(&fixture).restore_bundle(run).unwrap().unwrap(),
        bundle
    );
    assert_eq!(runtime.quiesce_state(), failed);
}

#[tokio::test]
async fn deferred_continue_does_not_touch_a_replacement_intent_or_snapshot() {
    for adopt_locally in [false, true] {
        let fixture = Fixture::new();
        let runtime = &fixture.runtime;
        let (run, mut events, conn) = deferred_retirement_fixture(&fixture).await;
        let handle = fixture.storage.handle();
        let persisted = move |runtime: &AgentRuntime| {
            runtime
                .shared
                .run_store
                .get()
                .unwrap()
                .with_database(|db| {
                    let run = run.to_string();
                    Ok((
                        db.resume_intent(&run)?.unwrap(),
                        db.resume_intent_revision(&run)?,
                    ))
                })
                .unwrap()
        };
        let (bundle, failed, successor) = finish_failed_retirement(&fixture, run, move |hooked| {
            allow_retirement(&conn);
            let mut successor = stored_intent(hooked, run);
            let old = std::mem::replace(
                &mut successor.incarnation,
                hooked.reserve_run_id().to_string(),
            );
            handle
                .save_resume_intent(
                    storage::resume_intent::ResumeIntentRecord {
                        run_id: run.to_string(),
                        incarnation: successor.incarnation.clone(),
                        payload: serde_json::to_string(&successor).unwrap(),
                    },
                    Some(old),
                )
                .unwrap();
            if adopt_locally {
                // No matching pending retirement, but an active local intent
                // remains, so a no-op retirement result cannot authorize restore.
                hooked.shared.quiesce.adopt([successor], true);
            }
            persisted(hooked)
        })
        .await;
        let diagnostics = assert_no_deferred_launch(&mut events, run);
        let reason = if adopt_locally {
            "durable intent is still active"
        } else {
            "stale resume intent incarnation"
        };
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].contains(reason), "{diagnostics:?}");
        assert_eq!(persisted(runtime), successor);
        assert_eq!(
            store(&fixture).restore_bundle(run).unwrap().unwrap(),
            bundle
        );
        assert_eq!(runtime.quiesce_state(), failed);
    }
}
