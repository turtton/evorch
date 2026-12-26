//! Manual Resume through the product recovery actor: a graph the planned successor adopted and
//! prepared but did not activate is resumed by a verified local operator, with the audit
//! completed, while a request bound to anything else and a second resume of the activated graph
//! are refused.
use super::*;
use crate::recovery_service::CoreGraphRecovery;
use storage::recovery::{RecoveryClaimState, graph_control::GraphEffectKey};
use workbench_host::bootstrap::{
    TestSeams,
    core_startup::{
        CoreBootMode, CoreStartupFuture, CoreStartupHook, CoreStartupInputs, RecoveryAdminError,
        RecoveryResumeRequest,
    },
    services::BackgroundServices,
};
use workbench_protocol::namespaces::lifecycle::owned_graphs::{
    GraphAuthorityProblem, GraphProblemDetail,
};

/// The product hook on the successor of a planned restart. A manual admission reached the graph
/// before the automatic attempt, so the attempt finds the graph contended and leaves its
/// Prepared claim to the operator.
struct PlannedSuccessor {
    manifest: String,
    earlier: std::sync::Mutex<Option<runtime::ManualActivationReservation>>,
}
impl CoreStartupHook for PlannedSuccessor {
    fn start<'a>(
        &'a self,
        inputs: CoreStartupInputs,
        services: &'a mut BackgroundServices,
    ) -> CoreStartupFuture<'a> {
        assert!(matches!(inputs.mode, CoreBootMode::PlannedHandoff));
        let earlier = inputs
            .runtime
            .reserve_manual_activation(
                &self.manifest,
                GraphEffectKey {
                    operation_id: "earlier-manual".into(),
                    attempt_nonce: "earlier".into(),
                },
                0,
            )
            .unwrap();
        *self.earlier.lock().unwrap() = Some(earlier);
        CoreGraphRecovery.start(inputs, services)
    }
}

fn claim(config: &StorageConfig) -> RecoveryClaimState {
    storage::Database::open(config)
        .unwrap()
        .recovery_claims()
        .unwrap()
        .remove(0)
        .state
}

#[tokio::test]
async fn a_prepared_graph_is_resumed_once_with_its_audit_completed() {
    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    let startup = root.join("startup");
    std::fs::create_dir_all(&startup).unwrap();
    let options = BootstrapOptions {
        config_dir: root.clone(),
        project_root: startup,
        ownership_root: dir.sockets().to_path_buf(),
    };
    let config = StorageConfig {
        db_path: root.join("evorch-events.db"),
        ..Default::default()
    };
    let graph =
        crate::recovery_startup::tests::prepared_planned_graph(&options, &config, &root).await;
    let hook = PlannedSuccessor {
        manifest: graph.manifest.clone(),
        earlier: Default::default(),
    };
    let planned = workbench_host::bootstrap::planned::PlannedStorage::open(options)
        .await
        .unwrap();
    planned
        .runtime()
        .install_planned_recovery_fixture()
        .unwrap();
    let tx = planned.runtime().adopted_restart_transaction().unwrap();
    let adopted = planned.prepare_adopted(&tx.metadata.restart_id).unwrap();
    let mut boot = BootstrappedHost::open_adopted_for_core_with_test_seams(
        adopted,
        TestSeams {
            model: graph.model.clone(),
            sandbox: Arc::new(crate::restart::tests::restart_model::Direct),
        },
    )
    .await
    .unwrap();
    boot.activate_after_ready(&hook).await.unwrap();
    assert_eq!(boot.composition.storage.db_path, config.db_path);
    // The earlier admission ends without an effect; the claim is still Prepared.
    let earlier = hook.earlier.lock().unwrap().take().unwrap();
    runtime::ActivationReservation::from(earlier).confirm_graph_observation();
    assert_eq!(claim(&config), RecoveryClaimState::Prepared);

    let backend = Arc::new(HostBackend::new(boot.host.clone(), "manual-resume".into()));
    install(&Inputs::new(&boot, &backend));
    boot.admin.publish_for_test();
    let socket = dir.sockets().join("manual-resume.sock");
    let (stop, server) = serve(
        tokio::net::UnixListener::bind(&socket).unwrap(),
        backend.clone(),
    );
    let mut conn = Conn::open(&socket, "manual-resume").await;
    let reply = undisposed(&mut conn, "r-undisposed").await;
    let OwnedGraphsReply::Undisposed(UndisposedGraphs { references, .. }) =
        owned_graphs_reply(&reply)
    else {
        panic!("undisposed: {reply:?}");
    };
    assert_eq!(references.len(), 1);
    let view = detail(&mut conn, "r-detail", &references[0].graph_id).await;
    assert!(
        matches!(view.resume, ActionAvailability::Available),
        "{view:?}"
    );

    // The product leaf checks the binding itself: a request bound to another revision is refused
    // before any effect, and the claim stays Prepared.
    let mut stale = view.binding.clone();
    stale.graph.operation_id = id("op-stale");
    stale.graph.expected_revision = Revision(stale.graph.expected_revision.get() + 1);
    let effect = GraphEffectKey {
        operation_id: "op-stale".into(),
        attempt_nonce: "stale".into(),
    };
    let reservation = boot
        .runtime
        .reserve_manual_activation(
            &graph.manifest,
            effect.clone(),
            view.binding.expected_control_revision.get(),
        )
        .unwrap();
    let refused = boot
        .recovery_diagnostics
        .as_ref()
        .unwrap()
        .recovery_admin()
        .resume(RecoveryResumeRequest {
            manifest_id: graph.manifest.clone(),
            binding: stale,
            effect,
            reservation,
        })
        .unwrap()
        .await;
    assert_eq!(
        refused,
        Err(RecoveryAdminError::Blocked {
            problem: GraphAuthorityProblem::CurrentBindingRequired,
            detail: GraphProblemDetail::NeedsAttention,
        })
    );
    assert_eq!(claim(&config), RecoveryClaimState::Prepared);

    // A request naming no stored graph is refused before any write. Its observation ticket is
    // read back, so the graphs listing stays available and the graph can be reserved again.
    let effect = GraphEffectKey {
        operation_id: "op-missing".into(),
        attempt_nonce: "missing".into(),
    };
    let reservation = boot
        .runtime
        .reserve_manual_activation(
            &graph.manifest,
            effect.clone(),
            view.binding.expected_control_revision.get(),
        )
        .unwrap();
    let missing = boot
        .recovery_diagnostics
        .as_ref()
        .unwrap()
        .recovery_admin()
        .resume(RecoveryResumeRequest {
            manifest_id: "missing-manifest".into(),
            binding: view.binding.clone(),
            effect,
            reservation,
        })
        .unwrap()
        .await;
    assert_eq!(missing, Err(RecoveryAdminError::Unavailable));
    let reply = undisposed(&mut conn, "r-after-missing").await;
    assert!(
        matches!(
            owned_graphs_reply(&reply),
            OwnedGraphsReply::Undisposed(UndisposedGraphs { references, .. }) if references.len() == 1
        ),
        "{reply:?}"
    );
    assert_eq!(claim(&config), RecoveryClaimState::Prepared);

    // The operator's confirmed Resume activates the graph and completes its audit.
    let mut binding = view.binding.clone();
    binding.graph.operation_id = id("op-resume");
    let accepted = conn
        .call(&command(
            "op-resume",
            OwnedGraphsCommand::Resume(confirmed(binding.clone())),
        ))
        .await;
    assert!(
        matches!(
            accepted.result,
            ReplyResult::Success(ReplyPayload::Command(_))
        ),
        "{accepted:?}"
    );
    boot.admin.wait_for_request_slots().await;
    let outcome = storage::Database::read_admin_audit_record(&config, "op-resume")
        .unwrap()
        .and_then(|record| record.outcome);
    assert_eq!(outcome, Some(storage::admin_audit::AuditOutcome::Succeeded));
    assert_eq!(claim(&config), RecoveryClaimState::Activated);

    // The activated graph is not offered again, and a repeated Resume is refused.
    let again = conn
        .call(&command(
            "op-again",
            OwnedGraphsCommand::Resume(confirmed({
                let mut again = binding;
                again.graph.operation_id = id("op-again");
                again
            })),
        ))
        .await;
    assert_eq!(error_of(&again).0, ErrorCode::Conflict);
    assert_eq!(claim(&config), RecoveryClaimState::Activated);

    // The resumed run is this core's: the project configures no provider, so its first
    // admission fails and the run ends in Error rather than staying parked in the old core.
    assert_eq!(
        boot.runtime.wait(graph.run).await.unwrap(),
        runtime::AgentRunPhase::Error
    );
    let _ = stop.send(true);
    server.abort();
    boot.shutdown().await.unwrap();
}
