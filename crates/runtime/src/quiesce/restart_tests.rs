use super::fixture::Fixture;
use super::*;
use crate::RuntimeError;
use crate::runtime::HookPoint;
use std::sync::{Arc, atomic::Ordering};

#[tokio::test]
async fn writer_ack_can_finish_before_restart_checks_ledger_under_quiesce() {
    let fixture = Fixture::new(0);
    let runtime = &fixture.runtime;
    let writer = fixture._storage.handle();
    let membership = writer
        .sidebar_projection_snapshot(vec!["t".into()])
        .unwrap();
    let observed = writer.observe_thread_ledger().unwrap();
    let quiesce = &runtime.shared.quiesce;
    std::thread::scope(|scope| {
        let guard = quiesce.lock();
        let (beginning, wait_to_begin) = std::sync::mpsc::channel();
        let begin = scope.spawn(move || {
            let registration = quiesce.manual_launch_gate.lock().unwrap();
            beginning.send(()).unwrap();
            runtime.begin_restart_quiesce_guarded(true, &registration, Some(&observed))
        });
        wait_to_begin.recv().unwrap();
        // A live checkpoint can hold this same runtime mutex while waiting
        // for an ACK queued behind a sidebar write on the single writer.
        writer
            .project_sidebar_threads(
                vec![storage::threads::ThreadUpsert {
                    thread_id: "t".into(),
                    archived: Some(true),
                    archive_revision: 1,
                    ..Default::default()
                }],
                membership.fence,
                true,
            )
            .unwrap();
        writer.flush_resume_intents().unwrap();
        drop(guard);
        assert!(matches!(
            begin.join().unwrap(),
            Err(RuntimeError::RestartLedgerChanged)
        ));
    });
    assert_eq!(runtime.quiesce_state(), QuiesceState::Running);
}

#[tokio::test]
async fn preflight_failure_does_not_park_or_clear_storage_health() {
    let f = Fixture::new(0);
    f.runtime.shared.quiesce.fail("existing failure");
    assert!(f.runtime.begin_restart_quiesce().is_err());
    assert!(f.runtime.shared.quiesce.running());
    let run = f.start();
    f.model.entered.notified().await;
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        f.runtime.quiesce_state(),
        QuiesceState::Failed { .. }
    ));
    f.cleanup(run).await;
}

#[tokio::test]
async fn cancelling_park_invalidates_checkpoint_before_same_execution_resumes() {
    let f = Fixture::new(0);
    let run = f.start();
    let execution = f.runtime.execution_snapshot(run).unwrap();
    let attempt = f.runtime.begin_restart_quiesce().unwrap();
    assert_eq!(
        attempt.generation(),
        f.runtime.begin_restart_quiesce().unwrap().generation()
    );
    f.runtime.wait_quiesced().await.unwrap();
    assert!(f.intent(run).checkpoint.is_some());
    assert_eq!(
        f.runtime.restart_attempt_state(&attempt),
        RestartAttemptState::Active
    );
    f.runtime.cancel_restart_quiesce(&attempt).unwrap();
    assert_eq!(
        f.runtime.restart_attempt_state(&attempt),
        RestartAttemptState::Cancelled
    );
    assert!(f.intent(run).checkpoint.is_none());
    assert!(f.intent(run).snapshot.is_some());
    assert!(std::sync::Arc::ptr_eq(
        &execution,
        &f.runtime.execution_snapshot(run).unwrap()
    ));
    f.model.entered.notified().await;
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    assert!(f.runtime.cancel_restart_quiesce(&attempt).is_err());
    f.cleanup(run).await;
}

#[tokio::test]
async fn failed_checkpoint_invalidation_keeps_park_and_failure_sticky() {
    let f = Fixture::new(0);
    let run = f.start();
    let attempt = f.runtime.begin_restart_quiesce().unwrap();
    f.runtime.wait_quiesced().await.unwrap();
    *f.runtime.shared.quiesce.fault.lock().unwrap() = Some(StorageStep::Save);
    assert!(f.runtime.cancel_restart_quiesce(&attempt).is_err());
    assert!(!f.runtime.shared.quiesce.running());
    assert_eq!(
        f.runtime.restart_attempt_state(&attempt),
        RestartAttemptState::Failed
    );
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
    assert!(f.runtime.begin_restart_quiesce().is_err());
    assert!(f.runtime.cancel_restart_quiesce(&attempt).is_err());
    f.cleanup(run).await;
}

#[tokio::test]
async fn capturing_rejects_stop_without_receipt_but_failed_closed_allows_terminal_only() {
    struct ForwardStop(std::sync::atomic::AtomicUsize);
    impl StopBoundary for ForwardStop {
        fn stop(&self, delivery: StopDelivery<'_>) -> Result<(), RuntimeError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            delivery.deliver()
        }
    }
    for installed in [false, true] {
        let boundary = Arc::new(ForwardStop(Default::default()));

        let f = Fixture::new(0);
        if installed {
            f.runtime.install_stop_boundary(boundary.clone()).unwrap();
            assert!(f.runtime.install_stop_boundary(boundary.clone()).is_err());
        }
        let target = f.start();
        let other = f.start();
        let attempt = f.runtime.begin_restart_quiesce().unwrap();
        let fence = f.runtime.fence_dispatch_restart().await.unwrap();
        f.runtime.drain_dispatch_tails(&fence).await.unwrap();
        f.runtime.begin_recovery_capture(&fence).unwrap();
        let before = f.intent(target);
        assert!(matches!(
            f.runtime.stop(target, crate::StopScope::SelfOnly),
            Err(RuntimeError::RestartBusy)
        ));
        assert_eq!(f.intent(target), before);
        assert!(f.runtime.shared.dispatch_tails.capture_valid());
        f.runtime
            .shared
            .quiesce
            .fail("independent post-capture failure");
        f.runtime.stop(target, crate::StopScope::SelfOnly).unwrap();
        f.runtime.wait(target).await.unwrap();
        assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
        assert!(!f.runtime.shared.quiesce.running());
        assert!(f.intent(other).checkpoint.is_some());
        assert!(f.runtime.cancel_restart_quiesce(&attempt).is_err());
        assert!(!f.runtime.shared.dispatch_tails.capture_valid());
        assert!(f.runtime.recovery_plan().is_err());
        assert!(f.runtime.begin_recovery_capture(&fence).is_err());
        assert!(f.runtime.save_recovery_graph("invalidated", &[]).is_err());
        f.cleanup(other).await;

        assert_eq!(
            boundary.0.load(Ordering::SeqCst),
            if installed { 2 } else { 0 }
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sealed_stop_registers_terminal_tail_and_next_attempt_drains_it() {
    let f = Fixture::new(0);
    let run = f.start();
    f.runtime.begin_restart_quiesce().unwrap();
    let fence = f.runtime.fence_dispatch_restart().await.unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    let execution = f.runtime.execution_snapshot(run).unwrap();
    let reached = std::sync::Arc::new(tokio::sync::Notify::new());
    let notify = reached.clone();
    let (release, held) = std::sync::mpsc::channel();
    f.runtime
        .on_execution(HookPoint::TerminalRegistered, &execution, move || {
            notify.notify_one();
            held.recv().unwrap();
        });
    f.runtime.stop(run, crate::StopScope::SelfOnly).unwrap();
    reached.notified().await;
    assert!(f.runtime.validate_restart_dispatch_fence(&fence).is_err());
    assert_eq!(f.runtime.quiesce_state(), QuiesceState::Running);
    let next = f.runtime.fence_dispatch_restart().await.unwrap();
    let drain = f.runtime.drain_dispatch_tails(&next);
    tokio::pin!(drain);
    assert!(futures_util::poll!(&mut drain).is_pending());
    release.send(()).unwrap();
    drain.await.unwrap();
    assert_eq!(
        f.runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn sealed_shutdown_never_grants_a_turn_resume() {
    let f = Fixture::new(0);
    let run = f.start();
    let restart = f.runtime.fence_dispatch_restart().await.unwrap();
    f.runtime.drain_dispatch_tails(&restart).await.unwrap();
    let shutdown = f
        .runtime
        .fence_dispatch_shutdown(|| async { Ok::<_, String>(()) })
        .await
        .unwrap();
    f.runtime.drain_dispatch_tails(&shutdown).await.unwrap();
    assert_eq!(
        f.runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn accepted_input_invalidates_the_current_ack_before_a_new_seal() {
    let f = Fixture::new(0);
    let run = f.start();
    let attempt = f.runtime.begin_restart_quiesce().unwrap();
    f.runtime.wait_quiesced().await.unwrap();
    let incarnation = f.intent(run).incarnation;
    assert!(f.runtime.shared.quiesce.acknowledged(run, &incarnation));
    f.runtime
        .queue_intent_input(
            run,
            DurableInput {
                id: "during-park".into(),
                text: "new input".into(),
                trusted_user: true,
                model_preference_update: crate::ModelPreferenceUpdate::Keep,
            },
        )
        .unwrap();
    assert!(!f.runtime.shared.quiesce.acknowledged(run, &incarnation));
    assert!(!f.runtime.complete_restart_safe_points().unwrap());
    f.runtime.wait_quiesced().await.unwrap();
    assert!(f.runtime.shared.quiesce.acknowledged(run, &incarnation));
    f.runtime.cancel_restart_quiesce(&attempt).unwrap();
    f.cleanup(run).await;
}

#[tokio::test]
async fn stop_before_sealing_keeps_attempt_and_other_parked_execution() {
    let f = Fixture::new(0);
    let target = f.start();
    f.model.entered.notified().await;
    let other = f.start();
    let attempt = f.runtime.begin_restart_quiesce().unwrap();
    let mut changes = f.runtime.subscribe_restart_state();
    while f.intent(other).checkpoint.is_none() {
        changes.changed().await.unwrap();
    }
    f.runtime.stop(target, crate::StopScope::SelfOnly).unwrap();
    f.runtime.wait(target).await.unwrap();
    assert_eq!(
        attempt.generation(),
        f.runtime.begin_restart_quiesce().unwrap().generation()
    );
    f.runtime.wait_quiesced().await.unwrap();
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 1);
    assert!(f.intent(other).checkpoint.is_some());
    f.runtime.cancel_restart_quiesce(&attempt).unwrap();
    f.model.entered.notified().await;
    f.cleanup(other).await;
}

#[tokio::test]
async fn storage_health_failed_before_request_does_not_gate_manual_chat_resume() {
    let f = Fixture::new(0);
    let run = f.start();
    f.model.entered.notified().await;
    f.runtime.stop(run, crate::StopScope::SelfOnly).unwrap();
    f.runtime.wait(run).await.unwrap();
    f.runtime.shared.quiesce.fail("previous storage failure");
    let failed = f.runtime.quiesce_state();
    assert!(f.runtime.begin_restart_quiesce().is_err());
    assert!(f.runtime.shared.quiesce.running());
    f.runtime
        .resume_chat(run, crate::RunConfig::default())
        .unwrap();
    f.model.entered.notified().await;
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 2);
    assert_eq!(f.runtime.quiesce_state(), failed);
    assert!(f.runtime.shared.quiesce.running());
    f.cleanup(run).await;
}

#[tokio::test]
async fn cancelled_restart_waiter_cannot_acquire_the_next_attempts_fence() {
    let f = Fixture::new(0);
    let run = f.start();
    f.model.entered.notified().await;
    let a = f.runtime.begin_restart_quiesce().unwrap();
    let old = f.runtime.fence_dispatch_restart();
    tokio::pin!(old);
    assert!(futures_util::poll!(&mut old).is_pending());
    f.runtime.cancel_restart_quiesce(&a).unwrap();
    let b = f.runtime.begin_restart_quiesce().unwrap();
    assert_ne!(a.generation(), b.generation());
    // Deliberately do not poll A again until B has checkpointed.
    f.model.release.add_permits(1);
    let current = f.runtime.fence_dispatch_restart().await.unwrap();
    assert!(old.await.is_err());
    f.runtime.validate_restart_dispatch_fence(&current).unwrap();
    f.runtime.drain_dispatch_tails(&current).await.unwrap();
    f.runtime.cancel_restart_quiesce(&b).unwrap();
    f.cleanup(run).await;
}

#[tokio::test]
async fn bound_attempt_rejects_replacement_before_first_poll_and_during_wait() {
    for poll_first in [false, true] {
        let f = Fixture::new(0);
        let run = f.start();
        f.model.entered.notified().await;
        let first = f.runtime.begin_restart_quiesce().unwrap();
        let mut old = Box::pin(f.runtime.fence_dispatch_restart_attempt(&first));
        if poll_first {
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(old.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
        }
        f.runtime.cancel_restart_quiesce(&first).unwrap();
        let second = f.runtime.begin_restart_quiesce().unwrap();
        assert!(old.await.is_err());
        f.model.release.add_permits(1);
        let fence = f
            .runtime
            .fence_dispatch_restart_attempt(&second)
            .await
            .unwrap();
        f.runtime.drain_dispatch_tails(&fence).await.unwrap();
        f.runtime.cancel_restart_quiesce(&second).unwrap();
        f.cleanup(run).await;
    }
}
#[tokio::test]
async fn sealing_marker_binds_owner_and_stop_before_drain_invalidates_fence() {
    let f = Fixture::new(0);
    let other = Fixture::new(0);
    let foreign = other.runtime.begin_restart_quiesce().unwrap();
    assert!(f.runtime.begin_restart_sealing(&foreign).is_err());
    let run = f.start();
    let attempt = f.runtime.begin_restart_quiesce().unwrap();
    let fence = f
        .runtime
        .fence_dispatch_restart_attempt(&attempt)
        .await
        .unwrap();
    f.runtime.begin_restart_sealing(&attempt).unwrap();
    let changes = f.runtime.subscribe_restart_state();
    f.runtime.begin_restart_sealing(&attempt).unwrap();
    assert!(!changes.has_changed().unwrap());
    // Host permit gate is closed, but runtime tail drain has not been polled.
    f.runtime.stop(run, crate::StopScope::SelfOnly).unwrap();
    f.runtime.wait(run).await.unwrap();
    assert!(f.runtime.drain_dispatch_tails(&fence).await.is_err());
    assert!(f.runtime.begin_restart_sealing(&attempt).is_err());
    let next = f.runtime.begin_restart_quiesce().unwrap();
    let fence = f
        .runtime
        .fence_dispatch_restart_attempt(&next)
        .await
        .unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    f.runtime.cancel_restart_quiesce(&next).unwrap();
    other.runtime.cancel_restart_quiesce(&foreign).unwrap();
}

#[tokio::test]
async fn host_failure_is_attempt_bound_and_preserves_the_first_diagnosis() {
    let f = Fixture::new(0);
    let a = f.runtime.begin_restart_quiesce().unwrap();
    f.runtime.cancel_restart_quiesce(&a).unwrap();
    let b = f.runtime.begin_restart_quiesce().unwrap();
    assert!(f.runtime.fail_restart_attempt(&a, "old failure").is_err());
    assert!(!matches!(
        f.runtime.quiesce_state(),
        QuiesceState::Failed { .. }
    ));
    f.runtime.begin_restart_sealing(&b).unwrap();
    f.runtime
        .fail_restart_attempt(&b, "host drain failed")
        .unwrap();
    f.runtime
        .fail_restart_attempt(&b, "replacement diagnosis")
        .unwrap();
    assert_eq!(
        f.runtime.quiesce_state(),
        QuiesceState::Failed {
            reason: "host drain failed".into()
        }
    );
    assert!(f.runtime.cancel_restart_quiesce(&b).is_err());
}
