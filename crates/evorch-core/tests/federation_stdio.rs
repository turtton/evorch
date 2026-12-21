//! ADR 0050: a federation peer reaches a real core through `evorch-core connect-stdio`.
#![cfg(unix)]

#[path = "support/federation_stdio.rs"]
mod stdio;
use std::os::unix::fs::PermissionsExt;
use stdio::{Peer, bounded, reap};

struct Core {
    dir: test_socket_dir::SplitDir,
    child: tokio::process::Child,
}

impl Core {
    async fn start(accept_peers: bool) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        stdio::configure(dir.path(), accept_peers);
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_evorch-core"));
        command
            .arg("--config-dir")
            .arg(dir.path())
            .envs(Self::env(&dir))
            .current_dir(dir.path());
        let child = stdio::start(command).await;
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
            .current_dir(self.dir.path());
        relay
    }

    async fn stop(&mut self) {
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(self.child.id().unwrap() as i32).unwrap(),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        assert!(reap(&mut self.child).await.success());
    }
}

// Given: a core that accepts peers and a relay process in front of it
// When: a peer registers, fetches an empty journal, opens a lane in an unknown project and
//       asks for something outside the federation namespace
// Then: the frames pass through the relay untouched, registration returns the instance, the
//       open is refused with `project_unknown` and the other namespace is denied
#[tokio::test]
async fn a_peer_registers_and_fetches_through_the_relay() {
    let mut core = Core::start(true).await;
    let peer = Peer::connect(core.relay(), true).await.unwrap();
    bounded(stdio::accepted(&peer.client)).await;
    peer.disconnect().await;
    core.stop().await;
}

// Given: a core that does not accept peers
// When: a peer requires the federation capability
// Then: the core does not offer it and the connection is refused
#[tokio::test]
async fn a_core_that_does_not_accept_peers_does_not_offer_federation() {
    let mut core = Core::start(false).await;
    stdio::disabled(|| core.relay()).await;
    core.stop().await;
}

// Given: a directory no core runs for
// When: the relay starts
// Then: it exits with status 3 and writes nothing to stdout
#[tokio::test]
async fn the_relay_does_not_start_a_core() {
    let dir = test_socket_dir::SplitDir::new();
    let output = bounded(
        tokio::process::Command::new(env!("CARGO_BIN_EXE_evorch-core"))
            .args([
                "connect-stdio",
                "--config-dir",
                dir.path().to_str().unwrap(),
            ])
            .envs(Core::env(&dir))
            .kill_on_drop(true)
            .output(),
    )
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
    let peer = Peer::connect(core.relay(), true).await.unwrap();
    let first = stdio::register(&peer.client).await.instance_id;
    peer.disconnect().await;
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
    stdio::rotation(rotate(&core), None).await;
    core.stop().await;
    stdio::rotation(rotate(&core), Some(&first)).await;
}

// Given: a relay whose peer keeps its end of stdin open
// When: the core it relays to stops
// Then: the relay process ends by itself, so the peer sees the disconnect instead of a
//       connection that never closes
#[tokio::test]
async fn a_relay_ends_when_its_core_stops_even_if_stdin_stays_open() {
    let mut core = Core::start(true).await;
    let peer = Peer::connect(core.relay(), true).await.unwrap();
    core.stop().await;
    peer.expect_exit().await;
}
