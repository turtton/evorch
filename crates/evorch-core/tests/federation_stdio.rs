//! ADR 0050: a federation peer reaches a real core through `evorch-core connect-stdio`.
use std::{os::unix::fs::PermissionsExt, process::Stdio};
use tokio::io::{AsyncBufReadExt, BufReader};
use workbench_client::{ClientConfig, ClientError, StreamTransport, WorkbenchClient};
use workbench_protocol::commands::{Command, CommandResult};
use workbench_protocol::handshake::{BuildInfo, Capability, LocalSurface};
use workbench_protocol::ids::ClientId;
use workbench_protocol::namespaces::WorkspaceQuery;
use workbench_protocol::namespaces::federation::{
    FederationCommand, FederationQuery, FederationReply, FederationResult, FetchJournal, OpenLane,
    RegisterPeer,
};
use workbench_protocol::queries::{Query, QueryReply};

struct Core {
    dir: test_socket_dir::SplitDir,
    child: tokio::process::Child,
}

impl Core {
    async fn start(accept_peers: bool) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[core]\nidle_grace_secs = 3600\n[federation]\naccept_peers = {accept_peers}\n"
            ),
        )
        .unwrap();
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_evorch-core"))
            .args(["--config-dir", dir.path().to_str().unwrap(), "--foreground"])
            .envs(Self::env(&dir))
            .current_dir(dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let ready: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().expect("readiness line"))
                .unwrap();
        assert_eq!(ready["status"], "ready");
        // Keep draining so the core never blocks on a full pipe.
        tokio::spawn(async move { while lines.next_line().await.ok().flatten().is_some() {} });
        Self { dir, child }
    }

    fn env(dir: &test_socket_dir::SplitDir) -> Vec<(&'static str, std::ffi::OsString)> {
        vec![
            ("XDG_STATE_HOME", dir.sockets().join("state").into()),
            ("XDG_RUNTIME_DIR", dir.sockets().into()),
            (
                "DBUS_SESSION_BUS_ADDRESS",
                test_support::absent_user_bus(dir.sockets()).into(),
            ),
        ]
    }

    fn relay(&self) -> tokio::process::Command {
        let mut relay = tokio::process::Command::new(env!("CARGO_BIN_EXE_evorch-core"));
        relay
            .args([
                "connect-stdio",
                "--config-dir",
                self.dir.path().to_str().unwrap(),
            ])
            .envs(Self::env(&self.dir))
            .current_dir(self.dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        relay
    }

    async fn connect(&self, require_federation: bool) -> Result<WorkbenchClient, ClientError> {
        self.connect_with_relay(require_federation)
            .await
            .map(|(client, relay)| {
                // The relay lives as long as the client holds its pipes.
                std::mem::forget(relay);
                client
            })
    }

    async fn connect_with_relay(
        &self,
        require_federation: bool,
    ) -> Result<(WorkbenchClient, tokio::process::Child), ClientError> {
        let mut relay = self.relay().spawn().unwrap();
        let transport =
            StreamTransport::new(relay.stdout.take().unwrap(), relay.stdin.take().unwrap());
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
        let client = WorkbenchClient::connect(transport, config).await?;
        Ok((client, relay))
    }
}

fn registered(
    result: Option<Box<CommandResult>>,
) -> workbench_protocol::namespaces::federation::PeerRegistered {
    match result.map(|r| *r) {
        Some(CommandResult::Federation(FederationResult::Registered(r))) => r,
        other => panic!("expected a registration, got {other:?}"),
    }
}

// Given: a core that accepts peers and a relay process in front of it
// When: a peer registers, fetches an empty journal, opens a lane in an unknown project and
//       asks for something outside the federation namespace
// Then: the frames pass through the relay untouched, registration returns the instance, the
//       open is refused with `project_unknown` and the other namespace is denied
#[tokio::test]
async fn a_peer_registers_and_fetches_through_the_relay() {
    let core = Core::start(true).await;
    let client = core.connect(true).await.unwrap();
    let reply = client
        .command(Command::Federation(FederationCommand::RegisterPeer(
            RegisterPeer {
                peer_id: "peer-a".into(),
            },
        )))
        .await
        .unwrap();
    let peer = registered(reply.result);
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
    let text = format!("{opened:?}");
    assert!(text.contains("project_unknown"), "{text}");

    let denied = client
        .query(Query::Workspace(WorkspaceQuery::ListProjects(
            Default::default(),
        )))
        .await;
    assert!(
        denied.is_err(),
        "the federation surface may only use its own namespace"
    );
}

// Given: a core that does not accept peers
// When: a peer requires the federation capability
// Then: the core does not offer it and the connection is refused
#[tokio::test]
async fn a_core_that_does_not_accept_peers_does_not_offer_federation() {
    let core = Core::start(false).await;
    assert!(core.connect(true).await.is_err());
    let client = core.connect(false).await.unwrap();
    let refused = client
        .command(Command::Federation(FederationCommand::RegisterPeer(
            RegisterPeer {
                peer_id: "peer-a".into(),
            },
        )))
        .await;
    assert!(refused.is_err());
}

// Given: a directory no core runs for
// When: the relay starts
// Then: it exits with status 3 and writes nothing to stdout
#[tokio::test]
async fn the_relay_does_not_start_a_core() {
    let dir = test_socket_dir::SplitDir::new();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_evorch-core"))
        .args([
            "connect-stdio",
            "--config-dir",
            dir.path().to_str().unwrap(),
        ])
        .envs(Core::env(&dir))
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
}

// Given: a stopped core whose database was restored
// When: `federation rotate-instance` runs while the core is stopped, and while one runs
// Then: it gives a new instance ID after the stop and fails while a core holds the launch guard
#[tokio::test]
async fn rotate_instance_needs_a_stopped_core_and_changes_the_instance() {
    let mut core = Core::start(true).await;
    let first = {
        let client = core.connect(true).await.unwrap();
        let reply = client
            .command(Command::Federation(FederationCommand::RegisterPeer(
                RegisterPeer {
                    peer_id: "peer-a".into(),
                },
            )))
            .await
            .unwrap();
        registered(reply.result).instance_id
    };
    let rotate = |core: &Core| {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_evorch-core"));
        command
            .args([
                "federation",
                "rotate-instance",
                "--config-dir",
                core.dir.path().to_str().unwrap(),
            ])
            .envs(Core::env(&core.dir))
            .current_dir(core.dir.path());
        command
    };
    assert!(!rotate(&core).output().await.unwrap().status.success());
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(core.child.id().unwrap() as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(core.child.wait().await.unwrap().success());
    let output = rotate(&core).output().await.unwrap();
    assert!(output.status.success(), "{output:?}");
    let new = String::from_utf8(output.stdout).unwrap();
    assert!(!new.trim().is_empty());
    assert!(!new.contains(&first));
}

// Given: a relay whose peer keeps its end of stdin open
// When: the core it relays to stops
// Then: the relay process ends by itself, so the peer sees the disconnect instead of a
//       connection that never closes
#[tokio::test]
async fn a_relay_ends_when_its_core_stops_even_if_stdin_stays_open() {
    let mut core = Core::start(true).await;
    let (client, mut relay) = core.connect_with_relay(true).await.unwrap();
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(core.child.id().unwrap() as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(core.child.wait().await.unwrap().success());
    // The hang watchdog of the test runner bounds this wait.
    assert!(relay.wait().await.unwrap().success());
    drop(client);
}
