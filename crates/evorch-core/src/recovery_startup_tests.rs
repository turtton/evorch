use super::*;
use runtime::{
    AgentInvocationContext, AgentModel, Role, RunConfig, RunStore, RuntimeError,
    quiesce::{CORE_RECOVERY_SETTINGS_REFERENCE, RecoveryRecipe, ResumePolicy},
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use workbench_host::{bootstrap::services::BackgroundServices, projects::StaticProjects};
pub(crate) struct ParkedModel {
    admissions: AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Semaphore,
}
impl Default for ParkedModel {
    fn default() -> Self {
        Self {
            admissions: AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        }
    }
}
#[async_trait::async_trait]
impl AgentModel for ParkedModel {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test/model".into()
    }
    fn requires_admission(&self) -> bool {
        true
    }
    async fn admit(&self, _: &AgentInvocationContext, _: Role) -> Result<(), RuntimeError> {
        self.admissions.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.acquire().await.unwrap().forget();
        Ok(())
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        panic!("parked startup must not execute a model")
    }
}
fn runtime(
    config: &storage::StorageConfig,
    writer: &storage::StorageHandle,
    model: Arc<ParkedModel>,
) -> AgentRuntime {
    let root = config.db_path.parent().unwrap().canonicalize().unwrap();
    if !root.join("sidebar.json").exists() {
        let mut sidebar = workspace_state::SidebarState::default();
        sidebar
            .add_project(
                workspace_state::ProjectId::new("fixture-project"),
                "fixture",
                &root,
            )
            .unwrap();
        sidebar.projects[0].trust = workspace_state::TrustState::Approved;
        std::fs::write(
            root.join("sidebar.json"),
            serde_json::to_vec(&sidebar).unwrap(),
        )
        .unwrap();
    }
    let bus = Arc::new(event_bus::EventBus::new(256));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(tools::ToolExecutor::new(bus)), model)
        .with_run_store(RunStore::open(config, writer.clone()).unwrap());
    runtime.install_planned_recovery_fixture().unwrap();
    runtime
}
async fn available_catalog(options: &BootstrapOptions) -> RecoveryCatalog {
    let directory = options.config_dir.join("catalog");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::copy(
        test_support::model_catalog_dir().join("models-dev.json"),
        directory.join("models-dev.json"),
    )
    .unwrap();
    let mut services = BackgroundServices::default();
    // These fixed-model unit fixtures use an explicit project-local catalog,
    // not the startup production model. Keep them off the process/user XDG cache.
    let catalog_options = BootstrapOptions {
        project_root: options.project_root.join("another-startup-project"),
        ..options.clone()
    };
    let mut projects = workbench_host::projects::StaticProjects::default();
    projects.insert(
        &workbench_protocol::ids::ProjectId::new("fixture").unwrap(),
        options.project_root.clone(),
    );
    let catalog = RecoveryCatalog::preload_for_projects(
        &catalog_options,
        &Default::default(),
        &projects,
        &mut services,
    )
    .await
    .unwrap();
    services.shutdown().await.unwrap();
    catalog
}

/// What [`prepared_planned_graph`] left behind.
pub(crate) struct PreparedGraph {
    pub(crate) manifest: String,
    pub(crate) run: runtime::RunId,
    pub(crate) model: Arc<ParkedModel>,
}
/// A planned successor that prepared a captured chat and stopped before activating it: the
/// database, the trusted project at `project`, the thread binding and the project catalog stay
/// in `options.config_dir` for the next core, and every handle here is closed again.
pub(crate) async fn prepared_planned_graph(
    options: &BootstrapOptions,
    config: &storage::StorageConfig,
    project: &std::path::Path,
) -> PreparedGraph {
    let leases = storage::shared_with_wait(
        &config.db_path,
        &options.ownership_root,
        std::time::Duration::ZERO,
    )
    .unwrap();
    let storage =
        storage::Storage::open_with_lease(config.clone(), leases.db_lease().unwrap()).unwrap();
    let writer = storage.handle();
    let model = Arc::new(ParkedModel::default());
    let source = runtime(config, &writer, model.clone());
    let run = source
        .delegate_chat(
            "thread",
            Role::Orchestrator,
            "park".into(),
            RunConfig {
                project_root: Some(project.to_path_buf()),
                interactive: true,
                keep_alive: true,
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap();
    model.entered.notified().await;
    source.request_quiesce();
    model.release.add_permits(1);
    source.wait_quiesced().await.unwrap();
    let fence = source.fence_dispatch_restart().await.unwrap();
    source.drain_dispatch_tails(&fence).await.unwrap();
    let records = source
        .capture_recovery_records(
            &fence,
            &BTreeMap::from([(
                run,
                RecoveryRecipe {
                    settings_reference: CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                    policy: ResumePolicy::CoreOwned,
                    goal_id: None,
                    lane: None,
                    descriptor: None,
                },
            )]),
        )
        .unwrap();
    let manifests = source
        .save_recovery_graph("manual-resume", &records)
        .unwrap();
    writer
        .upsert_thread_runtime(&storage::threads::ThreadUpsert {
            thread_id: "thread".into(),
            project_root: Some(project.to_string_lossy().into_owned()),
            root_run_id: Some(run.to_string()),
            chat_role: Some(Role::Orchestrator.name().into()),
            ..Default::default()
        })
        .unwrap();
    let mut projects = StaticProjects::default();
    projects.insert(
        &workbench_protocol::ids::ProjectId::new("fixture-project").unwrap(),
        project.to_path_buf(),
    );
    let catalog = available_catalog(options).await;
    let successor = runtime(config, &writer, model.clone());
    let coordinator = StartupCoordinator::new(
        StartupInputs {
            runtime: &successor,
            storage: config,
            writer: &writer,
            options,
            projects: &projects,
        },
        leases
            .recovery_startup_complete(&config.db_path, &options.ownership_root)
            .unwrap(),
        catalog,
    )
    .unwrap();
    coordinator.prepare(&manifests[0]).unwrap();
    assert_eq!(
        storage::Database::open(config)
            .unwrap()
            .recovery_claims()
            .unwrap()[0]
            .state,
        RecoveryClaimState::Prepared
    );
    drop(coordinator);
    drop((successor, source, storage, leases));
    PreparedGraph {
        manifest: manifests[0].clone(),
        run,
        model,
    }
}

#[derive(Clone, Copy, Debug)]
enum AutomaticFailure {
    Prepare,
    BeginBinding,
    Activate,
}

async fn assert_automatic_failure_keeps_reservation(
    coordinator: &StartupCoordinator<'_>,
    host: &Arc<std::sync::Mutex<workbench_host::CommandHost>>,
    component: &ComponentStatus,
    failure: AutomaticFailure,
) {
    let invalid_config = coordinator.inputs.options.config_dir.join("config.toml");
    let (expected_reason, binding_fence) = match failure {
        AutomaticFailure::Prepare => {
            // Real preparation fails strict current-settings validation. Restore
            // the settings at the event so the subsequent decline can release.
            assert!(!invalid_config.exists());
            std::fs::write(&invalid_config, "invalid toml = [").unwrap();
            (StartupBlocked::CurrentSettingsRequired, None)
        }
        AutomaticFailure::BeginBinding => {
            let bindings =
                bindings::load(coordinator.inputs.storage, coordinator.inputs.projects).unwrap();
            let binding = bindings.get("thread").unwrap().clone();
            let guard = host
                .lock()
                .unwrap()
                .service()
                .begin_root_recovery(vec![("thread".into(), binding)])
                .unwrap();
            (StartupBlocked::CurrentBindingRequired, Some(guard))
        }
        AutomaticFailure::Activate => (StartupBlocked::NeedsAttention, None),
    };
    let manifest = component.manifest_id.clone();
    let runtime = coordinator.inputs.runtime.clone();
    let context = coordinator.job_context().unwrap();
    let host = host.clone();
    let component = component.clone();
    use crate::recovery_service::AutomaticAttemptEvent;
    let (entered, mut events) = tokio::sync::mpsc::unbounded_channel();
    let (resume, wait) = std::sync::mpsc::channel();
    let attempt = tokio::task::spawn_blocking(move || {
        let coordinator = context.coordinator().unwrap();
        crate::recovery_service::attempt_observed(
            &coordinator,
            &context.runtime,
            &host,
            &component,
            |event| {
                if event == AutomaticAttemptEvent::BeforeActivation
                    && !matches!(failure, AutomaticFailure::Activate)
                {
                    return;
                }
                entered.send(event).unwrap();
                wait.recv().unwrap();
            },
        )
    });
    let _shutdown = if matches!(failure, AutomaticFailure::Activate) {
        assert_eq!(
            events.recv().await,
            Some(AutomaticAttemptEvent::BeforeActivation)
        );
        // Close real dispatch admission only after preparation and the binding
        // fence succeeded. Activation then fails before its writer/ACK boundary.
        let fence = runtime
            .fence_dispatch_shutdown(|| async { Ok::<(), String>(()) })
            .await
            .unwrap();
        resume.send(()).unwrap();
        Some(fence)
    } else {
        None
    };
    let Some(AutomaticAttemptEvent::BeforeDecline(reason)) = events.recv().await else {
        panic!("attempt must reach decline boundary");
    };
    let manual = runtime.reserve_manual_activation(
        &manifest,
        storage::recovery::graph_control::GraphEffectKey {
            operation_id: "during-automatic-decline".into(),
            attempt_nonce: "attempt".into(),
        },
        0,
    );
    let contended = matches!(
        &manual,
        Err(runtime::RuntimeError::ActivationReservationUnavailable {
            reason: runtime::ActivationReservationProblem::Contended
        })
    );
    drop(manual);
    if matches!(failure, AutomaticFailure::Prepare) {
        std::fs::remove_file(invalid_config).unwrap();
    }
    resume.send(()).unwrap();
    let crate::recovery_service::AutomaticAttempt::Finished(diagnostic) = attempt.await.unwrap()
    else {
        panic!("failure must finish its automatic attempt");
    };
    drop(binding_fence);
    assert_eq!(reason, expected_reason, "{failure:?}");
    assert_eq!(diagnostic.reason, Some(expected_reason), "{failure:?}");
    assert_eq!(
        diagnostic.state,
        crate::recovery_service::RecoveryState::Released
    );
    assert!(matches!(
        coordinator
            .claim(&diagnostic.manifest_id)
            .unwrap()
            .unwrap()
            .state,
        RecoveryClaimState::Released { .. }
    ));
    assert!(
        !runtime.has_paused_recovery(),
        "decline must clean paused state"
    );
    assert!(
        runtime
            .reserve_manual_activation(
                &diagnostic.manifest_id,
                storage::recovery::graph_control::GraphEffectKey {
                    operation_id: "after-automatic-decline".into(),
                    attempt_nonce: "attempt".into(),
                },
                0
            )
            .is_ok(),
        "completed failure must return its original slot"
    );
    assert!(
        contended,
        "{failure:?}: reservation released before decline/cleanup"
    );
}

#[tokio::test]
async fn prepared_adoption_preserves_claim_and_fences_release_or_post_ack_replay() {
    for (activate, failure) in [
        (false, None),
        (true, None),
        (false, Some(AutomaticFailure::Prepare)),
        (false, Some(AutomaticFailure::BeginBinding)),
        (false, Some(AutomaticFailure::Activate)),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let owners = test_socket_dir::SocketDir::new();
        let options = BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: owners.path().to_path_buf(),
        };
        let config = storage::StorageConfig {
            db_path: root.join("events.db"),
            ..Default::default()
        };
        let leases = storage::shared_with_wait(
            &config.db_path,
            &options.ownership_root,
            std::time::Duration::ZERO,
        )
        .unwrap();
        let storage =
            storage::Storage::open_with_lease(config.clone(), leases.db_lease().unwrap()).unwrap();
        let writer = storage.handle();
        let startup = leases
            .recovery_startup_complete(&config.db_path, &options.ownership_root)
            .unwrap();
        let model = Arc::new(ParkedModel::default());
        let source = runtime(&config, &writer, model.clone());
        let run = source
            .delegate_chat(
                "thread",
                Role::Orchestrator,
                "park".into(),
                RunConfig {
                    project_root: Some(root.clone()),
                    interactive: true,
                    keep_alive: true,
                    conversation: true,
                    ..Default::default()
                },
            )
            .unwrap();
        model.entered.notified().await;
        source.request_quiesce();
        model.release.add_permits(1);
        source.wait_quiesced().await.unwrap();
        let fence = source.fence_dispatch_restart().await.unwrap();
        source.drain_dispatch_tails(&fence).await.unwrap();
        let records = source
            .capture_recovery_records(
                &fence,
                &BTreeMap::from([(
                    run,
                    RecoveryRecipe {
                        settings_reference: CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                        policy: ResumePolicy::CoreOwned,
                        goal_id: None,
                        lane: None,
                        descriptor: None,
                    },
                )]),
            )
            .unwrap();
        let manifests = source
            .save_recovery_graph("coordinator-test", &records)
            .unwrap();
        assert_eq!(manifests.len(), 1);
        writer
            .upsert_thread_runtime(&storage::threads::ThreadUpsert {
                thread_id: "thread".into(),
                project_root: Some(root.to_string_lossy().into_owned()),
                root_run_id: Some(run.to_string()),
                chat_role: Some(Role::Orchestrator.name().into()),
                ..Default::default()
            })
            .unwrap();
        let mut projects = StaticProjects::default();
        projects.insert(
            &workbench_protocol::ids::ProjectId::new("project").unwrap(),
            root.clone(),
        );
        let catalog = available_catalog(&options).await;
        let first = runtime(&config, &writer, model.clone());
        let coordinator = StartupCoordinator::new(
            StartupInputs {
                runtime: &first,
                storage: &config,
                writer: &writer,
                options: &options,
                projects: &projects,
            },
            startup.try_clone().unwrap(),
            catalog.clone(),
        )
        .unwrap();
        assert_eq!(
            coordinator.scan().unwrap().components[0].disposition,
            Disposition::AwaitingAuthority
        );
        let before = model.admissions.load(Ordering::SeqCst);
        // The manual seam must not use the automatic new-claim path. This is
        // tested before automatic prepare, with otherwise valid current inputs.
        assert_eq!(
            coordinator.prepare_existing(&manifests[0]).err().unwrap(),
            StartupBlocked::NeedsAttention
        );
        assert!(
            storage::Database::open(&config)
                .unwrap()
                .recovery_claims()
                .unwrap()
                .is_empty()
        );
        assert!(!first.has_paused_recovery());
        assert!(first.list_agents().is_empty());
        assert_eq!(model.admissions.load(Ordering::SeqCst), before);
        let prepared = coordinator.prepare(&manifests[0]).unwrap();
        let claim = storage::Database::open(&config)
            .unwrap()
            .recovery_claims()
            .unwrap()
            .remove(0);
        assert_eq!(prepared.claim_id(), claim.claim_id);
        assert_eq!(claim.state, RecoveryClaimState::Prepared);
        assert!(first.list_agents().is_empty());
        assert!(first.has_paused_recovery());
        let same_handle = coordinator.prepare_existing(&manifests[0]).unwrap();
        assert_eq!(same_handle.claim_id(), claim.claim_id);
        assert_eq!(model.admissions.load(Ordering::SeqCst), before);
        let second = runtime(&config, &writer, model.clone());
        let reopened = StartupCoordinator::new(
            StartupInputs {
                runtime: &second,
                storage: &config,
                writer: &writer,
                options: &options,
                projects: &projects,
            },
            startup,
            catalog,
        )
        .unwrap();
        let host = Arc::new(std::sync::Mutex::new(workbench_host::CommandHost::new(
            workbench_host::commands::CommandService::new(
                second.clone(),
                tokio::runtime::Handle::current(),
            ),
        )));
        let status = ComponentStatus {
            manifest_id: manifests[0].clone(),
            runs: vec![run],
            disposition: Disposition::Prepared,
        };
        if let Some(failure) = failure {
            assert_automatic_failure_keeps_reservation(&reopened, &host, &status, failure).await;
            assert_eq!(model.admissions.load(Ordering::SeqCst), before);
            continue;
        }
        let adopted = reopened.prepare(&manifests[0]).unwrap();
        assert_eq!(adopted.claim_id(), prepared.claim_id());
        assert_eq!(
            storage::Database::open(&config)
                .unwrap()
                .recovery_claims()
                .unwrap(),
            [claim]
        );
        assert_eq!(model.admissions.load(Ordering::SeqCst), before);
        if activate {
            let publication = host
                .lock()
                .unwrap()
                .service()
                .begin_root_recovery(adopted.command_bindings())
                .unwrap();
            let reservation = second.reserve_automatic_activation(&manifests[0]).unwrap();
            let activated = adopted.activate(&second, reservation).unwrap();
            let mut remained_exclusive = false;
            let runs = crate::recovery_service::publish_activation(activated, || {
                // The FULL ACK must not open a gap before command bindings publish.
                let manual_after_ack = second.reserve_manual_activation(
                    &manifests[0],
                    storage::recovery::graph_control::GraphEffectKey {
                        operation_id: "before-binding-publication".into(),
                        attempt_nonce: "attempt".into(),
                    },
                    0,
                );
                remained_exclusive = matches!(
                    &manual_after_ack,
                    Err(runtime::RuntimeError::ActivationReservationUnavailable {
                        reason: runtime::ActivationReservationProblem::Contended
                    })
                );
                drop(manual_after_ack);
                host.lock()
                    .unwrap()
                    .service_mut()
                    .complete_root_recovery(publication);
            });
            assert_eq!(runs, [run]);
            assert!(
                second
                    .reserve_manual_activation(
                        &manifests[0],
                        storage::recovery::graph_control::GraphEffectKey {
                            operation_id: "after-binding-publication".into(),
                            attempt_nonce: "attempt".into(),
                        },
                        0,
                    )
                    .is_ok()
            );
            model.entered.notified().await;
            assert_eq!(model.admissions.load(Ordering::SeqCst), before + 1);
            let after_ack = leases
                .recovery_startup_complete(&config.db_path, &options.ownership_root)
                .unwrap();
            let observer = runtime(&config, &writer, model.clone());
            let observed = StartupCoordinator::new(
                StartupInputs {
                    runtime: &observer,
                    storage: &config,
                    writer: &writer,
                    options: &options,
                    projects: &projects,
                },
                after_ack,
                RecoveryCatalog::default(),
            )
            .unwrap();
            let db = storage::Database::open(&config).unwrap();
            let tx = db.restart_for_manifest(&manifests[0]).unwrap().unwrap();
            assert!(tx.ready_at_ms.is_some());
            assert_eq!(
                tx.phase,
                storage::recovery::restart::RestartPhase::Completed
            );
            assert_eq!(
                db.recovery_claims().unwrap()[0].state,
                storage::recovery::RecoveryClaimState::Activated
            );
            assert!(
                observed.scan().unwrap().components.is_empty(),
                "Ready plus FULL ACK is completed, not a repeated recovery alert"
            );
            assert_eq!(
                observed.prepare(&manifests[0]).err().unwrap(),
                StartupBlocked::NeedsAttention,
                "a completed manifest cannot be prepared or replayed"
            );
            assert_eq!(
                observed.prepare_existing(&manifests[0]).err().unwrap(),
                StartupBlocked::AlreadyActivated
            );
            assert_eq!(model.admissions.load(Ordering::SeqCst), before + 1);
            second.stop(run, runtime::StopScope::Subtree).unwrap();
            second.wait(run).await.unwrap();
            assert!(
                remained_exclusive,
                "automatic reservation released between activation ACK and binding publication"
            );
        } else {
            adopted.release(&second).unwrap();
            assert_eq!(
                reopened.prepare_existing(&manifests[0]).err().unwrap(),
                StartupBlocked::Released
            );
            assert!(!second.has_paused_recovery());
            let db = storage::Database::open(&config).unwrap();
            assert_eq!(
                db.restart_for_manifest(&manifests[0])
                    .unwrap()
                    .unwrap()
                    .phase,
                storage::recovery::restart::RestartPhase::Completed
            );
            assert_eq!(
                db.recovery_claims().unwrap()[0].state,
                storage::recovery::RecoveryClaimState::Released {
                    reason: "core_startup_declined".into()
                }
            );
            assert!(
                reopened.scan().unwrap().components.is_empty(),
                "Ready plus release is completed without a recovery alert"
            );
            assert_eq!(
                reopened.prepare(&manifests[0]).err().unwrap(),
                StartupBlocked::NeedsAttention,
                "a released completed manifest cannot be prepared again"
            );
            assert_eq!(model.admissions.load(Ordering::SeqCst), before);
        }
    }
}

#[tokio::test]
async fn wrong_startup_evidence_or_missing_high_watermarks_do_not_install_the_lane_fence() {
    let dir = tempfile::tempdir().unwrap();
    let owners = test_socket_dir::SocketDir::new();
    let root = dir.path().canonicalize().unwrap();
    let options = BootstrapOptions {
        config_dir: root.clone(),
        project_root: root.clone(),
        ownership_root: owners.path().to_path_buf(),
    };
    let config = storage::StorageConfig {
        db_path: root.join("events.db"),
        ..Default::default()
    };
    let leases = storage::shared_with_wait(
        &config.db_path,
        &options.ownership_root,
        std::time::Duration::ZERO,
    )
    .unwrap();
    let storage =
        storage::Storage::open_with_lease(config.clone(), leases.db_lease().unwrap()).unwrap();
    let writer = storage.handle();
    let startup = leases
        .recovery_startup_complete(&config.db_path, &options.ownership_root)
        .unwrap();
    let model = Arc::new(ParkedModel::default());
    let bus = Arc::new(event_bus::EventBus::new(32));
    let missing = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus.clone())),
        model.clone(),
    );
    let projects = StaticProjects::default();
    assert_eq!(
        StartupCoordinator::new(
            StartupInputs {
                runtime: &missing,
                storage: &config,
                writer: &writer,
                options: &options,
                projects: &projects
            },
            startup.try_clone().unwrap(),
            RecoveryCatalog::default()
        )
        .err()
        .unwrap(),
        StartupBlocked::NeedsAttention
    );
    let attached = runtime(&config, &writer, model);
    let other = storage::StorageConfig {
        db_path: root.join("other.db"),
        ..Default::default()
    };
    // Current writer/runtime evidence must not authorize a separately supplied
    // catalog/binding scan against a different database.
    assert_eq!(
        StartupCoordinator::new(
            StartupInputs {
                runtime: &attached,
                storage: &other,
                writer: &writer,
                options: &options,
                projects: &projects
            },
            startup.try_clone().unwrap(),
            RecoveryCatalog::default()
        )
        .err()
        .unwrap(),
        StartupBlocked::StorageUnavailable
    );
    let foreign = storage::shared_with_wait(
        &other.db_path,
        &options.ownership_root,
        std::time::Duration::ZERO,
    )
    .unwrap();
    let foreign_startup = foreign
        .recovery_startup_complete(&other.db_path, &options.ownership_root)
        .unwrap();
    assert_eq!(
        StartupCoordinator::new(
            StartupInputs {
                runtime: &attached,
                storage: &config,
                writer: &writer,
                options: &options,
                projects: &projects
            },
            foreign_startup,
            RecoveryCatalog::default()
        )
        .err()
        .unwrap(),
        StartupBlocked::StorageUnavailable
    );
    let current = StartupCoordinator::new(
        StartupInputs {
            runtime: &attached,
            storage: &config,
            writer: &writer,
            options: &options,
            projects: &projects,
        },
        startup,
        RecoveryCatalog::default(),
    )
    .unwrap();
    assert!(current.scan().unwrap().components.is_empty());
    assert!(
        storage::Database::open(&config)
            .unwrap()
            .recovery_claims()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn corrupt_peer_claim_does_not_block_prepare_or_same_claim_adoption() {
    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    let options = BootstrapOptions {
        config_dir: root.clone(),
        project_root: root.clone(),
        ownership_root: dir.sockets().to_path_buf(),
    };
    let config = storage::StorageConfig {
        db_path: root.join("events.db"),
        ..Default::default()
    };
    let leases = storage::shared_with_wait(
        &config.db_path,
        &options.ownership_root,
        std::time::Duration::ZERO,
    )
    .unwrap();
    let storage =
        storage::Storage::open_with_lease(config.clone(), leases.db_lease().unwrap()).unwrap();
    let writer = storage.handle();
    let model = Arc::new(ParkedModel::default());
    let source = runtime(&config, &writer, model.clone());
    let mut recipes = BTreeMap::new();
    let mut runs = vec![];
    for thread in ["bad", "good"] {
        let run = source
            .delegate_chat(
                thread,
                Role::Orchestrator,
                "park".into(),
                RunConfig {
                    project_root: Some(root.clone()),
                    interactive: true,
                    keep_alive: true,
                    conversation: true,
                    ..Default::default()
                },
            )
            .unwrap();
        model.entered.notified().await;
        runs.push(run);
        recipes.insert(
            run,
            RecoveryRecipe {
                settings_reference: CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                policy: ResumePolicy::CoreOwned,
                goal_id: None,
                lane: None,
                descriptor: None,
            },
        );
        writer
            .upsert_thread_runtime(&storage::threads::ThreadUpsert {
                thread_id: thread.into(),
                project_root: Some(root.to_string_lossy().into_owned()),
                root_run_id: Some(run.to_string()),
                chat_role: Some(Role::Orchestrator.name().into()),
                ..Default::default()
            })
            .unwrap();
    }
    source.request_quiesce();
    model.release.add_permits(2);
    source.wait_quiesced().await.unwrap();
    let fence = source.fence_dispatch_restart().await.unwrap();
    source.drain_dispatch_tails(&fence).await.unwrap();
    let records = source.capture_recovery_records(&fence, &recipes).unwrap();
    source
        .save_recovery_graph("mixed-claims", &records)
        .unwrap();
    let manifests = storage::Database::open(&config)
        .unwrap()
        .recovery_manifests()
        .unwrap();
    let manifest = |run: RunId| {
        manifests
            .iter()
            .find(|m| {
                m.record
                    .as_ref()
                    .unwrap()
                    .members
                    .iter()
                    .any(|member| member.run_id == run.to_string())
            })
            .unwrap()
            .manifest_id
            .clone()
    };
    let bad = manifest(runs[0]);
    let good = manifest(runs[1]);
    // Fault-injection peers exercise row-local isolation while a valid current
    // graph is actually prepared/adopted below. This is not an old-build fixture.
    let sql = rusqlite::Connection::open(&config.db_path).unwrap();
    for (id, phase) in [
        ("old-completed", "completed"),
        ("old-quarantined", "invalidated"),
    ] {
        sql.execute("INSERT INTO recovery_manifests(manifest_id,schema_version,committed,superseded,member_count,edge_count,edges_json) VALUES(?1,1,1,0,1,0,'broken JSON')", [id]).unwrap();
        sql.execute("INSERT INTO recovery_members(manifest_id,run_id,incarnation,intent_revision,resume,record_json) VALUES(?1,?2,'old',0,1,'broken JSON')", rusqlite::params![id, source.reserve_run_id().to_string()]).unwrap();
        sql.execute("INSERT INTO restart_transactions(restart_id,capture_id,revision,phase,metadata_json,old_builtin_tool_names_json,format_version) VALUES(?1,?2,7,?3,'broken JSON','broken JSON',1)", rusqlite::params![id, format!("capture-{id}"), phase]).unwrap();
        sql.execute("INSERT INTO restart_components(restart_id,manifest_id,disposition,revision) VALUES(?1,?1,'quarantined',3)", [id]).unwrap();
    }

    let first = runtime(&config, &writer, model.clone());
    writer
        .claim_recovery_manifest(storage::recovery::RecoveryClaimRequest {
            claim_id: "bad-claim".into(),
            manifest_id: bad.clone(),
            incarnations: vec![(runs[0].to_string(), "bad-new-incarnation".into())],
        })
        .unwrap();
    rusqlite::Connection::open(&config.db_path)
        .unwrap()
        .execute(
            "UPDATE recovery_claim_members SET old_incarnation=x'ff' WHERE claim_id='bad-claim'",
            [],
        )
        .unwrap();
    let mut projects = StaticProjects::default();
    projects.insert(
        &workbench_protocol::ids::ProjectId::new("project").unwrap(),
        root.clone(),
    );
    let coordinator = StartupCoordinator::new(
        StartupInputs {
            runtime: &first,
            storage: &config,
            writer: &writer,
            options: &options,
            projects: &projects,
        },
        leases
            .recovery_startup_complete(&config.db_path, &options.ownership_root)
            .unwrap(),
        available_catalog(&options).await,
    )
    .unwrap();
    let scan = coordinator.scan().unwrap();
    assert!(scan.unreadable_claims);
    assert!(
        !scan
            .components
            .iter()
            .any(|c| c.manifest_id == "old-completed")
    );
    assert_eq!(
        scan.components
            .iter()
            .find(|c| c.manifest_id == "old-quarantined")
            .unwrap()
            .disposition,
        Disposition::NeedsAttention
    );

    assert_eq!(
        scan.components
            .iter()
            .find(|c| c.manifest_id == bad)
            .unwrap()
            .disposition,
        Disposition::NeedsAttention
    );
    assert_eq!(
        coordinator.prepare(&bad).err(),
        Some(StartupBlocked::NeedsAttention)
    );
    let prepared = coordinator.prepare(&good).unwrap();
    let claim_id = prepared.claim_id().to_owned();
    let claim = storage::Database::open(&config)
        .unwrap()
        .recovery_claim_loads()
        .unwrap()
        .into_iter()
        .find(|(m, _)| m == &good)
        .unwrap()
        .1
        .unwrap();
    let second = runtime(&config, &writer, model.clone());
    let reopened = StartupCoordinator::new(
        StartupInputs {
            runtime: &second,
            storage: &config,
            writer: &writer,
            options: &options,
            projects: &projects,
        },
        leases
            .recovery_startup_complete(&config.db_path, &options.ownership_root)
            .unwrap(),
        available_catalog(&options).await,
    )
    .unwrap();
    let adopted = reopened.prepare(&good).unwrap();
    assert_eq!(adopted.claim_id(), claim_id);
    assert_eq!(
        storage::Database::open(&config)
            .unwrap()
            .recovery_claim_loads()
            .unwrap()
            .into_iter()
            .find(|(m, _)| m == &good)
            .unwrap()
            .1
            .unwrap(),
        claim
    );
    assert_eq!(model.admissions.load(Ordering::SeqCst), 2);
    adopted.release(&second).unwrap();
}

/// One captured parked chat per thread: independent groups of one planned
/// transaction, with the current inputs a successor needs.
struct ParkedGroups {
    options: BootstrapOptions,
    config: storage::StorageConfig,
    storage: storage::Storage,
    leases: storage::SharedLeases,
    model: Arc<ParkedModel>,
    projects: StaticProjects,
    catalog: RecoveryCatalog,
    groups: Vec<(RunId, String)>,
    _dir: test_socket_dir::SplitDir,
}
impl ParkedGroups {
    async fn new(threads: &[&str]) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let root = dir.path().canonicalize().unwrap();
        let options = BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: dir.sockets().to_path_buf(),
        };
        let config = storage::StorageConfig {
            db_path: root.join("events.db"),
            ..Default::default()
        };
        let leases = storage::shared_with_wait(
            &config.db_path,
            &options.ownership_root,
            std::time::Duration::ZERO,
        )
        .unwrap();
        let storage =
            storage::Storage::open_with_lease(config.clone(), leases.db_lease().unwrap()).unwrap();
        let writer = storage.handle();
        let model = Arc::new(ParkedModel::default());
        let source = runtime(&config, &writer, model.clone());
        let mut recipes = BTreeMap::new();
        let mut runs = vec![];
        for thread in threads {
            let run = source
                .delegate_chat(
                    thread,
                    Role::Orchestrator,
                    "park".into(),
                    RunConfig {
                        project_root: Some(root.clone()),
                        interactive: true,
                        keep_alive: true,
                        conversation: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            model.entered.notified().await;
            runs.push(run);
            recipes.insert(
                run,
                RecoveryRecipe {
                    settings_reference: CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                    policy: ResumePolicy::CoreOwned,
                    goal_id: None,
                    lane: None,
                    descriptor: None,
                },
            );
            writer
                .upsert_thread_runtime(&storage::threads::ThreadUpsert {
                    thread_id: (*thread).into(),
                    project_root: Some(root.to_string_lossy().into_owned()),
                    root_run_id: Some(run.to_string()),
                    chat_role: Some(Role::Orchestrator.name().into()),
                    ..Default::default()
                })
                .unwrap();
        }
        source.request_quiesce();
        model.release.add_permits(runs.len());
        source.wait_quiesced().await.unwrap();
        let fence = source.fence_dispatch_restart().await.unwrap();
        source.drain_dispatch_tails(&fence).await.unwrap();
        let records = source.capture_recovery_records(&fence, &recipes).unwrap();
        source.save_recovery_graph("groups", &records).unwrap();
        let loads = storage::Database::open(&config)
            .unwrap()
            .recovery_manifests()
            .unwrap();
        assert_eq!(loads.len(), runs.len());
        let groups = runs
            .into_iter()
            .map(|run| {
                let load = loads.iter().find(|load| {
                    load.record.as_ref().is_ok_and(|record| {
                        record.members.iter().any(|m| m.run_id == run.to_string())
                    })
                });
                (run, load.unwrap().manifest_id.clone())
            })
            .collect();
        let mut projects = StaticProjects::default();
        projects.insert(
            &workbench_protocol::ids::ProjectId::new("project").unwrap(),
            root.clone(),
        );
        let catalog = available_catalog(&options).await;
        Self {
            options,
            config,
            leases,
            storage,
            model,
            projects,
            catalog,
            groups,
            _dir: dir,
        }
    }
    fn runtime(&self) -> AgentRuntime {
        runtime(&self.config, &self.storage.handle(), self.model.clone())
    }
    fn startup(&self) -> storage::RecoveryStartupComplete {
        self.leases
            .recovery_startup_complete(&self.config.db_path, &self.options.ownership_root)
            .unwrap()
    }
    fn coordinator<'a>(
        &'a self,
        runtime: &'a AgentRuntime,
        writer: &'a storage::StorageHandle,
    ) -> StartupCoordinator<'a> {
        StartupCoordinator::new(
            StartupInputs {
                runtime,
                storage: &self.config,
                writer,
                options: &self.options,
                projects: &self.projects,
            },
            self.startup(),
            self.catalog.clone(),
        )
        .unwrap()
    }
    fn intent_revision(&self, run: RunId) -> u64 {
        storage::Database::open(&self.config)
            .unwrap()
            .resume_intent_revision(&run.to_string())
            .unwrap()
            .unwrap()
    }
    fn claim_ids(&self, manifest: &str) -> Vec<String> {
        storage::Database::open(&self.config)
            .unwrap()
            .recovery_claims()
            .unwrap()
            .into_iter()
            .filter(|claim| claim.manifest_id == manifest)
            .map(|claim| claim.claim_id)
            .collect()
    }
}
fn scanned(coordinator: &StartupCoordinator<'_>, manifest: &str) -> Option<Disposition> {
    coordinator
        .scan()
        .unwrap()
        .components
        .into_iter()
        .find(|component| component.manifest_id == manifest)
        .map(|component| component.disposition)
}

/// A group that stops being a candidate after the startup scan is refused when its
/// turn comes, and its neighbours are still prepared.
#[tokio::test]
async fn a_group_changed_after_the_scan_is_refused_without_stopping_its_peers() {
    let fixture = ParkedGroups::new(&["a", "b", "c"]).await;
    let [(_, a), (run_b, b), (_, c)] = &fixture.groups[..] else {
        unreachable!("one group per thread")
    };
    let writer = fixture.storage.handle();
    let successor = fixture.runtime();
    let coordinator = fixture.coordinator(&successor, &writer);
    for manifest in [a, b, c] {
        assert_eq!(
            scanned(&coordinator, manifest),
            Some(Disposition::AwaitingAuthority)
        );
    }
    coordinator.prepare(a).unwrap();
    let changed = rusqlite::Connection::open(&fixture.config.db_path)
        .unwrap()
        .execute(
            "UPDATE resume_intents SET revision=revision+1 WHERE run_id=?1",
            [run_b.to_string()],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let revision = fixture.intent_revision(*run_b);
    assert_eq!(
        coordinator.prepare(b).err(),
        Some(StartupBlocked::NeedsAttention)
    );
    assert!(fixture.claim_ids(b).is_empty());
    assert_eq!(fixture.intent_revision(*run_b), revision);
    for (manifest, expected) in [
        (a, Disposition::Prepared),
        (b, Disposition::NeedsAttention),
        (c, Disposition::AwaitingAuthority),
    ] {
        assert_eq!(scanned(&coordinator, manifest), Some(expected));
        assert_eq!(
            coordinator.current_disposition(manifest).unwrap(),
            Some(expected)
        );
    }
    assert_eq!(
        coordinator.current_disposition("no-such-manifest").unwrap(),
        None
    );
    coordinator.prepare(c).unwrap();
}

/// A claim another process takes between planning and preparation is seen by the
/// group's re-check: no second claim, and the existing one is adopted.
#[tokio::test]
async fn a_claim_taken_after_planning_refuses_a_second_claim_of_the_group() {
    let fixture = ParkedGroups::new(&["a"]).await;
    let (run, group) = &fixture.groups[0];
    let writer = fixture.storage.handle();
    let first = fixture.runtime();
    let first_coordinator = fixture.coordinator(&first, &writer);
    let second = fixture.runtime();
    let second_coordinator = fixture.coordinator(&second, &writer);
    let component = first.recovery_plan_component(group).unwrap().unwrap();
    let prepared = second_coordinator.prepare(group).unwrap();
    let revision = fixture.intent_revision(*run);

    assert_eq!(first.recovery_plan_component(group).unwrap(), None);
    assert!(first.recovery_plan().unwrap().components.is_empty());
    assert!(
        first
            .prepare_component(
                &component,
                fixture.startup(),
                &fixture.options.ownership_root
            )
            .is_err()
    );
    assert!(
        writer
            .claim_recovery_manifest(storage::recovery::RecoveryClaimRequest {
                claim_id: "another-claim".into(),
                manifest_id: group.clone(),
                incarnations: vec![(run.to_string(), "another-incarnation".into())],
            })
            .is_err()
    );
    assert_eq!(fixture.claim_ids(group), [prepared.claim_id()]);
    assert_eq!(fixture.intent_revision(*run), revision);

    assert_eq!(
        scanned(&first_coordinator, group),
        Some(Disposition::Prepared)
    );
    assert_eq!(
        first_coordinator.current_disposition(group).unwrap(),
        Some(Disposition::Prepared)
    );
    let adopted = first_coordinator.prepare(group).unwrap();
    assert_eq!(adopted.claim_id(), prepared.claim_id());
    assert_eq!(fixture.claim_ids(group), [prepared.claim_id()]);
}

#[derive(Clone, Default)]
struct SavedLog(Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for SavedLog {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buffer);
        Ok(buffer.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Preparing many groups plans the whole graph only for the startup scan and the
/// lane fence; each group is then re-checked on its own.
#[tokio::test]
async fn preparing_each_group_plans_only_that_group() {
    use tracing_subscriber::layer::SubscriberExt;

    let fixture = ParkedGroups::new(&["a", "b", "c", "d", "e", "f"]).await;
    let saved = SavedLog::default();
    let sink = saved.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(crate::logging::file_layer(move || sink.clone())),
    );
    let writer = fixture.storage.handle();
    let successor = fixture.runtime();
    let coordinator = fixture.coordinator(&successor, &writer);
    assert_eq!(coordinator.scan().unwrap().components.len(), 6);
    for (index, (_, group)) in fixture.groups.iter().enumerate() {
        let plan = successor.recovery_plan().unwrap();
        for (_, remaining) in &fixture.groups[index..] {
            let component = successor.recovery_plan_component(remaining).unwrap();
            assert!(component.is_some(), "{remaining}");
            assert_eq!(
                component.as_ref(),
                plan.components.iter().find(|c| c.manifest_id == *remaining)
            );
        }
        coordinator.prepare(group).unwrap();
    }
    let saved = String::from_utf8(saved.0.lock().unwrap().clone()).unwrap();
    for (site, count) in [
        ("startup.recovery_plan", 1),
        ("lanes.recovery_plan", 1),
        ("admission.recovery_plan", 0),
        ("activation.recovery_plan", 0),
        ("status.recovery_component", 6),
        ("admission.recovery_component", 6),
        ("activation.recovery_component", 6),
    ] {
        let field = format!("site=\"{site}\"");
        let lines = saved.lines().filter(|line| line.contains(&field)).count();
        assert_eq!(lines, count, "{site}: {saved}");
    }
}
