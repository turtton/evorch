//! Assertions against the real stdio relay on Unix sockets and Windows named pipes.
use std::{
    future::Future,
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command as Process},
    time::timeout,
};
use workbench_client::{ClientConfig, ClientError, StreamTransport, WorkbenchClient};
use workbench_protocol::{
    commands::{Command, CommandResult},
    errors::ErrorCode,
    handshake::{BuildInfo, Capability, LocalSurface, RejectReason},
    ids::ClientId,
    namespaces::{
        WorkspaceQuery,
        federation::{
            FederationCommand, FederationQuery, FederationReply, FederationResult, FetchJournal,
            OpenLane, PeerRegistered, RegisterPeer,
        },
    },
    queries::{Query, QueryReply},
};

pub async fn bounded<T>(operation: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(45), operation)
        .await
        .expect("federation operation timed out")
}

pub async fn reap(child: &mut Child) -> ExitStatus {
    match timeout(Duration::from_secs(20), child.wait()).await {
        Ok(status) => status.unwrap(),
        Err(_) => {
            let _ = child.start_kill();
            bounded(child.wait()).await.unwrap();
            panic!("federation child did not exit");
        }
    }
}

pub fn configure(dir: &std::path::Path, accept_peers: bool) {
    std::fs::write(
        dir.join("config.toml"),
        format!("[core]\nidle_grace_secs = 3600\n[federation]\naccept_peers = {accept_peers}\n"),
    )
    .unwrap();
}

/// A live instance must refuse rotation. Once stopped, it must return a new identifier.
pub async fn rotation(mut command: Process, previous: Option<&str>) {
    let output = bounded(command.kill_on_drop(true).output()).await.unwrap();
    if let Some(previous) = previous {
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let next = stdout
            .trim()
            .strip_prefix("federation instance rotated: ")
            .unwrap();
        assert!(!next.is_empty());
        assert_ne!(previous, next);
    } else {
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("a core is running for this configuration directory"),
            "{output:?}"
        );
    }
}

pub async fn start(mut command: Process) -> Child {
    let mut child = command
        .arg("--foreground")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready: serde_json::Value = serde_json::from_str(
        &bounded(lines.next_line())
            .await
            .unwrap()
            .expect("readiness line"),
    )
    .unwrap();
    assert_eq!(ready["status"], "ready");
    tokio::spawn(async move { while lines.next_line().await.ok().flatten().is_some() {} });
    child
}

pub struct Peer {
    pub client: WorkbenchClient,
    relay: Child,
    // The client can close its writer when it sees EOF. Hold another
    // writer until the relay exits to prove a blocked stdin cannot delay it.
    input: Stdio,
}

impl Peer {
    pub async fn connect(
        mut command: Process,
        require_federation: bool,
    ) -> Result<Self, ClientError> {
        let mut relay = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = relay.stdin.take().unwrap();
        #[cfg(unix)]
        let input = std::os::fd::AsFd::as_fd(&stdin)
            .try_clone_to_owned()
            .unwrap();
        #[cfg(windows)]
        let input = std::os::windows::io::AsHandle::as_handle(&stdin)
            .try_clone_to_owned()
            .unwrap();
        let transport = StreamTransport::new(relay.stdout.take().unwrap(), stdin);
        let mut config = ClientConfig::new(
            ClientId::new("peer").unwrap(),
            BuildInfo {
                name: "test".into(),
                version: "1".into(),
                revision: None,
            },
        );
        config.local_surface = Some(LocalSurface::Federation);
        if require_federation {
            config.required_capabilities.push(Capability::Federation);
        }
        match timeout(
            Duration::from_secs(20),
            WorkbenchClient::connect(transport, config),
        )
        .await
        {
            Ok(Ok(client)) => Ok(Self {
                client,
                relay,
                input: input.into(),
            }),
            result => {
                drop(input);
                let _ = relay.start_kill();
                reap(&mut relay).await;
                let Err(error) = result.expect("relay handshake timed out") else {
                    unreachable!()
                };
                Err(error)
            }
        }
    }

    pub async fn disconnect(self) {
        let Self {
            client,
            mut relay,
            input,
        } = self;
        drop((client, input));
        assert!(reap(&mut relay).await.success());
    }

    pub async fn expect_exit(mut self) {
        assert!(reap(&mut self.relay).await.success());
        drop(self);
    }
}

fn registration() -> Command {
    Command::Federation(FederationCommand::RegisterPeer(RegisterPeer {
        peer_id: "peer-a".into(),
    }))
}

pub async fn register(client: &WorkbenchClient) -> PeerRegistered {
    let reply = bounded(client.command(registration())).await.unwrap();
    match reply.result.map(|r| *r) {
        Some(CommandResult::Federation(FederationResult::Registered(r))) => r,
        other => panic!("expected a registration, got {other:?}"),
    }
}

pub async fn accepted(client: &WorkbenchClient) -> String {
    let peer = register(client).await;
    assert_eq!(peer.head_seq, 0);
    assert!(peer.anchor.is_none());
    let page = client
        .query(Query::Federation(FederationQuery::FetchJournal(
            FetchJournal {
                peer_id: "peer-a".into(),
                expected_instance: peer.instance_id.clone(),
                after_seq: 0,
                max_rows: 20,
                max_bytes: 65536,
            },
        )))
        .await
        .unwrap();
    let QueryReply::Federation(FederationReply::Journal(page)) = page else {
        panic!("expected a journal page");
    };
    assert_eq!(page.head_seq, 0);
    assert!(page.rows.is_empty());

    let opened = client
        .command(Command::Federation(FederationCommand::OpenRemoteLane(
            OpenLane {
                peer_id: "peer-a".into(),
                expected_instance: peer.instance_id.clone(),
                op_id: "open-1".into(),
                local_lane_id: "fed-lane-1".into(),
                remote_project_id: "no-such-project".into(),
                brief_json: serde_json::json!({
                    "objective": "implement",
                    "inputs": [],
                    "deliverables": [],
                    "acceptance_criteria": ["verified"],
                    "constraints": [],
                    "report_policy": "attached"
                })
                .to_string(),
            },
        )))
        .await;

    let Some(CommandResult::Federation(FederationResult::Op(result))) =
        opened.unwrap().result.map(|r| *r)
    else {
        panic!("missing open result")
    };
    assert!(!result.applied);
    assert_eq!(result.code, "project_unknown");

    let denied = client
        .query(Query::Workspace(WorkspaceQuery::ListProjects(
            Default::default(),
        )))
        .await;
    let Err(ClientError::Server(error)) = denied else {
        panic!("expected federation namespace refusal, got {denied:?}");
    };
    assert_eq!(error.code, ErrorCode::PermissionDenied);
    assert_eq!(error.message, "federation_surface_restricted");
    peer.instance_id
}

pub async fn disabled(relay: impl Fn() -> Process) {
    let rejected = match Peer::connect(relay(), true).await {
        Err(ClientError::HandshakeRejected(rejected)) => rejected,
        Err(error) => panic!("expected a capability rejection, got {error}"),
        Ok(peer) => {
            peer.disconnect().await;
            panic!("accepted a required federation capability");
        }
    };
    assert_eq!(rejected.reason, RejectReason::MissingCapabilities);
    assert_eq!(rejected.missing_capabilities.len(), 1);
    assert_eq!(
        rejected.missing_capabilities[0].as_str(),
        Capability::Federation.name()
    );
    let peer = Peer::connect(relay(), false).await.unwrap();
    let refused = bounded(peer.client.command(registration())).await;
    peer.disconnect().await;
    assert!(
        matches!(
            refused,
            Err(ClientError::UnsupportedCapability(Capability::Federation))
        ),
        "{refused:?}"
    );
}
