#![cfg(target_os = "linux")]
mod replay_recipe_tests;
use crate::admin_composition::{Inputs, capability::Publication};
use workbench_protocol::namespaces::lifecycle::restart::RestartRequest;
use workbench_protocol::{
    commands::Command,
    envelope::{
        Provenance, ReplyEnvelope, ReplyPayload, ReplyResult, RequestBody, RequestEnvelope, Surface,
    },
    errors::ErrorCode,
    handshake::Capability,
    ids::{ClientId, RequestId, SessionId},
    namespaces::lifecycle::{LifecycleCommand, LifecycleQuery, LifecycleReply, restart::*},
    queries::{Query, QueryReply},
    wire::Revision,
};
use workbench_web::{WebSession, WorkbenchBackend};
#[path = "../../../shared-test-support/composed_core.rs"]
pub(super) mod composed;
use crate::admin_composition::recovery::support;
use composed::{ComposedCore, masked_child};
use std::sync::Arc;
use support::{Conn, error_of, id, serve};

/// The product composition: status-only restart, clean stop and Update.
fn compose(core: &ComposedCore) -> Publication {
    crate::admin_composition::install(
        &Inputs::new(&core.host, &core.backend)
            .with_exit_context(&core.context)
            .with_stop(core.driver.stop_handle()),
    )
}

fn query(name: &str, query: RestartQuery) -> RequestEnvelope {
    envelope(
        name,
        RequestBody::Query(Query::Lifecycle(LifecycleQuery::Restart(query))),
    )
}
fn command(name: &str, command: RestartCommand) -> RequestEnvelope {
    envelope(
        name,
        RequestBody::Command(Command::Lifecycle(LifecycleCommand::Restart(command))),
    )
}
fn envelope(name: &str, body: RequestBody) -> RequestEnvelope {
    RequestEnvelope {
        request_id: RequestId::new(name).unwrap(),
        session_id: SessionId::new("session").unwrap(),
        body,
    }
}
fn view(reply: ReplyEnvelope) -> RestartReply {
    match reply.result {
        ReplyResult::Success(ReplyPayload::Query(QueryReply::Lifecycle(
            LifecycleReply::Restart(view),
        ))) => view,
        other => panic!("restart reply: {other:?}"),
    }
}
fn untouched(core: &ComposedCore) -> serde_json::Value {
    let db = storage::Database::open(core.host.storage_config()).unwrap();
    let binding = core
        .host
        .host
        .lock()
        .unwrap()
        .service()
        .lane_bindings()
        .observe();
    serde_json::json!({
        "transactions": db.restart_transactions().unwrap().iter().map(|t| (&t.metadata, t.phase, t.revision)).collect::<Vec<_>>(),
        "gate": format!("{:?}", core.host.runtime.quiesce_state()),
        "core": format!("{:?}", core.driver.restart.snapshot()),
        "bindings_current": binding.is_current(),
    })
}
/// A configured restart target without a real program behind it: the product
/// composition never lists or probes targets.
fn configured_target(root: &std::path::Path) {
    std::fs::write(
        root.join("config.toml"),
        format!(
            "[core.restart.targets.target]\npath = {:?}\n",
            root.join("target")
        ),
    )
    .unwrap();
}
#[tokio::test]
async fn installed_restart_is_published_and_unauthenticated_changes_never_reach_effects() {
    if masked_child().await {
        return;
    }
    let mut core = ComposedCore::new().await;
    configured_target(core.dir.path());
    support::seed(&core.host, core.host.storage_config(), true);
    assert_eq!(compose(&core), Publication::Published);
    assert!(core.host.admin.installed_facades().all());
    let socket = core.dir.sockets().join("wire");
    let (stop, server) = serve(
        tokio::net::UnixListener::bind(&socket).unwrap(),
        core.backend.clone(),
    );
    let conn = Conn::open(&socket, "restart-install").await;
    assert!(conn.hello.has(Capability::SafeRestart));
    let before = untouched(&core);
    let binding = RestartBinding {
        target_id: id("target"),
        expected_core_epoch: core.host.admin.epoch(),
        target_revision: Revision(1),
        operation_id: id("published"),
        interrupt_on_timeout: false,
    };
    let request = command(
        "published",
        RestartCommand::Request(RestartRequest::Planned(RequestRestart {
            binding,
            confirmed: true,
        })),
    );
    let session = WebSession {
        session_id: SessionId::new("session").unwrap(),
        client_id: ClientId::new("web-human").unwrap(),
    };
    for context in [
        workbench_authority::IngressContext::unverified(Provenance::human(
            Surface::Web,
            ClientId::new("web-human").unwrap(),
        )),
        workbench_authority::IngressContext::unverified(Provenance::agent(
            workbench_protocol::ids::RunId::new("agent-run").unwrap(),
        )),
        workbench_authority::IngressContext::system(Provenance::agent(
            workbench_protocol::ids::RunId::new("agent-run").unwrap(),
        )),
    ] {
        let reply = core
            .backend
            .handle_request(&session, request.clone(), context)
            .await;
        assert_eq!(error_of(&reply).0, ErrorCode::PermissionDenied);
    }
    assert_eq!(untouched(&core), before);
    stop.send(true).unwrap();
    server.abort();
    core.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_composition_computes_the_description_the_stop_and_update_reuse() {
    if masked_child().await {
        return;
    }
    let mut core = ComposedCore::new().await;
    assert!(!core.context.description_cached());
    assert_eq!(compose(&core), Publication::Published);
    // The clean-stop metadata reads this cache on the lifecycle loop: no later ELF read.
    assert!(core.context.description_cached());
    assert_eq!(
        core.context.description().unwrap().handoff_format,
        core_instance::HANDOFF_FORMAT_VERSION
    );
    core.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn composition_without_the_exit_context_or_the_stop_owner_stays_unpublished() {
    if masked_child().await {
        return;
    }
    for with_context in [false, true] {
        let mut core = ComposedCore::new().await;
        let inputs = Inputs::new(&core.host, &core.backend);
        let inputs = if with_context {
            inputs.with_exit_context(&core.context)
        } else {
            inputs.with_stop(core.driver.stop_handle())
        };
        assert!(matches!(
            crate::admin_composition::install(&inputs),
            Publication::Blocked(installed) if !installed.restart
        ));
        assert!(!core.backend.update_installed());
        // A second registration panics, so this proves no clean-stop ingress was installed.
        core.host
            .admin
            .install_clean_stop(Arc::new(core.driver.stop_handle()));
        core.host.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn product_restart_leaf_answers_status_and_refuses_every_planned_operation() {
    if masked_child().await {
        return;
    }
    let mut core = ComposedCore::new().await;
    configured_target(core.dir.path());
    support::seed(&core.host, core.host.storage_config(), true);
    assert_eq!(compose(&core), Publication::Published);
    assert!(core.host.admin.installed_facades().all());
    let epoch = core.host.admin.epoch();
    let before = untouched(&core);
    let socket = core.dir.sockets().join("wire");
    let (stop, server) = serve(
        tokio::net::UnixListener::bind(&socket).unwrap(),
        core.backend.clone(),
    );
    let mut conn = Conn::open(&socket, "restart-status-only").await;
    assert!(conn.hello.has(Capability::SafeRestart));
    let planned = command(
        "planned",
        RestartCommand::Request(RestartRequest::Planned(RequestRestart {
            binding: RestartBinding {
                target_id: id("target"),
                expected_core_epoch: epoch,
                target_revision: Revision(1),
                operation_id: id("planned"),
                interrupt_on_timeout: false,
            },
            confirmed: true,
        })),
    );
    let cancel = command(
        "cancel",
        RestartCommand::Cancel(CancelRestart {
            restart_id: id("no-restart"),
            expected_core_epoch: epoch,
            expected_revision: Revision(1),
            operation_id: id("cancel"),
        }),
    );
    let interrupt = command(
        "interrupt",
        RestartCommand::Interrupt(InterruptShell {
            binding: InterruptBinding {
                restart_id: id("no-restart"),
                core_epoch: epoch,
                connection_epoch: epoch,
                run_incarnation: id("incarnation"),
                blocker_identity: id("blocker"),
                revision: Revision(1),
                phase: RestartPhase::WaitingSafePoint,
            },
            operation_id: id("interrupt"),
            confirmed: true,
        }),
    );
    for request in [
        query("targets", RestartQuery::Targets),
        planned,
        cancel,
        interrupt,
    ] {
        let reply = conn.call(&request).await;
        assert_eq!(
            error_of(&reply).0,
            ErrorCode::UnsupportedCapability,
            "{reply:?}"
        );
    }
    let RestartReply::Status(status) =
        view(conn.call(&query("status", RestartQuery::Status)).await)
    else {
        panic!("status")
    };
    assert_eq!(status.core_epoch, epoch);
    assert_eq!(untouched(&core), before);
    stop.send(true).unwrap();
    server.abort();
    core.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn product_status_keeps_the_admin_epoch_after_the_hello_projection_is_invalidated() {
    if masked_child().await {
        return;
    }
    let mut core = ComposedCore::new().await;
    let epoch = core.host.admin.epoch();
    core.backend.projection.invalidate();
    assert_ne!(core.backend.projection.instance_epoch(), epoch);
    assert_eq!(compose(&core), Publication::Published);
    let socket = core.dir.sockets().join("wire");
    let (stop, server) = serve(
        tokio::net::UnixListener::bind(&socket).unwrap(),
        core.backend.clone(),
    );
    let mut conn = Conn::open(&socket, "restart-epoch-status").await;
    assert_ne!(conn.hello.instance_epoch, epoch);
    let RestartReply::Status(status) =
        view(conn.call(&query("status", RestartQuery::Status)).await)
    else {
        panic!("status")
    };
    assert_eq!(status.core_epoch, epoch);
    stop.send(true).unwrap();
    server.abort();
    core.host.shutdown().await.unwrap();
}
