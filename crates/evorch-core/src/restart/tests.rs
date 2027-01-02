use super::*;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod clean_stop;
#[cfg(target_os = "linux")]
mod clean_stop_drain;
#[cfg(target_os = "linux")]
mod force;
mod preparing;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod public_stop;
mod runtime_quiesce;
mod shutdown;
#[cfg(all(target_os = "linux", feature = "bootstrap-test-support"))]
mod shutdown_deadline;
use workbench_host::bootstrap::{BootstrapOptions, TestSeams};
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
#[test]
fn dto_bounds_blockers_and_omits_internal_incarnations() {
    let snapshot = RestartSnapshot {
        id: None,
        phase: RestartPhase::FailedClosed,
        revision: 9,
        active_producers: 0,
        cancel_reason: None,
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
