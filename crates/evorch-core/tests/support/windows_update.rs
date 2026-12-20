//! Exercise the installed Core's verified desktop gate, ownership slot and
//! pinned pair on a real local pipe before any destructive update action.
use core_instance::ConfigIdentity;
use core_launcher::{CoreBinary, Launcher, update_paths};
use std::{path::Path, time::Duration};
use workbench_client::{ClientConfig, ClientError, WorkbenchClient};
use workbench_protocol::{
    commands::{Command, CommandResult},
    errors::ErrorCode,
    handshake::{BuildInfo, LocalSurface},
    ids::ClientId,
    namespaces::lifecycle::{
        AdminId, LifecycleCommand, LifecycleQuery, LifecycleReply, LifecycleResult,
        update::{PrepareUpdate, UpdateCommand, UpdateQuery, UpdateReply},
    },
    queries::{Query, QueryReply},
    wire::InstanceEpoch,
};

async fn connect(root: &Path, surface: Option<LocalSurface>, pid: u32) -> WorkbenchClient {
    let mut config = ClientConfig::new(
        ClientId::new(format!("update-fixture-{}", uuid::Uuid::new_v4())).unwrap(),
        BuildInfo {
            name: "Windows update fixture".into(),
            version: "1".into(),
            revision: None,
        },
    );
    config.local_surface = surface;
    let launcher = Launcher::new(
        ConfigIdentity::new(&root.join("config")).unwrap(),
        CoreBinary::explicit(&root.join("bin/evorch-core.exe")).unwrap(),
        config,
    )
    .unwrap();
    let connection = launcher
        .connect_existing(Duration::from_secs(10))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(connection.peer_pid, Some(pid));
    connection.client
}

fn targets() -> Query {
    Query::Lifecycle(LifecycleQuery::Update(UpdateQuery::Targets))
}

fn build(name: &str, epoch: InstanceEpoch) -> Command {
    Command::Lifecycle(LifecycleCommand::Update(UpdateCommand::Prepare(
        PrepareUpdate {
            target_id: AdminId::new(name).unwrap(),
            expected_core_epoch: epoch,
            operation_id: AdminId::new(format!("fixture-{}", uuid::Uuid::new_v4())).unwrap(),
        },
    )))
}

fn expect(error: ClientError, code: ErrorCode) {
    let ClientError::Server(error) = error else {
        panic!("expected a Core error: {error:?}")
    };
    assert_eq!(error.code, code, "{error:?}");
}

pub async fn check(root: &Path, next: &Path, pid: u32) {
    for surface in [None, Some(LocalSurface::Cli)] {
        let client = connect(root, surface, pid).await;
        expect(
            client.query(targets()).await.unwrap_err(),
            ErrorCode::PermissionDenied,
        );
        let epoch = client.server_hello().instance_epoch;
        expect(
            client.command(build("bundle", epoch)).await.unwrap_err(),
            ErrorCode::PermissionDenied,
        );
    }
    let desktop = || connect(root, Some(LocalSurface::Desktop), pid);
    let owner = desktop().await;
    let epoch = owner.server_hello().instance_epoch;
    let QueryReply::Lifecycle(LifecycleReply::Update(UpdateReply::Targets(list))) =
        owner.query(targets()).await.unwrap()
    else {
        panic!("missing targets")
    };
    assert_eq!(list.core_epoch, epoch);
    assert_eq!(
        list.targets
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["bundle", "links"]
    );
    let stale = InstanceEpoch(if epoch.0 == 1 { 2 } else { 1 });
    for (target, requested, code) in [
        ("bundle", stale, ErrorCode::StaleEpoch),
        ("links", epoch, ErrorCode::Conflict),
    ] {
        expect(
            owner.command(build(target, requested)).await.unwrap_err(),
            code,
        );
    }
    let reply = owner.command(build("bundle", epoch)).await.unwrap();
    let Some(CommandResult::Lifecycle(LifecycleResult::UpdatePrepared(pair))) =
        reply.result.as_deref()
    else {
        panic!("no prepared result")
    };
    pair.validate().unwrap();
    assert_eq!(pair.target_id.as_str(), "bundle");
    assert_eq!(pair.core_epoch, epoch);
    assert!(pair.link.is_none() && pair.schema_upgrade.is_none());
    let checked = update_paths::inspect_output(
        next,
        Path::new("evorch-gui.exe"),
        Path::new("evorch-core.exe"),
    )
    .unwrap();
    assert_eq!(Path::new(&pair.root), checked.root);
    for (reported, actual) in [(&pair.gui, checked.gui), (&pair.core, checked.core)] {
        assert_eq!(reported.identity, actual.identity);
        assert_eq!(Path::new(&reported.path), actual.path);
    }
    let other = desktop().await;
    expect(
        other.command(build("bundle", epoch)).await.unwrap_err(),
        ErrorCode::Busy,
    );
    owner.query(targets()).await.unwrap();
    assert!(!root.join("config/update/links").exists());
}
