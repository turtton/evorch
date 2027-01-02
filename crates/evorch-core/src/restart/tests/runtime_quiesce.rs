//! Stop, failure and generation guarantees of the runtime quiesce, observed
//! without the coordinator. `RestartCoordinator` is only constructed to install
//! the product Stop boundary. After the runtime cancels an attempt itself, the
//! helper is dropped without `cancel()`: the next `begin` takes over the paused
//! producers and the gate phase.
use super::host_quiesce::HostQuiesce;
use super::*;
use runtime::quiesce::{QuiesceState, RestartAttemptState};
use workbench_host::bootstrap::restart::CommandAccess;

#[tokio::test]
async fn a_stale_attempt_cannot_reopen_a_later_sealed_quiesce() {
    let (_dir, mut host) = boot().await;
    let gate = host.host.lock().unwrap().service().restart_gate();
    let producer = host.runtime.producer_gate();
    let accepted = producer.try_enter().unwrap();
    let quiesce = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1).unwrap();
    let mut waiter = Box::pin(quiesce.sealing());
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(waiter.as_mut().poll(cx).is_pending()))
            .await
    );
    drop(waiter);
    drop(accepted);
    quiesce.sealing().await.unwrap();
    let proof = quiesce.seal().await.unwrap();
    proof.validate(&host.runtime).unwrap();
    assert!(host.busy());
    assert!(producer.try_enter().is_none());
    let first = quiesce.attempt.clone();
    quiesce.cancel().unwrap();
    assert!(proof.validate(&host.runtime).is_err());
    assert!(producer.try_enter().is_some());

    let later = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 2).unwrap();
    assert!(later.attempt.generation() > first.generation());
    assert_eq!(
        host.runtime.restart_attempt_state(&first),
        RestartAttemptState::Superseded
    );
    assert!(host.runtime.cancel_restart_quiesce(&first).is_err());
    later.sealing().await.unwrap();
    let proof = later.seal().await.unwrap();
    proof.validate(&host.runtime).unwrap();
    assert!(producer.try_enter().is_none());
    drop(proof);
    later.cancel().unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_stop_before_sealing_stops_its_target_and_leaves_the_runtime_attempt_active() {
    for direct in [false, true] {
        let model = Arc::new(Model::default());
        let (_dir, mut host) = boot_with_model(model.clone()).await;
        let core = RestartCoordinator::new(&host);
        let gate = host.host.lock().unwrap().service().restart_gate();
        let target = idle_run(&host.runtime, runtime::Role::Worker, "Stop target").await;
        assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        let accepted = host.runtime.producer_gate().try_enter().unwrap();
        let quiesce =
            HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1).unwrap();
        let queued = host.runtime.delegate_background(
            runtime::Role::Worker,
            "must not execute while the attempt is requested".into(),
            Default::default(),
        );
        if direct {
            host.runtime.stop(target, StopScope::SelfOnly).unwrap();
        } else {
            core.stop(target, StopScope::SelfOnly).unwrap();
        }
        assert_eq!(
            host.runtime.wait(target).await.unwrap(),
            event_bus::AgentRunPhase::Stopped
        );
        assert_eq!(
            host.runtime.restart_attempt_state(&quiesce.attempt),
            RestartAttemptState::Active
        );
        assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(accepted);
        quiesce.cancel().unwrap();
        assert_eq!(
            host.runtime.wait(queued).await.unwrap(),
            event_bus::AgentRunPhase::Done
        );
        assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 2);
        let next = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 2).unwrap();
        next.sealing().await.unwrap();
        let _proof = next.seal().await.unwrap();
        next.cancel().unwrap();
        host.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_refused_stop_keeps_the_runtime_attempt_and_the_sealed_proof() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let _core = RestartCoordinator::new(&host);
    let gate = host.host.lock().unwrap().service().restart_gate();
    let target = idle_run(&host.runtime, runtime::Role::Worker, "Stop target").await;
    let accepted = host.runtime.producer_gate().try_enter().unwrap();
    let quiesce = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1).unwrap();
    let queued = host.runtime.delegate_background(
        runtime::Role::Worker,
        "must not execute while the attempt is requested".into(),
        Default::default(),
    );
    // The shown set says `queued` lives under `target`; it does not, and `target` itself lives.
    let refused = host.runtime.stop_subtree_observed(target, &[queued]);
    assert!(matches!(
        refused,
        Err(RuntimeError::StopTargetChanged { run_id }) if run_id == target
    ));
    assert_eq!(
        host.runtime.restart_attempt_state(&quiesce.attempt),
        RestartAttemptState::Active
    );
    assert_eq!(
        host.runtime.inspect_agent(target).unwrap().phase,
        event_bus::AgentRunPhase::Waiting
    );
    // After the seal a refused Stop must not reach the terminal dispatch that
    // would cancel the attempt.
    drop(accepted);
    quiesce.sealing().await.unwrap();
    let proof = quiesce.seal().await.unwrap();
    let refused = host.runtime.stop_subtree_observed(target, &[queued]);
    assert!(matches!(
        refused,
        Err(RuntimeError::StopTargetChanged { run_id }) if run_id == target
    ));
    proof.validate(&host.runtime).unwrap();
    assert_eq!(
        host.runtime.restart_attempt_state(&quiesce.attempt),
        RestartAttemptState::Active
    );
    assert_eq!(gate.phase(), HostRestartPhase::Sealed);
    drop(proof);
    quiesce.cancel().unwrap();
    host.runtime.stop(target, StopScope::SelfOnly).unwrap();
    assert_eq!(
        host.runtime.wait(target).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    assert_eq!(
        host.runtime.wait(queued).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_checkpoint_write_failure_fails_the_attempt_and_a_later_stop_keeps_it_failed() {
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
    let gate = host.host.lock().unwrap().service().restart_gate();
    let run = host.runtime.delegate_background(
        runtime::Role::Worker,
        "checkpoint must fail".into(),
        runtime::RunConfig {
            keep_alive: true,
            ..Default::default()
        },
    );
    let db = rusqlite::Connection::open(&host.composition.storage.db_path).unwrap();
    db.execute_batch("CREATE TRIGGER reject_restart_update BEFORE UPDATE ON resume_intents BEGIN SELECT RAISE(ABORT, 'checkpoint failure'); END; CREATE TRIGGER reject_restart_insert BEFORE INSERT ON resume_intents BEGIN SELECT RAISE(ABORT, 'checkpoint failure'); END;").unwrap();
    let quiesce = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1).unwrap();
    assert!(quiesce.sealing().await.is_err());
    let failure = host.runtime.quiesce_state();
    assert!(matches!(failure, QuiesceState::Failed { .. }));
    assert_eq!(
        host.runtime.restart_attempt_state(&quiesce.attempt),
        RestartAttemptState::Failed
    );
    assert!(
        host.runtime
            .cancel_restart_quiesce(&quiesce.attempt)
            .is_err()
    );
    assert!(host.runtime.producer_gate().try_enter().is_none());
    db.execute_batch("DROP TRIGGER reject_restart_update; DROP TRIGGER reject_restart_insert;")
        .unwrap();
    core.stop(run, StopScope::SelfOnly).unwrap();
    host.runtime.wait(run).await.unwrap();
    assert_eq!(host.runtime.quiesce_state(), failure);
    assert_eq!(
        host.runtime.restart_attempt_state(&quiesce.attempt),
        RestartAttemptState::Failed
    );
    assert!(host.runtime.producer_gate().try_enter().is_none());
    assert!(host.shutdown().await.is_err());
}

#[tokio::test]
async fn a_sealing_stop_cancels_the_runtime_attempt_and_a_live_tail_still_holds_the_next_seal() {
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
    let gate = host.host.lock().unwrap().service().restart_gate();
    let input = gate.enter(CommandAccess::ExistingInput).unwrap();
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    host.runtime
        .set_terminal_registered_probe(move |run, lease| {
            sent.send((run, lease)).ok();
        })
        .unwrap();
    let prior = host.runtime.delegate_background(
        runtime::Role::Worker,
        "prior terminal tail".into(),
        Default::default(),
    );
    host.runtime.stop(prior, StopScope::SelfOnly).unwrap();
    let (registered, live_tail) = received.recv().await.unwrap();
    assert_eq!(registered, prior);
    let run = host.runtime.delegate_background(
        runtime::Role::Worker,
        "park before first provider call".into(),
        runtime::RunConfig::default(),
    );
    let quiesce = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1).unwrap();
    quiesce.sealing().await.unwrap();
    assert_eq!(gate.phase(), HostRestartPhase::Sealing);
    assert!(gate.enter(CommandAccess::ExistingInput).is_err());
    let first = quiesce.attempt.clone();
    core.stop(run, StopScope::SelfOnly).unwrap();
    assert_eq!(
        host.runtime.restart_attempt_state(&first),
        RestartAttemptState::Cancelled
    );
    assert!(
        host.runtime
            .fence_dispatch_restart_attempt(&first)
            .await
            .is_err()
    );
    drop(input);
    host.runtime.wait(run).await.unwrap();
    drop(quiesce);
    let next = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 2).unwrap();
    next.sealing().await.unwrap();
    let fence = next.drain_and_fence().await.unwrap();
    let mut sealed = Box::pin(next.seal_with(fence));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(sealed.as_mut().poll(cx).is_pending()))
            .await
    );
    // A live guard surviving cancellation must still account in the same epoch.
    drop(live_tail);
    // The target's own terminal tail has been queued by the probe as well.
    drop(received.recv().await.unwrap());
    let _proof = sealed.await.unwrap();
    next.cancel().unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_stop_after_the_seal_cancels_the_runtime_attempt_and_its_tail_holds_the_next_seal() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let gate = host.host.lock().unwrap().service().restart_gate();
    let target = idle_run(&host.runtime, runtime::Role::Orchestrator, "target").await;
    let other = idle_run(&host.runtime, runtime::Role::Worker, "unaffected").await;
    let accepted = host.runtime.producer_gate().try_enter().unwrap();
    let quiesce = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1).unwrap();
    // This queued child has no provider admission; subtree Stop must never start it.
    let child = host
        .runtime
        .delegate_background_as_child(
            target,
            runtime::Role::Worker,
            "queued child",
            runtime::RunConfig::default(),
        )
        .unwrap();
    drop(accepted);
    quiesce.sealing().await.unwrap();
    let proof = quiesce.seal().await.unwrap();
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    host.runtime
        .set_terminal_registered_probe(move |run, lease| {
            if run == target {
                sent.send(lease).ok();
            }
        })
        .unwrap();
    let first = quiesce.attempt.clone();
    core.stop(target, StopScope::Subtree).unwrap();
    let tail = received.recv().await.unwrap();
    assert_eq!(
        host.runtime.restart_attempt_state(&first),
        RestartAttemptState::Cancelled
    );
    assert!(proof.validate(&host.runtime).is_err());
    assert_eq!(
        host.runtime.wait(target).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    assert!(matches!(
        host.runtime.wait(child).await,
        Err(RuntimeError::RunTerminated { .. })
    ));
    // The unaffected idle loop accepts another real provider turn after resume.
    resume_idle(&host.runtime, other).await;
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 3);
    // Duplicate Stop must neither create a new run nor discard the held tail.
    core.stop(target, StopScope::Subtree).unwrap();
    drop(quiesce);
    let next = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 2).unwrap();
    next.sealing().await.unwrap();
    let fence = next.drain_and_fence().await.unwrap();
    let mut sealed = Box::pin(next.seal_with(fence));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(sealed.as_mut().poll(cx).is_pending()))
            .await
    );
    // Not terminal phase/stop return, but release of the actual registered guard permits sealing.
    drop(tail);
    let _proof = sealed.await.unwrap();
    next.cancel().unwrap();
    host.shutdown().await.unwrap();
}

async fn direct_stop_cancels_at_runtime(sealing: bool) {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let _core = RestartCoordinator::new(&host);
    let gate = host.host.lock().unwrap().service().restart_gate();
    let input = sealing.then(|| gate.enter(CommandAccess::ExistingInput).unwrap());
    let target = idle_run(&host.runtime, runtime::Role::Worker, "target").await;
    let other = idle_run(&host.runtime, runtime::Role::Worker, "other").await;
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    let quiesce = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1).unwrap();
    quiesce.sealing().await.unwrap();
    let proof = if sealing {
        None
    } else {
        Some(quiesce.seal().await.unwrap())
    };
    let first = quiesce.attempt.clone();
    host.runtime.stop(target, StopScope::SelfOnly).unwrap();
    assert_eq!(
        host.runtime.restart_attempt_state(&first),
        RestartAttemptState::Cancelled
    );
    assert_eq!(host.runtime.quiesce_state(), QuiesceState::Running);
    if let Some(proof) = proof {
        assert!(proof.validate(&host.runtime).is_err());
    }
    assert!(
        host.runtime
            .fence_dispatch_restart_attempt(&first)
            .await
            .is_err()
    );
    assert_eq!(
        host.runtime.wait(target).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    resume_idle(&host.runtime, other).await;
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 3);
    drop(input);
    drop(quiesce);
    let next = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 2).unwrap();
    next.sealing().await.unwrap();
    let proof = next.seal().await.unwrap();
    assert_eq!(
        host.runtime.restart_attempt_state(&first),
        RestartAttemptState::Superseded
    );
    assert_eq!(gate.phase(), HostRestartPhase::Sealed);
    assert!(host.runtime.producer_gate().try_enter().is_none());
    drop(proof);
    next.cancel().unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_direct_stop_after_the_seal_cancels_the_runtime_attempt() {
    direct_stop_cancels_at_runtime(false).await;
}

#[tokio::test]
async fn a_direct_stop_while_a_host_permit_holds_sealing_cancels_the_runtime_attempt() {
    direct_stop_cancels_at_runtime(true).await;
}

#[tokio::test]
async fn a_direct_stop_whose_invalidation_fails_leaves_the_runtime_failed() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let _core = RestartCoordinator::new(&host);
    let gate = host.host.lock().unwrap().service().restart_gate();
    let target = idle_run(&host.runtime, runtime::Role::Worker, "target").await;
    let other = idle_run(&host.runtime, runtime::Role::Worker, "other").await;
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    let accepted = host.runtime.producer_gate().try_enter().unwrap();
    let quiesce = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1).unwrap();
    let queued = host.runtime.delegate_background(
        runtime::Role::Worker,
        "must not execute while failed closed".into(),
        Default::default(),
    );
    drop(accepted);
    quiesce.sealing().await.unwrap();
    let _proof = quiesce.seal().await.unwrap();
    let db = rusqlite::Connection::open(&host.composition.storage.db_path).unwrap();
    db.execute_batch("CREATE TRIGGER reject_cancel BEFORE UPDATE ON resume_intents BEGIN SELECT RAISE(ABORT, 'cancel failed'); END;").unwrap();
    assert!(host.runtime.stop(target, StopScope::SelfOnly).is_err());
    assert!(host.runtime.producer_gate().try_enter().is_none());
    assert!(matches!(
        host.runtime.quiesce_state(),
        QuiesceState::Failed { .. }
    ));
    assert_eq!(
        host.runtime.restart_attempt_state(&quiesce.attempt),
        RestartAttemptState::Failed
    );
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    // Preserve the live parked-loop contract too. The new runnable queue is
    // rejected on failed checkpoint invalidation, never dispatched to a provider.
    assert!(matches!(
        host.runtime.wait(queued).await,
        Err(RuntimeError::Model { reason }) if reason.contains("cancel failed")
    ));
    let mut waiting = Box::pin(host.runtime.wait(other));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(waiting.as_mut().poll(cx).is_pending()))
            .await
    );
    drop(waiting);
    db.execute_batch("DROP TRIGGER reject_cancel;").unwrap();
    assert!(host.shutdown().await.is_err());
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 2);
}
