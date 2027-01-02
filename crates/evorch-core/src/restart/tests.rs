use super::*;
mod approvals;
mod audit_sealing;
mod automatic_wake_stop;
mod cancel_window;
pub(super) use cancel_window::CancelWindowHooks;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod clean_stop;
#[cfg(target_os = "linux")]
mod clean_stop_drain;
#[cfg(target_os = "linux")]
mod force;
mod learning;
mod preparing;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod public_stop;
mod runtime_quiesce;
mod shutdown;
#[cfg(all(target_os = "linux", feature = "bootstrap-test-support"))]
mod shutdown_deadline;
use workbench_host::bootstrap::{BootstrapOptions, TestSeams};
#[cfg(target_os = "linux")]
#[path = "../../shared-test-support/checked_target.rs"]
pub(crate) mod checked_target;
#[path = "../../shared-test-support/host_quiesce.rs"]
pub(crate) mod host_quiesce;
#[path = "../../shared-test-support/restart_metadata.rs"]
pub(crate) mod restart_metadata;
#[path = "../../shared-test-support/restart_model.rs"]
pub(crate) mod restart_model;
use restart_model::{Direct, Model};
// These fixtures explicitly reach an idle safe point before restart. PreparingDrains
// intentionally permits provider work, so scheduling request immediately after
// delegate is no longer evidence that a live loop was parked.
async fn waiting(run: RunId, mut events: event_bus::EventReceiver) {
    loop {
        if matches!(events.recv().await.unwrap().kind, event_bus::EventKind::Lifecycle(
            event_bus::LifecycleEvent::AgentRunStateChanged { run_id, to: event_bus::AgentRunPhase::Waiting, .. }
        ) if run_id == run.to_string())
        {
            break;
        }
    }
}
async fn idle_run(runtime: &AgentRuntime, role: runtime::Role, prompt: &str) -> RunId {
    let events = runtime.event_bus().subscribe();
    let run = runtime.delegate_background(
        role,
        prompt.into(),
        runtime::RunConfig {
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    );
    waiting(run, events).await;
    run
}
async fn resume_idle(runtime: &AgentRuntime, run: RunId) {
    let events = runtime.event_bus().subscribe();
    runtime.send_message(run, "after resume".into()).unwrap();
    waiting(run, events).await;
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    assert_eq!(
        runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
}
async fn boot() -> (tempfile::TempDir, BootstrappedHost) {
    boot_with_model(Arc::new(Model::default())).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn resolver_reservation_arbitrates_idle_exit_and_has_no_preparation_deadline() {
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
    let target = workbench_protocol::namespaces::lifecycle::AdminId::new("next").unwrap();
    let target = workbench_protocol::namespaces::lifecycle::restart::RestartResolution {
        operation_id: target.clone(),
        target_id: target,
    };
    let lease = core.reserve_resolution(target.clone()).unwrap();
    assert!(!core.try_claim_idle_exit());
    assert!(core.0.state.lock().unwrap().preparation_deadline.is_none());
    assert!(core.request().is_err());
    assert!(core.reserve_resolution(target.clone()).is_err());
    core.0.state.lock().unwrap().cancel_resolution();
    assert!(*lease.cancellation().borrow());
    assert!(
        !core.try_claim_idle_exit(),
        "cancel request is not a cleanup receipt"
    );
    drop(lease);
    assert!(core.try_claim_idle_exit());
    assert!(core.reserve_resolution(target).is_err());
    host.shutdown().await.unwrap();
}

async fn boot_with_model(
    model: Arc<dyn runtime::AgentModel>,
) -> (tempfile::TempDir, BootstrappedHost) {
    boot_composition(model, false).await
}
async fn boot_composition(
    model: Arc<dyn runtime::AgentModel>,
    core: bool,
) -> (tempfile::TempDir, BootstrappedHost) {
    boot_configured_composition(model, core, None).await
}

async fn boot_configured_composition(
    model: Arc<dyn runtime::AgentModel>,
    core: bool,
    config: Option<&str>,
) -> (tempfile::TempDir, BootstrappedHost) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root = dir.path().canonicalize().unwrap();
    if let Some(config) = config {
        std::fs::write(root.join("config.toml"), config).unwrap();
    }
    let mut sidebar = workspace_state::SidebarState::default();
    sidebar
        .add_project(workspace_state::ProjectId::new("p"), "repo", &root)
        .unwrap();
    sidebar.projects[0].trust = workspace_state::TrustState::Approved;
    std::fs::write(
        root.join("sidebar.json"),
        serde_json::to_vec(&sidebar).unwrap(),
    )
    .unwrap();
    let options = BootstrapOptions {
        config_dir: root.clone(),
        project_root: root.clone(),
        ownership_root: root.join("o"),
    };
    let seams = TestSeams {
        model,
        sandbox: Arc::new(Direct),
    };
    let boot = if core {
        BootstrappedHost::open_for_core_with_test_seams(
            options,
            seams,
            &crate::recovery_service::CoreGraphRecovery,
        )
        .await
    } else {
        BootstrappedHost::open_with_test_seams(options, seams).await
    }
    .unwrap();
    assert_no_owner_registry_artifacts(&root.join("o"));
    (dir, boot)
}
fn assert_no_owner_registry_artifacts(root: &std::path::Path) {
    let obsolete: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "sock")
                || path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("owners.db"))
        })
        .collect();
    assert!(
        obsolete.is_empty(),
        "owner registry artifacts: {obsolete:?}"
    );
}
async fn phase(core: &RestartCoordinator, expected: RestartPhase) {
    let mut changes = core.subscribe();
    loop {
        let snapshot = core.snapshot();
        if snapshot.phase == expected {
            return;
        }
        assert_ne!(
            snapshot.phase,
            RestartPhase::FailedClosed,
            "waiting for {expected:?}: {:?}",
            core.0.runtime.quiesce_state()
        );
        changes.changed().await.unwrap();
    }
}
#[tokio::test]
async fn shared_request_survives_waiter_drop_and_stale_cancel_cannot_reopen() {
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
    let producer = host.runtime.producer_gate();
    let accepted = producer.try_enter().unwrap();
    let first = core.request().unwrap();
    assert_eq!(core.request().unwrap(), first);
    assert_eq!(RestartCoordinator::new(&host).request().unwrap(), first);
    phase(&core, RestartPhase::WaitingSafePoint).await;
    let mut waiter = Box::pin(core.wait_sealed(first));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(waiter.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    drop(waiter);
    drop(accepted);
    let proof = core.wait_sealed(first).await.unwrap();
    proof.validate(&host.runtime).unwrap();
    assert!(host.busy());
    core.cancel(first).unwrap();
    assert!(proof.validate(&host.runtime).is_err());
    assert!(producer.try_enter().is_some());
    let second = core.request().unwrap();
    assert_ne!(first, second);
    assert!(core.cancel(first).is_err());
    core.wait_sealed(second).await.unwrap();
    assert!(producer.try_enter().is_none());
    core.cancel(second).unwrap();
    host.shutdown().await.unwrap();
}
#[tokio::test]
async fn a_running_cli_invocation_refuses_a_restart_before_anything_is_closed() {
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
    let producer = host.runtime.producer_gate();
    let lease = core.0.gate.enter_invocation().unwrap();
    // Refused with the user-visible reason; no gate, producer or phase moved.
    for _ in 0..2 {
        match core.request() {
            Err(RuntimeError::RestartRefusedByInvocations { running: 1 }) => {}
            other => panic!("expected the invocation refusal, got {other:?}"),
        }
        assert_eq!(core.snapshot().phase, RestartPhase::Running);
        assert_eq!(core.0.gate.phase(), HostRestartPhase::Open);
        assert!(producer.try_enter().is_some());
    }
    // The refusal does not close invocation admission (a second one is counted).
    let second = core.0.gate.enter_invocation().unwrap();
    drop((lease, second));
    // With none running the restart proceeds, and from then on no invocation is
    // admitted, even before the host phase leaves Open.
    let id = core.request().unwrap();
    assert!(core.0.gate.enter_invocation().is_err());
    core.cancel(id).unwrap();
    assert!(core.0.gate.enter_invocation().is_ok());
    host.shutdown().await.unwrap();
}
#[tokio::test]
async fn sealed_ingress_rejects_before_new_thread_reservation_and_requires_explicit_retry() {
    use workbench_protocol::{
        commands::{ComposerRole, SendChat},
        ids::{ProjectId, SubmissionId, ThreadId},
    };
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
    let send = SendChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("rejected").unwrap(),
        submission_id: SubmissionId::new("test").unwrap(),
        composer_role: ComposerRole::Worker,
        text: "refused".into(),
        skills: vec![],
        attachments: vec![],
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    };
    let id = core.request().unwrap();
    core.wait_sealed(id).await.unwrap();
    assert_eq!(
        host.host
            .lock()
            .unwrap()
            .reserve_new_chat_thread(&send)
            .unwrap_err()
            .code,
        workbench_protocol::errors::ErrorCode::Busy
    );
    assert!(
        host.runtime
            .with_storage_reader(|db| db.thread("rejected"))
            .unwrap()
            .unwrap()
            .is_none()
    );
    core.cancel(id).unwrap();
    assert!(
        host.runtime
            .with_storage_reader(|db| db.thread("rejected"))
            .unwrap()
            .unwrap()
            .is_none()
    );
    host.host
        .lock()
        .unwrap()
        .reserve_new_chat_thread(&send)
        .unwrap();
    assert!(
        host.runtime
            .with_storage_reader(|db| db.thread("rejected"))
            .unwrap()
            .unwrap()
            .is_some()
    );
    host.shutdown().await.unwrap();
}
#[test]
fn dto_bounds_blockers_and_omits_internal_incarnations() {
    let snapshot = RestartSnapshot {
        #[cfg(target_os = "linux")]
        resolving: None,
        #[cfg(target_os = "linux")]
        refusal: None,
        id: None,
        phase: RestartPhase::FailedClosed,
        revision: 9,
        active_producers: 0,
        cancel_reason: None,
        diagnostic: None,
        blockers: (0..70)
            .map(|_| runtime::quiesce::RestartBlocker {
                run: runtime::RunId::new(1),
                generation: 1,
                incarnation: "private-authority".into(),
                kind: runtime::quiesce::RestartBlockerKind::ShellRunning,
                uninterruptible_tool: None,
            })
            .collect(),
        blocker_total: 70,
    };
    let dto = snapshot.to_dto();
    dto.validate().unwrap();
    assert_eq!(dto.blockers.len(), 64);
    assert_eq!((dto.blocker_total, dto.blocker_omitted), (70, 6));
    let wire = serde_json::to_string(&dto).unwrap();
    assert!(!wire.contains("private-authority"));
    assert!(!wire.contains("incarnation"));
}

#[tokio::test]
async fn stop_before_sealing_cancels_attempt_and_resumes_queued_work() {
    for direct in [false, true] {
        let model = Arc::new(Model::default());
        let (_dir, mut host) = boot_with_model(model.clone()).await;
        let core = RestartCoordinator::new(&host);
        let target = idle_run(&host.runtime, runtime::Role::Worker, "Stop target").await;
        let gate = host.runtime.producer_gate();
        let producer = gate.try_enter().unwrap();
        let (id, queued) = request_with_queued_run(&core).await;
        assert_eq!(core.snapshot().phase, RestartPhase::WaitingSafePoint);
        if direct {
            host.runtime.stop(target, StopScope::SelfOnly).unwrap();
        } else {
            core.stop(target, StopScope::SelfOnly).unwrap();
        }
        assert_eq!(core.snapshot().phase, RestartPhase::Running);
        assert!(core.cancel(id).is_err());
        assert!(gate.try_enter().is_some());
        assert_eq!(
            host.runtime.wait(target).await.unwrap(),
            event_bus::AgentRunPhase::Stopped
        );
        assert_eq!(
            host.runtime.wait(queued).await.unwrap(),
            event_bus::AgentRunPhase::Done
        );
        assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 2);
        let next = core.request().unwrap();
        assert_ne!(id, next);
        drop(producer);
        core.wait_sealed(next).await.unwrap();
        core.cancel(next).unwrap();
        host.shutdown().await.unwrap();
    }
}
#[tokio::test]
async fn a_stop_refused_for_a_changed_target_leaves_the_restart_preparation_alone() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let target = idle_run(&host.runtime, runtime::Role::Worker, "Stop target").await;
    let producer = host.runtime.producer_gate().try_enter().unwrap();
    let (id, queued) = request_with_queued_run(&core).await;
    assert_eq!(core.snapshot().phase, RestartPhase::WaitingSafePoint);
    // The shown set says `queued` lives under `target`; it does not, and `target` itself lives.
    let refused = host.runtime.stop_subtree_observed(target, &[queued]);
    assert!(matches!(
        refused,
        Err(RuntimeError::StopTargetChanged { run_id }) if run_id == target
    ));
    // Nothing of the preparation was cancelled or replaced by the refused Stop.
    assert_eq!(core.snapshot().phase, RestartPhase::WaitingSafePoint);
    assert_eq!(core.snapshot().id, Some(id));
    assert_eq!(
        host.runtime.inspect_agent(target).unwrap().phase,
        event_bus::AgentRunPhase::Waiting
    );
    // Once sealing has begun a Stop cancels the preparation, unless it is refused first: a
    // refused one reaches neither the restore gate nor the terminal dispatch that would do it.
    drop(producer);
    core.wait_sealed(id).await.unwrap();
    let sealed = core.snapshot();
    assert_eq!(sealed.id, Some(id));
    let refused = host.runtime.stop_subtree_observed(target, &[queued]);
    assert!(matches!(
        refused,
        Err(RuntimeError::StopTargetChanged { run_id }) if run_id == target
    ));
    assert_eq!(core.snapshot().id, Some(id));
    assert_eq!(core.snapshot().phase, sealed.phase);
    core.cancel(id).unwrap();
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
async fn checkpoint_write_failure_remains_failed_closed_even_after_stop() {
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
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
    let id = core.request().unwrap();
    assert!(core.wait_sealed(id).await.is_err());
    assert_eq!(core.snapshot().phase, RestartPhase::FailedClosed);
    assert!(core.cancel(id).is_err());
    assert!(host.runtime.producer_gate().try_enter().is_none());
    db.execute_batch("DROP TRIGGER reject_restart_update; DROP TRIGGER reject_restart_insert;")
        .unwrap();
    core.stop(run, runtime::StopScope::SelfOnly).unwrap();
    host.runtime.wait(run).await.unwrap();
    assert_eq!(core.snapshot().phase, RestartPhase::FailedClosed);
    assert!(host.runtime.producer_gate().try_enter().is_none());
    assert!(host.shutdown().await.is_err());
}

#[tokio::test]
async fn storage_failure_before_request_rejects_only_restart_not_host_work() {
    let (_dir, mut host) = boot().await;
    let db = rusqlite::Connection::open(&host.composition.storage.db_path).unwrap();
    let run = host.runtime.delegate_background(
        runtime::Role::Worker,
        "unavailable fixture provider".into(),
        runtime::RunConfig::default(),
    );
    // Registration has committed. Only terminal intent retirement now fails, outside an attempt.
    db.execute_batch("CREATE TRIGGER reject_terminal_insert BEFORE INSERT ON resume_intents BEGIN SELECT RAISE(ABORT, 'terminal intent failure'); END; CREATE TRIGGER reject_terminal_update BEFORE UPDATE ON resume_intents BEGIN SELECT RAISE(ABORT, 'terminal intent failure'); END;").unwrap();
    host.runtime.wait(run).await.unwrap();
    assert!(matches!(
        host.runtime.quiesce_state(),
        runtime::quiesce::QuiesceState::Failed { .. }
    ));
    let core = RestartCoordinator::new(&host);
    assert!(core.request().is_err());
    assert_eq!(core.snapshot().phase, RestartPhase::Running);
    assert!(host.runtime.producer_gate().try_enter().is_some());
    assert!(
        host.host
            .lock()
            .unwrap()
            .service()
            .restart_gate()
            .enter(workbench_host::bootstrap::restart::CommandAccess::NewWork)
            .is_ok()
    );
    db.execute_batch("DROP TRIGGER reject_terminal_insert; DROP TRIGGER reject_terminal_update;")
        .unwrap();
    assert!(host.shutdown().await.is_err());
}

#[tokio::test]
async fn sealing_stop_during_host_permit_drain_cancels_before_runtime_tail_drain() {
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
    let gate = host.host.lock().unwrap().service().restart_gate();
    let input = gate
        .enter(workbench_host::bootstrap::restart::CommandAccess::ExistingInput)
        .unwrap();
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
    host.runtime
        .stop(prior, runtime::StopScope::SelfOnly)
        .unwrap();
    let (registered, live_tail) = received.recv().await.unwrap();
    assert_eq!(registered, prior);
    let run = host.runtime.delegate_background(
        runtime::Role::Worker,
        "park before first provider call".into(),
        runtime::RunConfig::default(),
    );
    let id = core.request().unwrap();
    phase(&core, RestartPhase::Sealing).await;
    assert!(
        gate.enter(workbench_host::bootstrap::restart::CommandAccess::ExistingInput)
            .is_err()
    );
    core.stop(run, runtime::StopScope::SelfOnly).unwrap();
    assert_eq!(core.snapshot().phase, RestartPhase::Running);
    assert!(core.wait_sealed(id).await.is_err());
    drop(input);
    host.runtime.wait(run).await.unwrap();
    let next = core.request().unwrap();
    phase(&core, RestartPhase::Sealing).await;
    let mut sealed = Box::pin(core.wait_sealed(next));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(sealed.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    // A live guard surviving cancellation must still account in the same epoch.
    drop(live_tail);
    // The target's own terminal tail has been queued by the probe as well.
    drop(received.recv().await.unwrap());
    sealed.await.unwrap();
    core.cancel(next).unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn sealed_stop_retains_real_terminal_tail_until_next_attempt_drains_it() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let target = idle_run(&host.runtime, runtime::Role::Orchestrator, "target").await;
    let other = idle_run(&host.runtime, runtime::Role::Worker, "unaffected").await;
    let accepted = host.runtime.producer_gate().try_enter().unwrap();
    let a = core.request().unwrap();
    phase(&core, RestartPhase::WaitingSafePoint).await;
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
    let proof = core.wait_sealed(a).await.unwrap();
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    host.runtime
        .set_terminal_registered_probe(move |run, lease| {
            if run == target {
                sent.send(lease).ok();
            }
        })
        .unwrap();
    core.stop(target, runtime::StopScope::Subtree).unwrap();
    let tail = received.recv().await.unwrap();
    assert!(proof.validate(&host.runtime).is_err());
    assert_eq!(core.snapshot().phase, RestartPhase::Running);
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
    core.stop(target, runtime::StopScope::Subtree).unwrap();
    let b = core.request().unwrap();
    assert_ne!(a, b);
    phase(&core, RestartPhase::Sealing).await;
    let mut sealed = Box::pin(core.wait_sealed(b));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(sealed.as_mut().poll(cx).is_pending()))
            .await
    );
    // Not terminal phase/stop return, but release of the actual registered guard permits sealing.
    drop(tail);
    sealed.await.unwrap();
    core.cancel(b).unwrap();
    host.shutdown().await.unwrap();
}

// Hold a real accepted producer until the runtime attempt has gated new work.
// Unlike a keep-alive idle loop, this run would call the provider if reopened.
async fn request_with_queued_run(core: &RestartCoordinator) -> (RestartId, RunId) {
    let producer = core.0.runtime.producer_gate();
    let accepted = producer.try_enter().unwrap();
    let id = core.request().unwrap();
    phase(core, RestartPhase::WaitingSafePoint).await;
    let run = core.0.runtime.delegate_background(
        runtime::Role::Worker,
        "must not execute while failed closed".into(),
        Default::default(),
    );
    drop(accepted);
    (id, run)
}
#[tokio::test]
async fn queued_failure_fixture_executes_if_preparation_is_cancelled() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let (id, run) = request_with_queued_run(&core).await;
    core.wait_sealed(id).await.unwrap();
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    core.cancel(id).unwrap();
    assert_eq!(
        host.runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn host_seal_failure_after_marker_keeps_stop_terminal_only() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let gate = host.host.lock().unwrap().service().restart_gate();
    let accepted = gate
        .enter(workbench_host::bootstrap::restart::CommandAccess::ExistingInput)
        .unwrap();
    let target = idle_run(&host.runtime, runtime::Role::Worker, "stop target").await;
    let (id, other) = request_with_queued_run(&core).await;
    phase(&core, RestartPhase::Sealing).await;
    // Inject a host-side sealing refusal after the synchronous runtime marker.
    // No runtime failure exists yet: drive must propagate this refusal to runtime.
    assert!(gate.transition(id.generation(), HostRestartPhase::FailedClosed));
    drop(accepted);
    phase(&core, RestartPhase::FailedClosed).await;
    let failure = host.runtime.quiesce_state();
    assert!(matches!(
        failure,
        runtime::quiesce::QuiesceState::Failed { .. }
    ));
    assert!(core.cancel(id).is_err());
    core.stop(target, runtime::StopScope::SelfOnly).unwrap();
    assert_eq!(
        host.runtime.wait(target).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    assert_eq!(host.runtime.quiesce_state(), failure);
    assert_eq!(core.snapshot().phase, RestartPhase::FailedClosed);
    let mut waiting = Box::pin(host.runtime.wait(other));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(waiting.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    drop(waiting);
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    core.transition_to_shutdown();
    assert!(host.shutdown().await.is_err());
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn learning_tail_drain_failure_is_not_classified_as_storage() {
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
    let weak = Arc::downgrade(&core.0);
    *core.0.after_host_drain.lock().unwrap() = Some(Box::new(move || {
        let core = weak.upgrade().unwrap();
        let pause = core.state.lock().unwrap().learning_pause.take().unwrap();
        assert!(core.runtime.resume_learning(pause));
        assert!(matches!(
            core.runtime.check_restart_preparation(),
            Err(RuntimeError::RestartBusy)
        ));
    }));
    let id = core.request().unwrap();
    assert!(core.wait_sealed(id).await.is_err());
    assert_eq!(core.snapshot().phase, RestartPhase::FailedClosed);
    let diagnostic = core.preparation_diagnostic(id).unwrap();
    assert_eq!(diagnostic.stage, PreparationStage::LearningDrain);
    assert_eq!(diagnostic.reason, PreparationFailure::DrainFailed);
    assert!(!diagnostic.retryable);
    assert!(host.shutdown().await.is_err());
}

#[derive(Default)]
struct CompactionBarrier {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl runtime::AgentModel for CompactionBarrier {
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "compaction-barrier".into()
    }
    async fn complete(
        &self,
        invocation: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        if invocation.purpose == event_bus::RequestPurpose::Compaction {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(providers::ChatResponse {
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text {
                    text: "saved older analysis ".repeat(30),
                }],
            },
            usage: Default::default(),
            usage_reported: true,
            finish_reason: providers::FinishReason::Stop,
        })
    }
}
#[tokio::test]
async fn accepted_saved_compaction_retains_its_ingress_permit_until_persisted() {
    for protocol in [false, true] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("saved.db"),
            ..Default::default()
        };
        let store = storage::Storage::open(config.clone()).unwrap();
        let model = Arc::new(CompactionBarrier::default());
        let bus = Arc::new(event_bus::EventBus::new(128));
        let mut events = bus.subscribe();
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            model.clone(),
        )
        .with_run_store(runtime::RunStore::open(&config, store.handle()).unwrap())
        .with_compaction(config::CompactionConfig {
            context_window_tokens: 1_000_000,
            keep_recent_tokens: 1,
            ..Default::default()
        });
        let run = runtime.delegate_background(
            runtime::Role::Worker,
            "older turn".into(),
            Default::default(),
        );
        runtime.wait(run).await.unwrap();
        runtime
            .continue_goal(run, "recent turn".into(), Default::default())
            .unwrap();
        loop {
            if matches!(events.recv().await.unwrap().kind, event_bus::EventKind::Lifecycle(
                event_bus::LifecycleEvent::AgentRunStateChanged { run_id, to: event_bus::AgentRunPhase::Waiting, .. }
            ) if run_id == run.to_string())
            {
                break;
            }
        }
        runtime.stop(run, StopScope::SelfOnly).unwrap();
        runtime.wait(run).await.unwrap();
        let mut host =
            workbench_host::CommandHost::new(workbench_host::commands::CommandService::new(
                runtime.clone(),
                tokio::runtime::Handle::current(),
            ));
        host.service_mut()
            .bind_goal_context("thread", "project", &run.to_string());
        let gate = host.service().restart_gate();
        let core = RestartCoordinator::from_parts(
            runtime.clone(),
            gate.clone(),
            vec![runtime.producer_gate()],
            Default::default(),
        );
        let provenance = workbench_host::provenance::local_desktop();
        if protocol {
            host.handle_command(
                workbench_protocol::commands::Command::Conversation(
                    workbench_protocol::namespaces::ConversationCommand::CompactChat(
                        workbench_protocol::commands::ThreadTarget {
                            thread: workbench_protocol::ids::ThreadId::new("thread").unwrap(),
                        },
                    ),
                ),
                provenance,
            )
            .unwrap();
        } else {
            let result = host.submit_local(
                workbench_host::commands::HostCommand::CompactChat {
                    thread_id: "thread".into(),
                },
                &provenance,
            );
            assert!(
                matches!(result.as_slice(), [workbench_host::commands::HostEvent::ChatNotice { text, .. }]
                if text.starts_with("Compacting saved"))
            );
        }
        model.entered.notified().await;
        let id = core.request().unwrap();
        phase(&core, RestartPhase::Sealing).await;
        let mut sealed = Box::pin(core.wait_sealed(id));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                sealed.as_mut().poll(cx).is_pending()
            ))
            .await
        );
        assert_eq!(gate.phase(), HostRestartPhase::Sealing);
        model.release.notify_one();
        let proof = sealed.await.unwrap();
        proof.validate(&runtime).unwrap();
        let result = host.service_mut().poll();
        assert!(
            matches!(result.as_slice(), [workbench_host::commands::HostEvent::ChatNotice { text, .. }]
            if text.contains("complete. Use the Continue button with an empty composer"))
        );
        core.cancel(id).unwrap();
    }
}
async fn direct_runtime_stop_reconciles(sealing: bool) {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let gate = host.host.lock().unwrap().service().restart_gate();
    let input = sealing.then(|| {
        gate.enter(workbench_host::bootstrap::restart::CommandAccess::ExistingInput)
            .unwrap()
    });
    let target = idle_run(&host.runtime, runtime::Role::Worker, "target").await;
    let other = idle_run(&host.runtime, runtime::Role::Worker, "other").await;
    let id = core.request().unwrap();
    let proof = if sealing {
        phase(&core, RestartPhase::Sealing).await;
        None
    } else {
        Some(
            core.wait_sealed(id)
                .await
                .unwrap_or_else(|error| panic!("{error:?}: {:?}", host.runtime.quiesce_state())),
        )
    };
    let attempt = core.0.state.lock().unwrap().attempt.clone().unwrap();
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    host.runtime.stop(target, StopScope::SelfOnly).unwrap();
    phase(&core, RestartPhase::Running).await;
    assert_eq!(
        host.runtime.quiesce_state(),
        runtime::quiesce::QuiesceState::Running
    );
    assert_eq!(gate.phase(), HostRestartPhase::Open);
    assert!(
        host.restart_producers()
            .iter()
            .all(|producer| producer.try_enter().is_some())
    );
    assert!(core.snapshot().id.is_none());
    if let Some(proof) = proof {
        assert!(proof.validate(&host.runtime).is_err());
    }
    assert!(core.wait_sealed(id).await.is_err());
    assert_eq!(
        host.runtime.wait(target).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    resume_idle(&host.runtime, other).await;
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 3);
    drop(input);
    let next = core.request().unwrap();
    core.wait_sealed(next).await.unwrap();
    assert_eq!(
        host.runtime.restart_attempt_state(&attempt),
        runtime::quiesce::RestartAttemptState::Superseded
    );
    assert!(core.cancel(id).is_err());
    assert_eq!(core.snapshot().phase, RestartPhase::Sealed);
    assert_eq!(gate.phase(), HostRestartPhase::Sealed);
    assert!(host.runtime.producer_gate().try_enter().is_none());
    core.cancel(next).unwrap();
    host.shutdown().await.unwrap();
}
#[tokio::test]
async fn direct_runtime_stop_after_seal_reopens_core_host_and_producers() {
    direct_runtime_stop_reconciles(false).await;
}
#[tokio::test]
async fn direct_runtime_stop_in_host_permit_window_is_cancellation_not_failure() {
    direct_runtime_stop_reconciles(true).await;
}
#[tokio::test]
async fn direct_runtime_stop_invalidation_failure_does_not_reopen_host_or_producers() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let target = idle_run(&host.runtime, runtime::Role::Worker, "target").await;
    let other = idle_run(&host.runtime, runtime::Role::Worker, "other").await;
    let (id, queued) = request_with_queued_run(&core).await;
    core.wait_sealed(id).await.unwrap();
    let db = rusqlite::Connection::open(&host.composition.storage.db_path).unwrap();
    db.execute_batch("CREATE TRIGGER reject_cancel BEFORE UPDATE ON resume_intents BEGIN SELECT RAISE(ABORT, 'cancel failed'); END;").unwrap();
    assert!(host.runtime.stop(target, StopScope::SelfOnly).is_err());
    phase(&core, RestartPhase::FailedClosed).await;
    assert!(host.runtime.producer_gate().try_enter().is_none());
    assert_eq!(
        host.host.lock().unwrap().service().restart_gate().phase(),
        HostRestartPhase::FailedClosed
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
    assert!(matches!(
        host.runtime.quiesce_state(),
        runtime::quiesce::QuiesceState::Failed { .. }
    ));
    drop(waiting);
    db.execute_batch("DROP TRIGGER reject_cancel;").unwrap();
    assert!(host.shutdown().await.is_err());
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn accepted_unpolled_mcp_operation_finishes_before_seal_and_late_request_is_busy() {
    use workbench_protocol::{
        commands::Command,
        ids::{ProjectId, SessionId},
        namespaces::mcp::{self, McpCommand, McpQuery, McpReply},
        queries::{Query, QueryReply},
    };
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
    let operation_id = mcp::McpOperationId::new("accepted-mcp").unwrap();
    let command = |operation_id| {
        Command::Mcp(McpCommand::Refresh(mcp::Refresh {
            operation_id,
            project: ProjectId::new("p").unwrap(),
        }))
    };
    host.host
        .lock()
        .unwrap()
        .handle_command(
            command(operation_id.clone()),
            workbench_host::provenance::local_desktop(),
        )
        .unwrap();
    // The current-thread executor has not polled the accepted operation yet.
    let id = core.request().unwrap();
    let gate = host.host.lock().unwrap().service().restart_gate();
    let mut drained = Box::pin(gate.drained());
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(drained.as_mut().poll(cx).is_pending()))
            .await
    );
    core.wait_sealed(id).await.unwrap();
    let result = host
        .host
        .lock()
        .unwrap()
        .handle_query(
            &SessionId::new("test").unwrap(),
            &Query::Mcp(McpQuery::GetOperation { operation_id }),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap();
    assert!(matches!(result, QueryReply::Mcp(McpReply::Operation(view))
        if matches!(view.state, mcp::McpOperationState::Succeeded { .. })));
    let late = host
        .host
        .lock()
        .unwrap()
        .handle_command(
            command(mcp::McpOperationId::new("late-mcp").unwrap()),
            workbench_host::provenance::local_desktop(),
        )
        .unwrap_err();
    assert_eq!(late.code, workbench_protocol::errors::ErrorCode::Busy);
    core.cancel(id).unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn held_audit_callback_cancels_at_original_preparation_deadline() {
    use storage::admin_audit::{AuditReconcile, AuditReplyCallback, AuditWrite};
    struct HeldPort(tokio::sync::mpsc::UnboundedSender<AuditReplyCallback>);
    impl workbench_host::admin::AuditPort for HeldPort {
        fn submit(
            &self,
            _: AuditWrite,
            reply: AuditReplyCallback,
        ) -> Result<(), storage::StorageError> {
            self.0.send(reply).unwrap();
            Ok(())
        }
    }
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let audit = workbench_host::admin::AdminAudit::new(Arc::new(HeldPort(tx)), core.0.gate.clone());
    tokio::time::pause();
    let query = tokio::spawn(async move {
        audit
            .reconcile(AuditReconcile::Cold { live_core_epoch: 1 })
            .await
    });
    let callback = rx.recv().await.unwrap();
    // Pause only after the real blocking bootstrap has finished. Advance the
    // same preparation clock, not a new sealing timeout.
    let id = core.request().unwrap();
    phase(&core, RestartPhase::Sealing).await;
    let mut sealed = Box::pin(core.wait_sealed(id));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(sealed.as_mut().poll(cx).is_pending()))
            .await
    );
    let deadline = core.0.state.lock().unwrap().preparation_deadline.unwrap();
    // Manual pause after real bootstrap may have a sub-millisecond origin.
    // Tokio rounds timers up to a millisecond; test the first tick after the
    // original deadline, without wall-clock waiting or a new product budget.
    tokio::time::advance(
        deadline - tokio::time::Instant::now() + std::time::Duration::from_millis(1),
    )
    .await;
    assert!(sealed.await.is_err());
    assert!(query.await.unwrap().is_err());
    assert_eq!(core.snapshot().phase, RestartPhase::Running);
    assert_eq!(core.0.gate.phase(), HostRestartPhase::Open);
    assert!(core.0.state.lock().unwrap().sealed.is_none());
    // Completing the old command cannot revive a cancelled attempt or capture.
    callback(Err(storage::StorageError::Io("injected".into())));
    assert!(core.wait_sealed(id).await.is_err());
    tokio::time::resume();
    host.shutdown().await.unwrap();
}

// A held blocking receive disables Tokio's idle auto-advance. Only explicit
// advance() moves the test clock while this guard is alive.
pub(crate) struct ManualClock(Option<std::sync::mpsc::Sender<()>>);
impl ManualClock {
    pub(crate) async fn pause() -> Self {
        let (release, hold) = std::sync::mpsc::channel();
        let (entered, observed) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            entered.send(()).unwrap();
            let _ = hold.recv();
        });
        observed.await.unwrap();
        tokio::time::pause();
        Self(Some(release))
    }
}
impl Drop for ManualClock {
    fn drop(&mut self) {
        drop(self.0.take());
        tokio::time::resume();
    }
}

#[tokio::test]
async fn an_accepted_saved_compaction_holds_the_host_drain_until_persisted() {
    for protocol in [false, true] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("saved.db"),
            ..Default::default()
        };
        let store = storage::Storage::open(config.clone()).unwrap();
        let model = Arc::new(CompactionBarrier::default());
        let bus = Arc::new(event_bus::EventBus::new(128));
        let mut events = bus.subscribe();
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            model.clone(),
        )
        .with_run_store(runtime::RunStore::open(&config, store.handle()).unwrap())
        .with_compaction(config::CompactionConfig {
            context_window_tokens: 1_000_000,
            keep_recent_tokens: 1,
            ..Default::default()
        });
        let run = runtime.delegate_background(
            runtime::Role::Worker,
            "older turn".into(),
            Default::default(),
        );
        runtime.wait(run).await.unwrap();
        runtime
            .continue_goal(run, "recent turn".into(), Default::default())
            .unwrap();
        loop {
            if matches!(events.recv().await.unwrap().kind, event_bus::EventKind::Lifecycle(
                event_bus::LifecycleEvent::AgentRunStateChanged { run_id, to: event_bus::AgentRunPhase::Waiting, .. }
            ) if run_id == run.to_string())
            {
                break;
            }
        }
        runtime.stop(run, StopScope::SelfOnly).unwrap();
        runtime.wait(run).await.unwrap();
        let mut host =
            workbench_host::CommandHost::new(workbench_host::commands::CommandService::new(
                runtime.clone(),
                tokio::runtime::Handle::current(),
            ));
        host.service_mut()
            .bind_goal_context("thread", "project", &run.to_string());
        let gate = host.service().restart_gate();
        let provenance = workbench_host::provenance::local_desktop();
        if protocol {
            host.handle_command(
                workbench_protocol::commands::Command::Conversation(
                    workbench_protocol::namespaces::ConversationCommand::CompactChat(
                        workbench_protocol::commands::ThreadTarget {
                            thread: workbench_protocol::ids::ThreadId::new("thread").unwrap(),
                        },
                    ),
                ),
                provenance,
            )
            .unwrap();
        } else {
            let result = host.submit_local(
                workbench_host::commands::HostCommand::CompactChat {
                    thread_id: "thread".into(),
                },
                &provenance,
            );
            assert!(
                matches!(result.as_slice(), [workbench_host::commands::HostEvent::ChatNotice { text, .. }]
                if text.starts_with("Compacting saved"))
            );
        }
        model.entered.notified().await;
        let quiesce =
            host_quiesce::HostQuiesce::begin(&runtime, &gate, vec![runtime.producer_gate()], 1)
                .unwrap();
        quiesce.sealing().await.unwrap();
        let mut sealed = Box::pin(quiesce.seal());
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                sealed.as_mut().poll(cx).is_pending()
            ))
            .await
        );
        assert_eq!(gate.phase(), HostRestartPhase::Sealing);
        model.release.notify_one();
        let proof = sealed.await.unwrap();
        proof.validate(&runtime).unwrap();
        let result = host.service_mut().poll();
        assert!(
            matches!(result.as_slice(), [workbench_host::commands::HostEvent::ChatNotice { text, .. }]
            if text.contains("complete. Use the Continue button with an empty composer"))
        );
        quiesce.cancel().unwrap();
    }
}

#[tokio::test]
async fn a_sealed_gate_refuses_a_new_thread_before_its_reservation() {
    use workbench_protocol::{
        commands::{ComposerRole, SendChat},
        ids::{ProjectId, SubmissionId, ThreadId},
    };
    let (_dir, mut host) = boot().await;
    let send = SendChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("rejected").unwrap(),
        submission_id: SubmissionId::new("test").unwrap(),
        composer_role: ComposerRole::Worker,
        text: "refused".into(),
        skills: vec![],
        attachments: vec![],
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    };
    let gate = host.host.lock().unwrap().service().restart_gate();
    let quiesce =
        host_quiesce::HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1)
            .unwrap();
    quiesce.sealing().await.unwrap();
    let _proof = quiesce.seal().await.unwrap();
    assert_eq!(
        host.host
            .lock()
            .unwrap()
            .reserve_new_chat_thread(&send)
            .unwrap_err()
            .code,
        workbench_protocol::errors::ErrorCode::Busy
    );
    assert!(
        host.runtime
            .with_storage_reader(|db| db.thread("rejected"))
            .unwrap()
            .unwrap()
            .is_none()
    );
    quiesce.cancel().unwrap();
    assert!(
        host.runtime
            .with_storage_reader(|db| db.thread("rejected"))
            .unwrap()
            .unwrap()
            .is_none()
    );
    host.host
        .lock()
        .unwrap()
        .reserve_new_chat_thread(&send)
        .unwrap();
    assert!(
        host.runtime
            .with_storage_reader(|db| db.thread("rejected"))
            .unwrap()
            .unwrap()
            .is_some()
    );
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_accepted_unpolled_mcp_operation_finishes_before_the_seal_and_a_late_one_is_busy() {
    use workbench_protocol::{
        commands::Command,
        ids::{ProjectId, SessionId},
        namespaces::mcp::{self, McpCommand, McpQuery, McpReply},
        queries::{Query, QueryReply},
    };
    let (_dir, mut host) = boot().await;
    let operation_id = mcp::McpOperationId::new("accepted-mcp").unwrap();
    let command = |operation_id| {
        Command::Mcp(McpCommand::Refresh(mcp::Refresh {
            operation_id,
            project: ProjectId::new("p").unwrap(),
        }))
    };
    host.host
        .lock()
        .unwrap()
        .handle_command(
            command(operation_id.clone()),
            workbench_host::provenance::local_desktop(),
        )
        .unwrap();
    // The current-thread executor has not polled the accepted operation yet.
    let gate = host.host.lock().unwrap().service().restart_gate();
    let quiesce =
        host_quiesce::HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1)
            .unwrap();
    let mut drained = Box::pin(gate.drained());
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(drained.as_mut().poll(cx).is_pending()))
            .await
    );
    quiesce.sealing().await.unwrap();
    let _proof = quiesce.seal().await.unwrap();
    let result = host
        .host
        .lock()
        .unwrap()
        .handle_query(
            &SessionId::new("test").unwrap(),
            &Query::Mcp(McpQuery::GetOperation { operation_id }),
            &workbench_host::provenance::local_desktop(),
        )
        .unwrap();
    assert!(matches!(result, QueryReply::Mcp(McpReply::Operation(view))
        if matches!(view.state, mcp::McpOperationState::Succeeded { .. })));
    let late = host
        .host
        .lock()
        .unwrap()
        .handle_command(
            command(mcp::McpOperationId::new("late-mcp").unwrap()),
            workbench_host::provenance::local_desktop(),
        )
        .unwrap_err();
    assert_eq!(late.code, workbench_protocol::errors::ErrorCode::Busy);
    quiesce.cancel().unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_late_audit_after_the_host_drain_holds_the_seal_until_every_permit_is_released() {
    let (_dir, mut host) = boot().await;
    let gate = host.host.lock().unwrap().service().restart_gate();
    let quiesce =
        host_quiesce::HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1)
            .unwrap();
    quiesce.sealing().await.unwrap();
    let fence = quiesce.drain_and_fence().await.unwrap();
    // The real admission API, at the exact gap after the host drain returned.
    let permit = gate.enter_admin_audit().unwrap();
    let mut sealed = Box::pin(quiesce.seal_with(fence));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(sealed.as_mut().poll(cx).is_pending()))
            .await
    );
    assert_eq!(gate.phase(), HostRestartPhase::Sealing);
    // A reply clone going away is not callback completion. A second accepted
    // write must also be drained, even when the first release notifies seal.
    let callback_permit = permit.clone();
    drop(permit);
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(sealed.as_mut().poll(cx).is_pending()))
            .await
    );
    let second = gate.enter_admin_audit().unwrap();
    drop(callback_permit);
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(sealed.as_mut().poll(cx).is_pending()))
            .await
    );
    assert_eq!(gate.phase(), HostRestartPhase::Sealing);
    drop(second);
    let proof = sealed.await.unwrap();
    proof.validate(&host.runtime).unwrap();
    assert_eq!(gate.phase(), HostRestartPhase::Sealed);
    assert!(gate.enter_admin_audit().is_err());
    quiesce.cancel().unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_storage_failure_outside_a_quiesce_refuses_only_the_quiesce_not_host_work() {
    let (_dir, mut host) = boot().await;
    let db = rusqlite::Connection::open(&host.composition.storage.db_path).unwrap();
    let run = host.runtime.delegate_background(
        runtime::Role::Worker,
        "unavailable fixture provider".into(),
        runtime::RunConfig::default(),
    );
    // Registration has committed. Only terminal intent retirement now fails, outside an attempt.
    db.execute_batch("CREATE TRIGGER reject_terminal_insert BEFORE INSERT ON resume_intents BEGIN SELECT RAISE(ABORT, 'terminal intent failure'); END; CREATE TRIGGER reject_terminal_update BEFORE UPDATE ON resume_intents BEGIN SELECT RAISE(ABORT, 'terminal intent failure'); END;").unwrap();
    host.runtime.wait(run).await.unwrap();
    assert!(matches!(
        host.runtime.quiesce_state(),
        runtime::quiesce::QuiesceState::Failed { .. }
    ));
    assert!(host.runtime.check_restart_preparation().is_err());
    let gate = host.host.lock().unwrap().service().restart_gate();
    assert!(
        host_quiesce::HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1)
            .is_err()
    );
    assert_eq!(gate.phase(), HostRestartPhase::Open);
    drop(gate.enter_invocation().unwrap());
    assert!(host.runtime.producer_gate().try_enter().is_some());
    assert!(
        host.host
            .lock()
            .unwrap()
            .service()
            .restart_gate()
            .enter(workbench_host::bootstrap::restart::CommandAccess::NewWork)
            .is_ok()
    );
    db.execute_batch("DROP TRIGGER reject_terminal_insert; DROP TRIGGER reject_terminal_update;")
        .unwrap();
    assert!(host.shutdown().await.is_err());
}
