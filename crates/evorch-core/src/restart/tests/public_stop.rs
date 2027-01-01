use super::*;
use crate::{
    backend::HostBackend,
    lifecycle::LifecycleDriver,
    restart::clean_stop::{CleanStopOrigin, CleanStopProgress},
};
use std::collections::BTreeMap;
use storage::admin_audit::{AuditOutcome, AuditState};
use tokio::{net::UnixStream, sync::watch};
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_host::admin::{
    AdminAccepted, AdminFacade, AdminInspection, AdminIntent, AdminIo, AdminQuery, AdminView,
    CommitAdmission, VerifiedConnection,
};
use workbench_protocol::{
    commands::{CommandReply, CommandResult},
    errors::WorkbenchError,
    handshake::{BuildInfo, LocalSurface},
    ids::ClientId,
    namespaces::lifecycle::{
        AdminId, AdminOperationState, LifecycleResult,
        restart::{RequestCleanStop, StopFact, StopRejection, StopTerminal},
    },
};

struct PlannedLeaf;
impl AdminFacade for PlannedLeaf {
    fn inspect<'a>(
        &'a self,
        _: &'a AdminIntent,
        _: &'a VerifiedConnection,
    ) -> AdminIo<'a, AdminInspection> {
        unreachable!("clean stop takes the owner inbox, not the planned leaf")
    }
    fn query<'a>(&'a self, _: &'a AdminQuery, _: &'a VerifiedConnection) -> AdminIo<'a, AdminView> {
        unreachable!("not a planned query")
    }
    fn commit(
        &self,
        _: AdminIntent,
        _: AdminInspection,
        _: CommitAdmission,
        _: &VerifiedConnection,
    ) -> Result<AdminAccepted, WorkbenchError> {
        unreachable!("not a planned commit")
    }
}

fn publish(host: &BootstrappedHost, driver: &LifecycleDriver) -> Arc<HostBackend> {
    host.admin.install_restart(Arc::new(PlannedLeaf));
    host.admin
        .install_clean_stop(Arc::new(driver.stop_handle()));
    host.admin.publish_for_test();
    let backend = Arc::new(HostBackend::new(host.host.clone(), "stop-races".into()));
    backend.advertise_management();
    backend
}

async fn connect(
    backend: &Arc<HostBackend>,
    goodbye: &watch::Sender<bool>,
    name: &str,
) -> (
    WorkbenchClient,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let (client, server) = UnixStream::pair().unwrap();
    let server = tokio::spawn(crate::unix::connection(
        server,
        backend.clone(),
        goodbye.subscribe(),
    ));
    let mut config = ClientConfig::new(
        ClientId::new(name).unwrap(),
        BuildInfo {
            name: "stop-races".into(),
            version: "0".into(),
            revision: None,
        },
    );
    config.local_surface = Some(LocalSurface::Cli);
    let client = WorkbenchClient::connect(UnixTransport::new(client), config)
        .await
        .unwrap();
    (client, server)
}

fn intent(client: &WorkbenchClient, name: &str) -> RequestCleanStop {
    RequestCleanStop {
        expected_core_epoch: client.server_hello().instance_epoch,
        operation_id: AdminId::new(name).unwrap(),
        confirmed: true,
        observation: None,
    }
}

fn state(reply: CommandReply) -> AdminOperationState {
    match reply.result.as_deref() {
        Some(CommandResult::Lifecycle(LifecycleResult::Accepted(receipt))) => receipt.state,
        _ => panic!("expected a management receipt: {reply:?}"),
    }
}

#[tokio::test]
async fn started_public_stop_loses_to_capture_and_cold_reconciles_unknown() {
    let (dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let mut driver = LifecycleDriver::new(&host);
    let core = driver.restart.clone();
    let backend = publish(&host, &driver);
    let goodbye = watch::channel(false).0;
    let (client, server) = connect(&backend, &goodbye, "capture-race-owner").await;
    let (other, other_server) = connect(&backend, &goodbye, "capture-race-other").await;
    let request = intent(&client, "started-before-planned-capture");
    let key = request.operation_id.as_str().to_owned();
    let mut fact = client.observe_clean_stop(&request).unwrap();
    let unrelated = other.observe_clean_stop(&request).unwrap();
    assert_eq!(
        state(client.request_clean_stop(request).await.unwrap()),
        AdminOperationState::Started
    );

    // The durable Start is complete; leave the handoff queued while planned
    // crosses the real capture boundary. No sleep or worker-order assumption.
    let planned = core.request_planned(BTreeMap::new()).unwrap();
    core.wait_sealed(planned).await.unwrap();
    let tx = finalization::transaction(&host);
    core.start_finalization_without_target(planned, &mut host, tx)
        .unwrap();
    assert_eq!(core.snapshot().phase, RestartPhase::Capturing);
    let meta = clean_stop::metadata(&host);
    assert!(
        driver
            .decide_next_public_stop_for_test(|| {
                core.request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
            })
            .await
            .is_none()
    );
    let received = fact
        .wait_for(|f| f.decision.is_some())
        .await
        .unwrap()
        .clone();
    assert_eq!(
        received.decision,
        Some(StopFact::OwnerRejected {
            reason: StopRejection::Busy
        })
    );
    assert!(received.terminal.is_none());
    goodbye.send_replace(true);
    server.await.unwrap().unwrap();
    other_server.await.unwrap().unwrap();
    other.closed().await;
    assert!(
        unrelated.borrow().decision.is_none() && unrelated.borrow().terminal.is_none(),
        "other connection must not see the rejection: {:?}",
        *unrelated.borrow()
    );

    let db_path = host.storage_config().db_path.clone();
    let read_audit = || {
        storage::Database::open_read_only(&db_path)
            .unwrap()
            .admin_audit_record(&key)
            .unwrap()
            .unwrap()
    };
    let started = read_audit();
    assert_eq!(started.state, AuditState::Started);
    assert_eq!((started.restart_id, started.outcome), (None, None));
    assert!(
        core.wait_finalization(planned).await.is_err(),
        "fixture cannot exec a successor"
    );
    core.transition_to_shutdown();
    let _ = host.shutdown().await;
    let resources = core.0.state.lock().unwrap().finalization.clone().unwrap();
    resources.lock().await.cleanup().await.unwrap();
    drop((client, other, backend, host, driver, core, resources));
    let root = dir.path().canonicalize().unwrap();
    let mut cold = BootstrappedHost::open_for_core(
        BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: root.join("o"),
        },
        &crate::recovery_service::CoreGraphRecovery,
    )
    .await
    .unwrap();
    let reconciled = read_audit();
    assert_eq!(reconciled.state, AuditState::Finished);
    assert_eq!(
        (reconciled.restart_id, reconciled.outcome),
        (None, Some(AuditOutcome::Unknown))
    );
    cold.shutdown().await.unwrap();
}

#[tokio::test]
async fn started_public_stop_rejected_after_shutdown_began_and_cold_reconciles_unknown() {
    let (dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let mut driver = LifecycleDriver::new(&host);
    let core = driver.restart.clone();
    let backend = publish(&host, &driver);
    let goodbye = watch::channel(false).0;
    let (client, server) = connect(&backend, &goodbye, "shutdown-race-owner").await;
    let (other, other_server) = connect(&backend, &goodbye, "shutdown-race-other").await;
    let request = intent(&client, "started-before-shutdown");
    let key = request.operation_id.as_str().to_owned();
    let mut fact = client.observe_clean_stop(&request).unwrap();
    let unrelated = other.observe_clean_stop(&request).unwrap();
    assert_eq!(
        state(client.request_clean_stop(request).await.unwrap()),
        AdminOperationState::Started
    );

    // The durable Start is complete; leave the handoff queued while another
    // shutdown takes the exit. No sleep or worker-order assumption.
    core.transition_to_shutdown();
    let meta = clean_stop::metadata(&host);
    assert!(
        driver
            .decide_next_public_stop_for_test(|| {
                core.request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
            })
            .await
            .is_none()
    );
    let received = fact
        .wait_for(|f| f.decision.is_some())
        .await
        .unwrap()
        .clone();
    assert_eq!(
        received.decision,
        Some(StopFact::OwnerRejected {
            reason: StopRejection::Busy
        })
    );
    assert!(received.terminal.is_none());
    goodbye.send_replace(true);
    server.await.unwrap().unwrap();
    other_server.await.unwrap().unwrap();
    other.closed().await;
    assert!(
        unrelated.borrow().decision.is_none() && unrelated.borrow().terminal.is_none(),
        "other connection must not see the rejection: {:?}",
        *unrelated.borrow()
    );

    let db_path = host.storage_config().db_path.clone();
    let read_audit = || {
        storage::Database::open_read_only(&db_path)
            .unwrap()
            .admin_audit_record(&key)
            .unwrap()
            .unwrap()
    };
    let started = read_audit();
    assert_eq!(started.state, AuditState::Started);
    assert_eq!((started.restart_id, started.outcome), (None, None));
    host.shutdown().await.unwrap();
    drop((client, other, backend, host, driver, core));
    let root = dir.path().canonicalize().unwrap();
    let mut cold = BootstrappedHost::open_for_core(
        BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: root.join("o"),
        },
        &crate::recovery_service::CoreGraphRecovery,
    )
    .await
    .unwrap();
    let reconciled = read_audit();
    assert_eq!(reconciled.state, AuditState::Finished);
    assert_eq!(
        (reconciled.restart_id, reconciled.outcome),
        (None, Some(AuditOutcome::Unknown))
    );
    cold.shutdown().await.unwrap();
}

#[derive(Default)]
struct HeldProvider {
    entered: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl runtime::AgentModel for HeldProvider {
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "stop-race".into()
    }
    fn requires_admission(&self) -> bool {
        false
    }
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        self.entered.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn delayed_public_accept_ack_emits_no_audit_after_cut_and_barrier_is_next_to_seal() {
    use storage::test_support::CleanStopWriterStep as Step;
    let model = Arc::new(HeldProvider::default());
    let (_dir, mut host) = boot_composition(model.clone(), true).await;
    let mut driver = LifecycleDriver::new(&host);
    let core = driver.restart.clone();
    let backend = publish(&host, &driver);
    let goodbye = watch::channel(false).0;
    let (client, server) = connect(&backend, &goodbye, "audit-race").await;
    let _run = clean_stop::start_chat(&host, "in-flight-provider");
    model.entered.notified().await;
    let first = intent(&client, "primary-stop");
    let mut terminal = client.observe_clean_stop(&first).unwrap();
    assert_eq!(
        state(client.request_clean_stop(first).await.unwrap()),
        AdminOperationState::Started
    );
    let meta = clean_stop::metadata(&host);
    let writer = host.storage_writer().clone();
    let op = driver
        .decide_next_public_stop_for_test(|| {
            core.request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
        })
        .await
        .unwrap();
    let accepted = terminal
        .wait_for(|f| f.decision.is_some())
        .await
        .unwrap()
        .clone();
    let Some(StopFact::OwnerAccepted {
        observation: Some(observation),
    }) = accepted.decision
    else {
        panic!("primary owner must be in natural wait: {accepted:?}");
    };

    let steps = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (held, entered) = tokio::sync::oneshot::channel();
    let held = std::sync::Mutex::new(Some((held, released)));
    writer
        .observe_clean_stop_for_test(Arc::new({
            let steps = steps.clone();
            move |step| {
                steps.lock().unwrap().push(step.clone());
                if matches!(&step, Step::BeforeAcceptAck(id) if id == "second-stop") {
                    let (held, released) = held.lock().unwrap().take().unwrap();
                    let _ = held.send(());
                    let _ = released.recv();
                }
            }
        }))
        .unwrap();
    let mut second = intent(&client, "second-stop");
    second.observation = Some(observation);
    let second_request = {
        let client = client.clone();
        tokio::spawn(async move { client.request_clean_stop(second).await })
    };
    entered.await.unwrap();
    // This is the owner's input from its signal receiver. Wait for the
    // owner's interrupt progress, not a scheduling delay, before releasing ACK.
    op.observe_signals(1);
    op.subscribe()
        .wait_for(|progress| matches!(progress, CleanStopProgress::Interrupted))
        .await
        .unwrap();
    let at_cut = steps.lock().unwrap().len();
    drop(release);
    assert!(second_request.await.unwrap().is_err());
    let result = op.finished().await;
    assert!(
        matches!(result, CleanStopProgress::Sealed { .. }),
        "{result:?}"
    );
    goodbye.send_replace(true);
    server.await.unwrap().unwrap();
    client.closed().await;
    assert!(matches!(
        terminal.borrow().terminal,
        Some(StopTerminal::Sealed { .. })
    ));
    let steps = steps.lock().unwrap();
    assert!(
        steps[..at_cut].contains(&Step::AuditAccept("second-stop".into())),
        "{steps:?}"
    );
    assert!(
        !steps[at_cut..]
            .iter()
            .any(|step| matches!(step, Step::AuditAccept(_) | Step::OtherAudit)),
        "{steps:?}"
    );
    assert!(steps.ends_with(&[Step::Barrier, Step::Seal]), "{steps:?}");
}
