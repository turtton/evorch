//! A root that an automatic wake restarted and that ended in `Error` again carries a memory-only
//! mark until a Stop completes (#1863). Every race has an explicit barrier or a terminal event.
use super::*;
use crate::RunRestoreFailure;

/// A lead that a lane delivery woke and whose model call failed: its incarnation `I1`.
async fn failed_wake(
    f: &mut Fixture,
    key: &str,
) -> (RunId, Arc<Host>, crate::lanes::LaneOpened, String) {
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, key).await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    f.model.fail_next.store(true, Ordering::SeqCst);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    assert_eq!(f.runtime.wait(lead).await.unwrap(), AgentRunPhase::Error);
    let incarnation = f
        .runtime
        .automatic_wake_failure(lead)
        .expect("the failed automatic wake is marked");
    (lead, host, lane, incarnation)
}

fn shown(f: &Fixture, run: RunId) -> Option<String> {
    f.runtime
        .list_agents()
        .into_iter()
        .find(|agent| agent.run_id == run)
        .and_then(|agent| agent.automatic_wake_failure)
}

fn started(f: &mut Fixture, run: RunId) -> bool {
    f.events.drain_pending_snapshot().iter().any(|event| {
        matches!(
            &event.kind,
            EventKind::Lifecycle(LifecycleEvent::AgentRunStarted { run_id, .. })
                if *run_id == run.to_string()
        )
    })
}

/// Waits for the registration of a new execution of `run`.
async fn execution_started(f: &mut Fixture, run: RunId) {
    loop {
        let event = f.events.recv().await.unwrap();
        if matches!(
            &event.kind,
            EventKind::Lifecycle(LifecycleEvent::AgentRunStarted { run_id, .. })
                if *run_id == run.to_string()
        ) {
            return;
        }
    }
}

fn is_stopped_by_operator(result: Result<RunId, RuntimeError>) -> bool {
    matches!(
        result,
        Err(RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::StoppedByOperator,
            ..
        })
    )
}

fn destination_stopped(f: &Fixture) -> bool {
    f.storage
        .handle()
        .lane_delivery_destination("delivery-lead".into())
        .unwrap()
        .unwrap()
        .stopped
}

#[tokio::test]
async fn the_mark_follows_the_current_registered_execution() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "values").await;
    // A turn the user started that fails is no automatic wake.
    f.model.fail_next.store(true, Ordering::SeqCst);
    f.runtime.send_message(lead, "manual".into()).unwrap();
    assert_eq!(f.runtime.wait(lead).await.unwrap(), AgentRunPhase::Error);
    assert_eq!(f.runtime.automatic_wake_failure(lead), None);
    assert_eq!(shown(&f, lead), None);
    f.model.finish.store(true, Ordering::SeqCst);
    f.runtime
        .resume_chat(lead, host.target.authority.clone())
        .unwrap();
    f.runtime.wait_admission(lead).await.unwrap();
    assert_eq!(f.runtime.wait(lead).await.unwrap(), AgentRunPhase::Done);

    f.report(&lane, Some(1), LaneStatus::Ready);
    f.model.fail_next.store(true, Ordering::SeqCst);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    assert_eq!(f.runtime.wait(lead).await.unwrap(), AgentRunPhase::Error);
    let first = f.runtime.automatic_wake_failure(lead).expect("marked");
    assert_eq!(shown(&f, lead), Some(first.clone()));

    // The next wake is a new execution: no mark while it runs, a new one when it fails.
    f.events = f.runtime.shared.bus.subscribe();
    let (release, pending) = tokio::sync::oneshot::channel();
    *f.model.fail_after.lock().unwrap() = Some(pending);
    f.model.fail_next.store(true, Ordering::SeqCst);
    f.report(&lane, Some(2), LaneStatus::Ready);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    execution_started(&mut f, lead).await;
    assert_eq!(f.runtime.automatic_wake_failure(lead), None);
    assert_eq!(shown(&f, lead), None);
    release.send(()).unwrap();
    assert_eq!(f.runtime.wait(lead).await.unwrap(), AgentRunPhase::Error);
    let second = f
        .runtime
        .automatic_wake_failure(lead)
        .expect("marked again");
    assert_ne!(first, second, "the mark names the execution it was set on");
    assert_eq!(shown(&f, lead), Some(second));
}

#[tokio::test]
async fn a_child_run_and_an_automatic_wake_that_finishes_carry_no_mark() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "done").await;
    f.finish(lead).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    assert_eq!(f.runtime.wait(lead).await.unwrap(), AgentRunPhase::Done);
    assert_eq!(f.runtime.automatic_wake_failure(lead), None);

    f.model.fail_next.store(true, Ordering::SeqCst);
    let child = f
        .runtime
        .delegate_background_as_child(lead, Role::Worker, "child", RunConfig::default())
        .unwrap();
    assert_eq!(f.runtime.wait(child).await.unwrap(), AgentRunPhase::Error);
    f.runtime.mark_automatic_wake_for_test(child);
    assert_eq!(f.runtime.automatic_wake_failure(child), None);
    assert_eq!(shown(&f, child), None);
}

#[tokio::test]
async fn an_undecided_admission_is_shown_but_never_accepted_even_when_cancel_was_asked() {
    let mut f = Fixture::new();
    f.model.admission_required.store(true, Ordering::SeqCst);
    let (lead, host, _, first) = failed_wake(&mut f, "undecided").await;
    let (release, hold) = tokio::sync::oneshot::channel();
    *f.model.hold_admission.lock().unwrap() = Some(hold);
    // The manual resume is admitted but its result is not decided yet.
    f.runtime
        .resume_chat(lead, host.target.authority.clone())
        .unwrap();
    assert_eq!(f.runtime.automatic_wake_failure(lead), None);
    // The mark of the registered execution is still shown (the entry is unchanged) ...
    assert_eq!(shown(&f, lead), Some(first));
    // ... and a cancel request that has no result yet changes neither.
    f.runtime.cancel(lead).unwrap();
    assert_eq!(f.runtime.automatic_wake_failure(lead), None);
    release.send(()).unwrap();
    f.runtime.wait_admission(lead).await.ok();
    f.runtime.wait(lead).await.ok();
    assert_eq!(
        f.runtime.automatic_wake_failure(lead),
        shown(&f, lead),
        "once decided, the acceptance read follows the registered entry again"
    );
}

#[tokio::test]
async fn a_failed_stop_keeps_the_mark_and_the_retry_completes() {
    let mut f = Fixture::new();
    let (lead, _, _, first) = failed_wake(&mut f, "retry").await;
    // The delivery destination row exists after the drive; refuse its persistent Stop once.
    f.sql(
        "CREATE TRIGGER fail_stop BEFORE UPDATE ON lane_delivery_destinations WHEN NEW.stopped=1 BEGIN SELECT RAISE(FAIL,'injected'); END;",
    );
    assert!(f.runtime.stop(lead, crate::StopScope::SelfOnly).is_err());
    assert_eq!(f.runtime.automatic_wake_failure(lead), Some(first));
    assert!(f.runtime.operator_stopped(lead));
    f.sql("DROP TRIGGER fail_stop");
    f.runtime.stop(lead, crate::StopScope::SelfOnly).unwrap();
    assert_eq!(f.runtime.automatic_wake_failure(lead), None);
    assert!(destination_stopped(&f));
}

#[tokio::test]
async fn a_stop_of_the_failed_wake_keeps_every_later_wake_away() {
    let mut f = Fixture::new();
    let (lead, host, lane, _) = failed_wake(&mut f, "stop").await;
    f.runtime
        .create_thread_goal("delivery-lead", lead, "goal".into(), vec!["c".into()])
        .unwrap();
    let reviewer = f.runtime.reserve_run_id();
    f.model.block_next.store(true, Ordering::SeqCst);
    f.runtime
        .spawn_goal_reviewer(lead, reviewer, "review".into(), RunConfig::default());
    f.runtime.set_test_goal_reviewer(lead, reviewer);
    f.model.blocked.notified().await;

    f.events = f.runtime.shared.bus.subscribe();
    f.runtime.stop(lead, crate::StopScope::SelfOnly).unwrap();

    assert_eq!(f.runtime.automatic_wake_failure(lead), None);
    assert_eq!(shown(&f, lead), None);
    assert!(f.runtime.operator_stopped(lead));
    assert!(destination_stopped(&f));
    assert!(f.runtime.goal_for_root(lead).unwrap().work_stopped);
    // The reviewer blocked on its model call is ended by the same Stop.
    let ended = f.runtime.wait(reviewer).await.unwrap();
    assert!(
        !matches!(ended, AgentRunPhase::Running | AgentRunPhase::Pending),
        "{ended:?}"
    );
    assert!(is_stopped_by_operator(
        f.runtime.wake_chat(lead, host.target.authority.clone())
    ));
    f.report(&lane, Some(2), LaneStatus::Ready);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::Stopped)
    );
    assert!(!started(&mut f, lead), "nothing woke the stopped root");

    // The terminal dispatch lease is not left behind: a restart can still seal.
    let attempt = f.runtime.begin_restart_quiesce().unwrap();
    f.runtime.begin_restart_sealing(&attempt).unwrap();
    f.runtime.cancel_restart_quiesce(&attempt).unwrap();

    // Only the user lifts the stop, and the new execution carries no mark.
    // The execution the resume registered is read by its own incarnation: the run id is also
    // the one a later wake of the lead (its goal, its pending report) would register again.
    // The resume schedules no delivery of its own (MANUAL_SOURCES), so nothing else replaces the
    // execution it registered before it is read.
    super::integration::MANUAL_SOURCES
        .scope((), async {
            f.runtime
                .resume_chat(lead, host.target.authority.clone())
                .unwrap();
            let resumed = f.runtime.execution_snapshot(lead).unwrap();
            assert!(
                !resumed.is_automatic_wake(),
                "a manual resume carries no mark"
            );
            let incarnation = resumed.publication().incarnation();
            assert!(
                f.runtime
                    .wait_incarnation(lead, &incarnation)
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(!resumed.is_automatic_wake());
        })
        .await;
    assert!(!f.runtime.operator_stopped(lead));
}

#[tokio::test]
async fn stopping_a_running_automatic_wake_leaves_no_mark_whichever_comes_first() {
    // (a) The Stop lands while the woken run is still Running: the mark goes before the run
    // can publish its Error.
    let mut f = Fixture::new();
    let (lead, _host, lane, _) = failed_wake(&mut f, "running").await;
    f.events = f.runtime.shared.bus.subscribe();
    f.model.block_next.store(true, Ordering::SeqCst);
    f.report(&lane, Some(2), LaneStatus::Ready);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.model.blocked.notified().await;
    f.runtime.mark_automatic_wake_for_test(lead);
    f.runtime.stop(lead, crate::StopScope::SelfOnly).unwrap();
    assert!(
        !f.runtime
            .execution_snapshot(lead)
            .unwrap()
            .is_automatic_wake(),
        "the Stop cleared the mark before the run ended"
    );
    assert_eq!(f.runtime.wait(lead).await.unwrap(), AgentRunPhase::Stopped);
    assert_eq!(f.runtime.automatic_wake_failure(lead), None);
    assert_eq!(shown(&f, lead), None);
}

#[tokio::test]
async fn a_run_that_failed_before_the_stop_is_cleared_by_it() {
    // (b) The Error is published first, then an existing Stop completes.
    let mut f = Fixture::new();
    let (lead, host, lane, _) = failed_wake(&mut f, "after-error").await;
    let (release, pending) = tokio::sync::oneshot::channel();
    *f.model.fail_after.lock().unwrap() = Some(pending);
    f.model.fail_next.store(true, Ordering::SeqCst);
    f.report(&lane, Some(2), LaneStatus::Ready);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    release.send(()).unwrap();
    assert_eq!(f.runtime.wait(lead).await.unwrap(), AgentRunPhase::Error);
    assert!(f.runtime.automatic_wake_failure(lead).is_some());
    f.runtime.stop(lead, crate::StopScope::SelfOnly).unwrap();
    assert_eq!(f.runtime.automatic_wake_failure(lead), None);
    f.report(&lane, Some(3), LaneStatus::Ready);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::Stopped)
    );
    assert!(is_stopped_by_operator(
        f.runtime.wake_chat(lead, host.target.authority.clone())
    ));
}

#[tokio::test]
async fn a_diagnostic_registration_carries_no_mark() {
    let mut f = Fixture::new();
    let (lead, host, lane, _) = failed_wake(&mut f, "diagnostic").await;
    f.report(&lane, Some(2), LaneStatus::Ready);
    // The wake's durable re-registration is refused: only an Error diagnostic is registered.
    f.sql(
        "CREATE TRIGGER fail_reregister BEFORE UPDATE OF incarnation ON resume_intents WHEN NEW.incarnation <> OLD.incarnation BEGIN SELECT RAISE(ABORT,'injected re-registration failure'); END;",
    );
    let error = f
        .runtime
        .wake_chat(lead, host.target.authority.clone())
        .expect_err("the injected failure refuses the wake");
    assert!(
        error
            .to_string()
            .contains("injected re-registration failure"),
        "the intended startup failure happened: {error}"
    );
    let diagnostic = f.runtime.automatic_wake_failure(lead);
    assert_eq!(
        diagnostic, None,
        "a diagnostic Error registration is not a restarted failure"
    );
    f.sql("DROP TRIGGER fail_reregister");
}

#[tokio::test]
async fn a_refused_admission_never_gives_a_mark_to_another_execution() {
    let mut f = Fixture::new();
    f.model.admission_required.store(true, Ordering::SeqCst);
    let (lead, host, lane, first) = failed_wake(&mut f, "refused").await;
    f.report(&lane, Some(2), LaneStatus::Ready);
    f.model.fail_admission_next.store(true, Ordering::SeqCst);
    let _ = f.runtime.wake_chat(lead, host.target.authority.clone());
    let _ = f.runtime.wait_admission(lead).await;
    let marked = f.runtime.automatic_wake_failure(lead);
    assert!(
        marked.is_none() || marked == Some(first),
        "the mark is only ever the registered execution's own: {marked:?}"
    );
    assert_eq!(marked, shown(&f, lead));
}

#[tokio::test]
async fn a_wake_whose_registrations_are_both_refused_keeps_the_failed_execution_marked() {
    let mut f = Fixture::new();
    let (lead, host, lane, first) = failed_wake(&mut f, "both-refused").await;
    f.report(&lane, Some(2), LaneStatus::Ready);
    f.sql(
        "CREATE TRIGGER fail_reregister BEFORE UPDATE OF incarnation ON resume_intents WHEN NEW.incarnation <> OLD.incarnation BEGIN SELECT RAISE(ABORT,'injected re-registration failure'); END;",
    );
    let refusals = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&refusals);
    f.runtime
        .set_registration_check_hook_for_test(Some(Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Some(RuntimeError::Model {
                reason: "injected final-check refusal".into(),
            })
        })));
    let error = f
        .runtime
        .wake_chat(lead, host.target.authority.clone())
        .expect_err("both registrations are refused");
    assert!(
        error
            .to_string()
            .contains("injected re-registration failure"),
        "{error}"
    );
    assert!(
        refusals.load(Ordering::SeqCst) > 0,
        "the diagnostic registration reached the final check"
    );
    assert_eq!(f.runtime.automatic_wake_failure(lead), Some(first));
    f.runtime.set_registration_check_hook_for_test(None);
}
