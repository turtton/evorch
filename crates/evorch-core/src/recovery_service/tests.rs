use super::*;
use runtime::{AgentInvocationContext, AgentModel, Role, RuntimeError};
use storage::recovery::graph_control::GraphEffectKey;
use workbench_host::bootstrap::{
    BootstrapOptions,
    core_startup::{CoreBootMode, RecoveryAdminError, RecoveryAdminResult, RecoveryResumeRequest},
};

struct NoProvider;
#[async_trait::async_trait]
impl AgentModel for NoProvider {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "unused".into()
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        panic!("integration seam must not call a provider")
    }
}

#[derive(Default)]
struct DefaultReadbackRetainsUnknown {
    original: std::sync::Mutex<Option<runtime::ManualActivationReservation>>,
}
impl RecoveryAdminHandler for DefaultReadbackRetainsUnknown {
    fn resume(
        &self,
        _: &RecoveryAdminContext,
        request: RecoveryResumeRequest,
    ) -> RecoveryAdminResult {
        *self.original.lock().unwrap() = Some(request.reservation);
        Err(RecoveryAdminError::Unavailable)
    }
}

#[tokio::test]
async fn default_manual_readback_hook_retains_unknown_without_claim_or_activation() {
    let fixture = Fixture::new();
    let handler = Arc::new(DefaultReadbackRetainsUnknown::default());
    let mut services = BackgroundServices::default();
    let diagnostics = CoreGraphRecovery::with_admin_handler(handler.clone())
        .start(fixture.startup_inputs(), &mut services)
        .await
        .unwrap();
    assert_eq!(
        diagnostics
            .recovery_admin()
            .resume(fixture.request("unknown"))
            .unwrap()
            .await,
        Err(RecoveryAdminError::Unavailable)
    );
    // The reply follows the original supervisor's readback hook, not a timer.
    assert!(handler.original.lock().unwrap().is_some());
    assert!(
        fixture
            .inputs
            .runtime
            .reserve_automatic_activation("unknown")
            .is_err()
    );
    let db = storage::Database::open(&fixture.inputs.storage).unwrap();
    assert!(db.restart_transactions().unwrap().is_empty());
    assert!(db.resume_intents().unwrap().is_empty());
    assert!(fixture.inputs.runtime.list_agents().is_empty());
    services.shutdown().await.unwrap();
}

struct Fixture {
    inputs: CoreStartupInputs,
    _storage: storage::Storage,
    _leases: storage::SharedLeases,
    _owners: test_socket_dir::SocketDir,
    _root: tempfile::TempDir,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let owners = test_socket_dir::SocketDir::new();
        let options = BootstrapOptions {
            config_dir: root.path().to_path_buf(),
            project_root: root.path().to_path_buf(),
            ownership_root: owners.path().to_path_buf(),
        };
        let config = storage::StorageConfig {
            db_path: root.path().join("events.db"),
            ..Default::default()
        };
        let leases =
            storage::shared_with_wait(&config.db_path, owners.path(), Duration::ZERO).unwrap();
        let storage =
            storage::Storage::open_with_lease(config.clone(), leases.db_lease().unwrap()).unwrap();
        let writer = storage.handle();
        let bus = Arc::new(event_bus::EventBus::new(256));
        let runtime = runtime::AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus.clone())),
            Arc::new(NoProvider),
        )
        .with_run_store(runtime::RunStore::open(&config, writer.clone()).unwrap())
        .with_learning_origin(runtime::learning_jobs::current_origin(
            storage::learning_jobs::LearningOriginKind::Core,
            Some("service-test".into()),
        ));
        let host = Arc::new(std::sync::Mutex::new(workbench_host::CommandHost::new(
            workbench_host::commands::CommandService::new(
                runtime.clone(),
                tokio::runtime::Handle::current(),
            ),
        )));
        let inputs = CoreStartupInputs {
            host,
            runtime,
            options,
            storage: config.clone(),
            writer,
            mode: CoreBootMode::Cold,
            projects: Default::default(),
            startup: leases
                .recovery_startup_complete(&config.db_path, owners.path())
                .unwrap(),
            work_changed: Default::default(),
        };
        Self {
            inputs,
            _storage: storage,
            _leases: leases,
            _owners: owners,
            _root: root,
        }
    }
    fn startup_inputs(&self) -> CoreStartupInputs {
        let i = &self.inputs;
        CoreStartupInputs {
            host: i.host.clone(),
            runtime: i.runtime.clone(),
            options: i.options.clone(),
            storage: i.storage.clone(),
            writer: i.writer.clone(),
            mode: i.mode,
            projects: i.projects.clone(),
            startup: i.startup.try_clone().unwrap(),
            work_changed: i.work_changed.clone(),
        }
    }
    fn request(&self, id: &str) -> RecoveryResumeRequest {
        let effect = GraphEffectKey {
            operation_id: format!("op-{id}"),
            attempt_nonce: "attempt".into(),
        };
        let binding = serde_json::from_value(serde_json::json!({
            "graph": {
                "graph_id": id, "restart_tx_id": "tx", "capture_id": "capture",
                "expected_revision": "1", "expected_core_epoch": "1",
                "operation_id": effect.operation_id,
            },
            "threads": [], "expected_control_revision": "0",
        }))
        .unwrap();
        RecoveryResumeRequest {
            manifest_id: id.into(),
            binding,
            reservation: self
                .inputs
                .runtime
                .reserve_manual_activation(id, effect.clone(), 0)
                .unwrap(),
            effect,
        }
    }
}

#[tokio::test]
async fn accepts_manual_requests_after_the_retry_set_becomes_empty() {
    let fixture = Fixture::new();
    let mut services = BackgroundServices::default();
    let diagnostics = CoreGraphRecovery
        .start(fixture.startup_inputs(), &mut services)
        .await
        .unwrap();
    assert!(
        !diagnostics.has_pending_work(),
        "idle service is not an active producer"
    );
    let port = diagnostics.recovery_admin();
    port.retry_automatic("removed-graph".into())
        .unwrap()
        .await
        .unwrap();
    assert!(diagnostics.has_pending_work());
    // The production retry tick scans and removes this missing graph. Wait for
    // its published state, not elapsed wall-clock time.
    while diagnostics.has_pending_work() {
        fixture.inputs.work_changed.notified().await;
    }
    // The product leaf finds no graph to resume, so the outcome is not known to be a refusal.
    assert_eq!(
        port.resume(fixture.request("manual")).unwrap().await,
        Err(RecoveryAdminError::Unavailable)
    );
    assert!(!diagnostics.has_pending_work());
    assert!(
        fixture
            .inputs
            .runtime
            .reserve_automatic_activation("manual")
            .is_ok()
    );
    // Open/Blocked work can be re-enqueued even after that first exhaustion.
    port.retry_automatic("another-removed-graph".into())
        .unwrap()
        .await
        .unwrap();
    assert!(diagnostics.has_pending_work());
    services.shutdown().await.unwrap();
    assert!(!diagnostics.has_pending_work());
    assert!(matches!(
        port.resume(fixture.request("stopped")),
        Err(RecoveryAdminError::Stopped)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_refused_manual_resume_keeps_the_automatic_capacity_retry() {
    let fixture = Fixture::new();
    let mut services = BackgroundServices::default();
    let diagnostics = CoreGraphRecovery
        .start(fixture.startup_inputs(), &mut services)
        .await
        .unwrap();
    let port = diagnostics.recovery_admin();
    // Both requests are queued before the actor runs, so no retry tick falls between them.
    // Paused time keeps the next tick from clearing the retry before it is read.
    let retried = port.retry_automatic("waiting".into()).unwrap();
    let resumed = port.resume(fixture.request("waiting")).unwrap();
    retried.await.unwrap();
    assert_eq!(resumed.await, Err(RecoveryAdminError::Unavailable));
    assert!(diagnostics.automatic_retry_pending("waiting"));
    services.shutdown().await.unwrap();
}

struct ParkedHandler {
    entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Result<(), StartupBlocked>>>>,
    release: std::sync::Barrier,
}
impl RecoveryAdminHandler for ParkedHandler {
    fn resume(
        &self,
        context: &RecoveryAdminContext,
        request: RecoveryResumeRequest,
    ) -> RecoveryAdminResult {
        let _request = request;
        let ready = context.coordinator().map(|_| ());
        let failed = ready.is_err();
        self.entered
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(ready)
            .unwrap();
        if failed {
            return Err(RecoveryAdminError::Unavailable);
        }
        self.release.wait();
        Err(RecoveryAdminError::Unsupported)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admitted_job_survives_client_cancellation_and_shutdown_joins_it() {
    let fixture = Fixture::new();
    let (entered, started) = tokio::sync::oneshot::channel();
    let handler = Arc::new(ParkedHandler {
        entered: std::sync::Mutex::new(Some(entered)),
        release: std::sync::Barrier::new(2),
    });
    let mut services = BackgroundServices::default();
    let diagnostics = CoreGraphRecovery::with_admin_handler(handler.clone())
        .start(fixture.startup_inputs(), &mut services)
        .await
        .unwrap();
    let reply = diagnostics
        .recovery_admin()
        .resume(fixture.request("parked"))
        .unwrap();
    started.await.unwrap().unwrap();
    assert!(
        diagnostics.has_pending_work(),
        "running manual job must participate in drain"
    );
    drop(reply);
    assert!(
        fixture
            .inputs
            .runtime
            .reserve_automatic_activation("parked")
            .is_err()
    );
    services.request_stop();
    // The worker, not the canceled reply future or stop signal, owns the token.
    assert!(
        fixture
            .inputs
            .runtime
            .reserve_automatic_activation("parked")
            .is_err()
    );
    handler.release.wait();
    services.shutdown().await.unwrap();
    assert!(!diagnostics.has_pending_work());
    assert!(
        fixture
            .inputs
            .runtime
            .reserve_automatic_activation("parked")
            .is_ok()
    );
}

#[tokio::test]
async fn mailbox_accepts_64_requests_while_the_automatic_worker_is_occupied() {
    let fixture = Fixture::new();
    let (actor, receiver) = RecoveryAdminActor::channel();
    let host = fixture.inputs.host.lock().unwrap();
    // Keep the receiver unpolled and host mutex held, exactly as during a
    // synchronous automatic attempt. Mailbox admission cannot wait on either.
    let replies = (0..64)
        .map(|id| {
            actor
                .resume(fixture.request(&format!("graph-{id}")))
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert!(matches!(
        actor.retry_automatic("overflow".into()),
        Err(RecoveryAdminError::Busy)
    ));
    assert!(
        fixture
            .inputs
            .runtime
            .reserve_automatic_activation("graph-0")
            .is_err()
    );
    assert!(
        fixture
            .inputs
            .runtime
            .reserve_automatic_activation("capacity")
            .is_err()
    );
    drop(host);
    drop(receiver);
    for reply in replies {
        assert_eq!(reply.await, Err(RecoveryAdminError::Stopped));
    }
    assert!(
        fixture
            .inputs
            .runtime
            .reserve_automatic_activation("capacity")
            .is_ok()
    );
}

#[tokio::test]
async fn automatic_attempt_cannot_prepare_or_decline_a_manual_reserved_graph() {
    let fixture = Fixture::new();
    let coordinator = StartupCoordinator::new(
        StartupInputs {
            runtime: &fixture.inputs.runtime,
            storage: &fixture.inputs.storage,
            writer: &fixture.inputs.writer,
            options: &fixture.inputs.options,
            projects: &fixture.inputs.projects,
        },
        fixture.inputs.startup.try_clone().unwrap(),
        RecoveryCatalog::default(),
    )
    .unwrap();
    let manual = fixture.request("contested");
    let component = ComponentStatus {
        manifest_id: "contested".into(),
        runs: vec![],
        disposition: Disposition::AwaitingAuthority,
    };
    assert!(matches!(
        attempt(
            &coordinator,
            &fixture.inputs.runtime,
            &fixture.inputs.host,
            &component
        ),
        AutomaticAttempt::Contended
    ));
    drop(manual);
    let automatic = fixture
        .inputs
        .runtime
        .reserve_automatic_activation("contested")
        .unwrap();
    assert!(
        fixture
            .inputs
            .runtime
            .reserve_manual_activation(
                "contested",
                GraphEffectKey {
                    operation_id: "manual-loser".into(),
                    attempt_nonce: "attempt".into(),
                },
                0
            )
            .is_err()
    );
    fixture
        .inputs
        .runtime
        .check_automatic_activation(&automatic)
        .unwrap();
    drop(automatic);
    assert!(
        fixture
            .inputs
            .runtime
            .reserve_manual_activation(
                "contested",
                GraphEffectKey {
                    operation_id: "manual-after-return".into(),
                    attempt_nonce: "attempt".into(),
                },
                0
            )
            .is_ok()
    );
    // Also exercise simultaneous admissions. Keep both results alive until
    // both calls return, so releasing the winner cannot let the loser win too.
    let start = std::sync::Barrier::new(2);
    let acquired = std::sync::Barrier::new(2);
    let runtime = &fixture.inputs.runtime;
    let (automatic, manual) = std::thread::scope(|scope| {
        let automatic = scope.spawn(|| {
            start.wait();
            let result = runtime.reserve_automatic_activation("concurrent");
            acquired.wait();
            result
        });
        let manual = scope.spawn(|| {
            start.wait();
            let result = runtime.reserve_manual_activation(
                "concurrent",
                GraphEffectKey {
                    operation_id: "concurrent-manual".into(),
                    attempt_nonce: "attempt".into(),
                },
                0,
            );
            acquired.wait();
            result
        });
        (automatic.join().unwrap(), manual.join().unwrap())
    });
    assert_eq!(
        usize::from(automatic.is_ok()) + usize::from(manual.is_ok()),
        1
    );
    for error in [automatic.err(), manual.err()].into_iter().flatten() {
        assert!(matches!(
            error,
            runtime::RuntimeError::ActivationReservationUnavailable {
                reason: runtime::ActivationReservationProblem::Contended
            }
        ));
    }
    assert!(
        storage::Database::open(&fixture.inputs.storage)
            .unwrap()
            .recovery_claims()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn pending_work_counts_retry_and_running_jobs_not_historical_manual_display() {
    let (actor, _receiver) = RecoveryAdminActor::channel();
    let diagnostics = RecoveryDiagnostics {
        report: Arc::new(RwLock::new(RecoveryStartupReport {
            scan: Default::default(),
            components: vec![RecoveryDiagnostic {
                manifest_id: "manual-idle".into(),
                runs: vec![],
                state: RecoveryState::Blocked,
                reason: Some(StartupBlocked::NeedsAttention),
                manual_continue: false,
            }],
        })),
        retry_count: Default::default(),
        retry_ids: Default::default(),
        jobs: Default::default(),
        admin: Arc::new(actor),
    };
    assert!(!diagnostics.has_pending_work());
    let historical = diagnostics.snapshot();
    assert!(!diagnostics.automatic_retry_pending("manual-idle"));
    diagnostics.publish_retry(&BTreeSet::from(["actual-retry".to_owned()]));
    assert!(diagnostics.has_pending_work());
    assert!(diagnostics.automatic_retry_pending("actual-retry"));
    assert!(!diagnostics.automatic_retry_pending("manual-idle"));
    assert_eq!(diagnostics.snapshot(), historical);
    diagnostics.publish_retry(&BTreeSet::new());
    assert!(!diagnostics.automatic_retry_pending("actual-retry"));
    let job = admin::JobGuard::start(&diagnostics.jobs, &Default::default());
    assert!(diagnostics.has_pending_work());
    drop(job);
    assert!(!diagnostics.has_pending_work());
}

#[tokio::test]
async fn consecutive_job_contexts_reuse_the_initial_fence_without_reinstalling_it() {
    let fixture = Fixture::new();
    let coordinator = StartupCoordinator::new(
        StartupInputs {
            runtime: &fixture.inputs.runtime,
            storage: &fixture.inputs.storage,
            writer: &fixture.inputs.writer,
            options: &fixture.inputs.options,
            projects: &fixture.inputs.projects,
        },
        fixture.inputs.startup.try_clone().unwrap(),
        RecoveryCatalog::default(),
    )
    .unwrap();
    for _ in 0..2 {
        let job = RecoveryAdminContext::for_job(&coordinator, &fixture.inputs.host).unwrap();
        let coordinator = job.coordinator().unwrap();
        assert!(coordinator.scan().unwrap().components.is_empty());
    }
    assert!(
        fixture.inputs.runtime.fence_graph_lane_recovery().is_err(),
        "original immutable fence is still installed"
    );
}

// Deliberate corruption/format fault injection, not the real old-build cutover
// fixture. None of these unsupported payloads should need a compatible decoder.
fn insert_unsupported_graph(fixture: &Fixture, id: &str, phase: Option<&str>, version: u32) {
    let db = rusqlite::Connection::open(&fixture.inputs.storage.db_path).unwrap();
    db.execute(
        "INSERT INTO recovery_manifests(manifest_id,schema_version,committed,superseded,member_count,edge_count,edges_json) VALUES(?1,?2,1,0,1,0,'invalid JSON')",
        rusqlite::params![id, version],
    ).unwrap();
    db.execute("INSERT INTO recovery_members(manifest_id,run_id,incarnation,intent_revision,resume,record_json) VALUES(?1,?2,'old',0,1,'invalid JSON')", rusqlite::params![id, fixture.inputs.runtime.reserve_run_id().to_string()]).unwrap();
    if let Some(phase) = phase {
        db.execute(
            "INSERT INTO restart_transactions(restart_id,capture_id,revision,phase,metadata_json,old_builtin_tool_names_json,format_version) VALUES(?1,?2,7,?3,'invalid JSON','invalid JSON',1)",
            rusqlite::params![format!("tx-{id}"), format!("capture-{id}"), phase],
        ).unwrap();
        db.execute(
            "INSERT INTO restart_components(restart_id,manifest_id,disposition,revision) VALUES(?1,?2,'quarantined',3)",
            rusqlite::params![format!("tx-{id}"), id],
        ).unwrap();
    }
}

#[tokio::test]
async fn cold_scan_isolates_unsupported_and_corrupt_rows_without_decoding_old_completed() {
    let fixture = Fixture::new();
    insert_unsupported_graph(&fixture, "completed", Some("completed"), 1);
    insert_unsupported_graph(&fixture, "quarantined", Some("invalidated"), 1);
    insert_unsupported_graph(&fixture, "standalone", None, 1);
    insert_unsupported_graph(
        &fixture,
        "corrupt-current",
        None,
        storage::recovery::RECOVERY_SCHEMA_VERSION,
    );
    insert_unsupported_graph(
        &fixture,
        "mixed-format",
        Some("invalidated"),
        storage::recovery::RECOVERY_SCHEMA_VERSION,
    );
    let mut services = BackgroundServices::default();
    let diagnostics = CoreGraphRecovery
        .start(fixture.startup_inputs(), &mut services)
        .await
        .unwrap();
    let report = diagnostics.snapshot();
    let components = report["scan"]["components"].as_array().unwrap();
    assert_eq!(components.len(), 4);
    assert!(!components.iter().any(|c| c["manifest_id"] == "completed"));
    for id in [
        "quarantined",
        "standalone",
        "corrupt-current",
        "mixed-format",
    ] {
        let component = components.iter().find(|c| c["manifest_id"] == id).unwrap();
        assert_eq!(component["disposition"], "needs_attention", "{id}");
        assert!(!diagnostics.automatic_retry_pending(id));
    }
    assert!(!diagnostics.has_pending_work());
    assert!(fixture.inputs.runtime.list_agents().is_empty());
    services.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_legacy_discard_releases_prepared_reservation_and_scan_observes_superseded() {
    let fixture = Fixture::new();
    insert_unsupported_graph(&fixture, "completed-peer", Some("completed"), 1);
    insert_unsupported_graph(&fixture, "standalone", None, 1);
    let sql = rusqlite::Connection::open(&fixture.inputs.storage.db_path).unwrap();
    sql.execute("INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES('legacy-claim','standalone','prepared')", []).unwrap();
    sql.execute("INSERT INTO recovery_claim_members(claim_id,run_id,old_incarnation,reserved_revision,new_incarnation) SELECT 'legacy-claim',run_id,incarnation,0,'reserved' FROM recovery_members WHERE manifest_id='standalone'", []).unwrap();
    let coordinator = StartupCoordinator::new(
        StartupInputs {
            runtime: &fixture.inputs.runtime,
            storage: &fixture.inputs.storage,
            writer: &fixture.inputs.writer,
            options: &fixture.inputs.options,
            projects: &fixture.inputs.projects,
        },
        fixture.inputs.startup.try_clone().unwrap(),
        RecoveryCatalog::default(),
    )
    .unwrap();
    assert_eq!(
        coordinator.scan().unwrap().components[0].disposition,
        Disposition::NeedsAttention
    );
    assert_eq!(
        coordinator.prepare_existing("standalone").err(),
        Some(StartupBlocked::NeedsAttention)
    );
    let headers = storage::Database::open(&fixture.inputs.storage)
        .unwrap()
        .recovery_graph_headers()
        .unwrap();
    let expected = headers
        .into_iter()
        .find(|h| h.manifest_id == "standalone")
        .unwrap();
    fixture
        .inputs
        .writer
        .discard_legacy_recovery_graph(expected.clone())
        .unwrap();
    fixture
        .inputs
        .writer
        .discard_legacy_recovery_graph(expected)
        .unwrap();
    assert_eq!(
        coordinator.scan().unwrap().components[0].disposition,
        Disposition::Superseded
    );
    let state: String = sql
        .query_row(
            "SELECT state FROM recovery_claims WHERE claim_id='legacy-claim'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "released");
    assert!(fixture.inputs.runtime.list_agents().is_empty());
}

#[tokio::test]
async fn scan_does_not_report_an_unreadable_database_as_an_empty_inventory() {
    let fixture = Fixture::new();
    let coordinator = StartupCoordinator::new(
        StartupInputs {
            runtime: &fixture.inputs.runtime,
            storage: &fixture.inputs.storage,
            writer: &fixture.inputs.writer,
            options: &fixture.inputs.options,
            projects: &fixture.inputs.projects,
        },
        fixture.inputs.startup.try_clone().unwrap(),
        RecoveryCatalog::default(),
    )
    .unwrap();
    let sql = rusqlite::Connection::open(&fixture.inputs.storage.db_path).unwrap();
    sql.execute_batch("ALTER TABLE recovery_manifests RENAME TO unavailable_manifests")
        .unwrap();
    assert_eq!(
        coordinator.scan().err(),
        Some(StartupBlocked::StorageUnavailable)
    );
}
