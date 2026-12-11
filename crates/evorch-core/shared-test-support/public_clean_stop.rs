//! Exercise actual process exit, not a second runtime inside the predecessor.
use super::{
    product_exec::{
        artifact::ProductArtifact,
        env::IsolatedEnv,
        launch::{KEY_ENV, ProductLaunch, ProductProcess, Ready},
        measure::{ms, quantile},
        wire::MockProvider,
    },
    public_restart_product::connect,
};
use rustix::process::Signal;
use std::time::{Duration, Instant};
use workbench_protocol::handshake::LocalSurface;

pub(super) struct PublicSeal {
    pub id: workbench_protocol::namespaces::lifecycle::AdminId,
    pub revision: u64,
    operation: String,
}

pub(super) async fn interrupt_natural_wait(
    socket: &std::path::Path,
    cli: &workbench_client::WorkbenchClient,
    desktop: &workbench_client::WorkbenchClient,
) -> PublicSeal {
    use workbench_client::{ClientError, restart::session::RestartAdmin};
    use workbench_protocol::{
        errors::ErrorCode,
        namespaces::lifecycle::{
            AdminId,
            restart::{RequestCleanStop, StopFact, StopTerminal},
        },
    };
    let admin = RestartAdmin::new(cli);
    let epoch = admin.status().await.unwrap().core_epoch;
    let request = |id, observation| RequestCleanStop {
        expected_core_epoch: epoch,
        operation_id: AdminId::new(id).unwrap(),
        confirmed: true,
        observation,
    };
    let initial = request("first-lane-stop", None);
    let mut watched = cli.observe_clean_stop(&initial).unwrap();
    cli.request_clean_stop(initial.clone()).await.unwrap();
    let accepted = watched
        .wait_for(|p| p.decision.is_some())
        .await
        .unwrap()
        .clone();
    let Some(StopFact::OwnerAccepted {
        observation: Some(observation),
    }) = accepted.decision
    else {
        panic!("natural wait not available: {accepted:?}")
    };
    // The listener has been dropped by the time the first acceptance is visible.
    assert!(tokio::net::UnixStream::connect(socket).await.is_err());
    cli.request_clean_stop(initial).await.unwrap();
    let foreign = request("foreign-observation", Some(observation.clone()));
    assert!(matches!(
        desktop.request_clean_stop(foreign).await,
        Err(ClientError::Server(error)) if error.code == ErrorCode::Conflict
    ));
    let observe_only = request("late-first-intent", None);
    let mut late = desktop.observe_clean_stop(&observe_only).unwrap();
    desktop.request_clean_stop(observe_only).await.unwrap();
    let observed = late
        .wait_for(|p| p.decision.is_some())
        .await
        .unwrap()
        .clone();
    assert!(matches!(observed.decision, Some(StopFact::AlreadyStopping {
        observation: Some(bound),
    }) if bound != observation));
    assert!(
        watched.borrow().terminal.is_none(),
        "a replay or first intent ended natural wait"
    );

    let cut = request("end-lane-natural-wait", Some(observation));
    let mut result = cli.observe_clean_stop(&cut).unwrap();
    let terminal = async {
        tokio::select! {
            _ = cli.closed() => {},
            _ = result.wait_for(|p| p.terminal.is_some() || matches!(p.decision,
                Some(StopFact::OwnerRejected { .. })
            )) => {},
        }
        result.borrow().clone()
    };
    let (reply, update) = tokio::join!(cli.request_clean_stop(cut.clone()), terminal);
    assert!(!matches!(reply, Err(ClientError::Server(_))), "{reply:?}");
    let Some(StopTerminal::Sealed {
        seal_id,
        seal_revision,
    }) = update.terminal
    else {
        panic!("the explicit cut did not seal: {update:?}");
    };
    assert!(matches!(
        update.decision,
        Some(StopFact::OwnerAccepted { observation: None })
    ));
    PublicSeal {
        id: seal_id,
        revision: seal_revision.get(),
        operation: cut.operation_id.as_str().into(),
    }
}

pub(super) async fn stop_on_socket(socket: &std::path::Path, operation: &str) -> PublicSeal {
    stop_on_socket_with(socket, operation, || {})
        .await
        .unwrap_or_else(|terminal| panic!("expected genuine seal, got {terminal:?}"))
}

pub(super) async fn stop_on_socket_with(
    socket: &std::path::Path,
    operation: &str,
    after_accept: impl FnOnce(),
) -> Result<PublicSeal, workbench_protocol::namespaces::lifecycle::restart::StopTerminal> {
    use workbench_client::{ClientError, restart::session::RestartAdmin};
    use workbench_protocol::namespaces::lifecycle::{
        AdminId,
        restart::{RequestCleanStop, StopFact, StopTerminal},
    };
    let client = connect(socket, operation, LocalSurface::Cli).await;
    let request = RequestCleanStop {
        expected_core_epoch: RestartAdmin::new(&client)
            .status()
            .await
            .unwrap()
            .core_epoch,
        operation_id: AdminId::new(operation).unwrap(),
        confirmed: true,
        observation: None,
    };
    let mut watch = client.observe_clean_stop(&request).unwrap();
    let command = client.request_clean_stop(request);
    tokio::pin!(command);
    let mut pending = true;
    let mut after_accept = Some(after_accept);
    loop {
        let update = watch.borrow_and_update().clone();
        if matches!(update.decision, Some(StopFact::OwnerAccepted { .. }))
            && let Some(after_accept) = after_accept.take()
        {
            after_accept();
        }
        if let Some(terminal) = update.terminal {
            assert!(matches!(
                update.decision,
                Some(StopFact::OwnerAccepted { .. })
            ));
            let StopTerminal::Sealed {
                seal_id,
                seal_revision,
            } = terminal
            else {
                return Err(terminal);
            };
            return Ok(PublicSeal {
                id: seal_id,
                revision: seal_revision.get(),
                operation: operation.into(),
            });
        }
        assert!(
            !matches!(update.decision, Some(StopFact::OwnerRejected { .. })),
            "{update:?}"
        );
        if matches!(
            client.connection_state(),
            workbench_client::ConnectionState::Closed(_)
        ) {
            if matches!(watch.has_changed(), Ok(true)) {
                continue;
            }
            panic!("EOF before confirmed seal: {update:?}");
        }
        tokio::select! {
            changed = watch.changed() => changed.unwrap(),
            _ = client.closed() => {},
            reply = &mut command, if pending => {
                pending = false;
                if let Err(ClientError::Server(error)) = reply { panic!("clean stop refused: {error:?}") }
            }
        }
    }
}

impl PublicSeal {
    /// A seal made by a stop this fixture did not send itself (the Update flow sends its own):
    /// read from the store, with the operation id the sender chose.
    pub fn new(
        id: workbench_protocol::namespaces::lifecycle::AdminId,
        revision: u64,
        operation: String,
    ) -> Self {
        Self {
            id,
            revision,
            operation,
        }
    }

    pub fn check_before_boot(&self, db: &storage::Database) {
        use storage::admin_audit::{AuditOperation, AuditState};
        let audit = db.admin_audit_record(&self.operation).unwrap().unwrap();
        assert_eq!(audit.accepted.operation, AuditOperation::RestartRequest);
        assert_eq!(audit.state, AuditState::Started);
        assert_eq!(audit.restart_id, None);
        assert_eq!(audit.outcome, None);
        let header = db
            .restart_headers()
            .unwrap()
            .into_iter()
            .find(|h| h.restart_id == self.id.as_str())
            .unwrap();
        let row = header.authority.unwrap();
        let seal = db
            .read_clean_stop_seal(self.id.as_str(), row.storage_version)
            .unwrap();
        assert_eq!(seal.id(), self.id.as_str());
        assert_eq!(seal.revision(), self.revision);
        assert_eq!(
            row.adopted_epoch, None,
            "no successor appeared before explicit boot"
        );
    }

    pub fn check_adopted(&self, db: &storage::Database, epoch: u64) {
        use storage::admin_audit::{AuditOutcome, AuditState};
        let audit = db.admin_audit_record(&self.operation).unwrap().unwrap();
        assert_eq!(audit.state, AuditState::Finished);
        assert_eq!(audit.restart_id, None);
        assert_eq!(audit.outcome, Some(AuditOutcome::Unknown));
        let header = db
            .restart_headers()
            .unwrap()
            .into_iter()
            .find(|h| h.restart_id == self.id.as_str())
            .unwrap();
        assert!(header.revision > self.revision);
        let row = header.authority.unwrap();
        assert_eq!(row.seal_revision, Some(self.revision));
        assert_eq!(row.adopted_epoch, Some(epoch));
    }
}

pub(super) fn boot<'a>(
    artifact: &'a ProductArtifact,
    env: &'a IsolatedEnv,
) -> (ProductProcess<'a>, Ready) {
    let mut product = ProductLaunch::new(artifact, env)
        .env("RUST_LOG", "info,evorch_core=debug")
        .start()
        .unwrap();
    let ready = product.wait_ready_event().unwrap();
    (product, ready)
}

pub(super) fn observe_exit(mut product: ProductProcess<'_>) -> Instant {
    let status = product
        .process
        .wait_exit_event()
        .expect("product exit receipt");
    let at = Instant::now();
    let (report, _) = product.finish();
    assert!(
        status.success() && report.success(),
        "{status:?}: {}",
        report.stderr
    );
    assert!(report.orphans.is_empty(), "{report:?}");
    at
}

pub(super) struct EmptyTimings {
    fresh_ready: Duration,
    fresh_exit: Duration,
    warm_ready: Duration,
    warm_exit: Duration,
}

pub(super) fn empty_cycle(artifact: &ProductArtifact) -> EmptyTimings {
    let env = IsolatedEnv::new();
    let provider = MockProvider::scripted(vec![]);
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let epoch = |ready: &Ready| {
        runtime.block_on(async {
            let client = connect(&ready.socket, "cold-observer", LocalSurface::Desktop).await;
            assert_eq!(client.server_hello().core.as_str(), ready.core);
            client.server_hello().instance_epoch.0
        })
    };

    let (first, first_ready) = boot(artifact, &env);
    let first_pid = first.pid();
    let first_epoch = epoch(&first_ready);
    let fresh_ready = first_ready.at.duration_since(first.started);
    let term = Instant::now();
    assert!(first.process.signal(Signal::TERM));
    let fresh_exit = observe_exit(first).duration_since(term);

    let (second, second_ready) = boot(artifact, &env);
    assert_ne!(second.pid(), first_pid);
    assert_eq!(second_ready.core, first_ready.core);
    assert_ne!(epoch(&second_ready), first_epoch);
    let warm_ready = second_ready.at.duration_since(second.started);
    let term = Instant::now();
    assert!(second.process.signal(Signal::TERM));
    let warm_exit = observe_exit(second).duration_since(term);
    assert!(provider.chat_requests().is_empty());
    EmptyTimings {
        fresh_ready,
        fresh_exit,
        warm_ready,
        warm_exit,
    }
}

pub(super) fn measure_empty_cycles(artifact: &ProductArtifact) {
    let samples = (0..20).map(|_| empty_cycle(artifact)).collect::<Vec<_>>();
    let labels = ["fresh_ready", "fresh_exit", "warm_ready", "warm_exit"];
    for (index, label) in labels.into_iter().enumerate() {
        let mut values = samples
            .iter()
            .map(|s| ms([s.fresh_ready, s.fresh_exit, s.warm_ready, s.warm_exit][index]))
            .collect::<Vec<_>>();
        report_timing(label, &mut values);
    }
}

pub(super) fn report_timing(label: &str, values: &mut [f64]) {
    values.sort_by(f64::total_cmp);
    println!(
        "{label},n={},p50_ms={:.3},p95_ms={:.3},p99_ms={:.3},max_ms={:.3}",
        values.len(),
        quantile(values, 0.50),
        quantile(values, 0.95),
        quantile(values, 0.99),
        values.last().unwrap(),
    );
}

pub(super) fn core_log(env: &IsolatedEnv, pid: i32) -> String {
    std::fs::read_to_string(env.state_dir().join(format!("evorch/logs/core-{pid}.log"))).unwrap()
}

pub(super) fn explicit_stop_survives_cold(artifact: &ProductArtifact) {
    use super::public_restart_product::{chat, until_waiting};
    use mock_openai::ScriptedResponse;
    use workbench_protocol::{
        commands::{Command, CommandDisposition, StopChat},
        ids::ThreadId,
        namespaces::ExecutionCommand,
    };

    let env = IsolatedEnv::new();
    let provider = MockProvider::scripted(vec![ScriptedResponse::text_stream(
        "before",
        "mock-model",
        ["before"],
    )]);
    env.write_product_config(&provider.base_url(), KEY_ENV);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (old, ready) = boot(artifact, &env);
    let (run, desktop, stream) = rt.block_on(async {
        let desktop = connect(&ready.socket, "stop-before-cut", LocalSurface::Desktop).await;
        let mut stream = crate::product_exec::wire::subscribe_all(&desktop).await;
        let run = desktop
            .command(chat("before-stop", "Become idle"))
            .await
            .unwrap()
            .run_id
            .unwrap();
        until_waiting(&desktop, &mut stream, run.as_str()).await;
        let reply = desktop
            .command(Command::Execution(ExecutionCommand::StopChat(
                StopChat::root_only(ThreadId::new("restart-thread").unwrap(), run.clone()),
            )))
            .await
            .unwrap();
        assert_eq!(reply.disposition, CommandDisposition::Accepted);
        (run, desktop, stream)
    });
    assert!(old.process.signal(Signal::TERM));
    observe_exit(old);
    drop((desktop, stream));
    let (new, _) = boot(artifact, &env);
    let db = storage::Database::open_read_only(&env.config_dir().join("evorch-events.db")).unwrap();
    let row = db.resume_intent(run.as_str()).unwrap().unwrap();
    let intent: runtime::quiesce::ResumeIntent = serde_json::from_str(&row.payload).unwrap();
    assert!(!intent.active);
    assert_eq!(
        intent.stop_reason,
        Some(runtime::quiesce::StopReason::OperatorStopped)
    );
    assert_eq!(provider.chat_requests().len(), 1);
    assert!(new.process.signal(Signal::TERM));
    observe_exit(new);
}
