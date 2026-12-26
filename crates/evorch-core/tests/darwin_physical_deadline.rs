#![cfg(all(
    target_os = "macos",
    target_arch = "aarch64",
    feature = "bootstrap-test-support"
))]
//! ADR 0054 step 5 on aarch64-darwin: the ticket's own physical deadline is armed right after
//! inspection, before the first image read, and the same guard carries into physical Adopt. A
//! successor blocked inside Adopt is ended at the sealed deadline (exit 70) without drops or
//! adoption. Real exec through the bootstrap harness, with IPC checkpoints instead of elapsed
//! time; the runner owns hang detection.
use core_instance::{ConfigIdentity, Instance, LaunchGuard};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};
use storage::recovery::restart::RestartPhase;

struct Fixture {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    data: tempfile::TempDir,
    sockets: test_socket_dir::SocketDir,
    _owners: test_socket_dir::SocketDir,
}

impl Fixture {
    fn new() -> Self {
        let data = tempfile::tempdir().unwrap();
        let sockets = test_socket_dir::SocketDir::new();
        let owners = test_socket_dir::SocketDir::new();
        std::fs::create_dir(data.path().join("project")).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_core-bootstrap-harness"))
            .arg("--config-dir")
            .arg(data.path().join("config"))
            .arg("--project")
            .arg(data.path().join("project"))
            .arg("--owners")
            .arg(owners.path())
            .arg("--ipc-parent")
            .arg(sockets.path())
            .arg("--scenario")
            .arg("physical_deadline")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input,
            output,
            data,
            sockets,
            _owners: owners,
        }
    }
    fn event(&mut self, status: &str) -> Value {
        let mut line = String::new();
        assert_ne!(self.output.read_line(&mut line).unwrap(), 0, "{status}");
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["status"], status, "{value}");
        value
    }
    fn advance(&mut self) {
        self.input.write_all(b"continue\n").unwrap();
        self.input.flush().unwrap();
    }
    fn identity(&self) -> ConfigIdentity {
        ConfigIdentity::new(&self.data.path().join("config")).unwrap()
    }
    fn excludes_second_core(&self) {
        let launch = LaunchGuard::acquire(&self.identity()).unwrap();
        assert!(!launch.lifetime_available().unwrap());
        assert!(matches!(
            Instance::acquire(&launch, self.sockets.path()),
            Err(core_instance::InstanceError::AlreadyRunning)
        ));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            self.child.kill().unwrap();
        }
        self.child.wait().unwrap();
    }
}

#[test]
fn a_successor_blocked_before_its_first_image_read_is_ended_at_the_sealed_deadline() {
    let mut f = Fixture::new();
    let exec = f.event("exec");
    let blocked = f.event("physical_blocked");
    // The same process image was replaced in place (SETEXEC), still single-threaded.
    assert_eq!(f.child.id() as u64, exec["pid"].as_u64().unwrap());
    assert_eq!(blocked["threads"], 1);
    let start = blocked["restarting_ns"].as_u64().unwrap();
    let end = blocked["deadline_ns"].as_u64().unwrap();
    assert_eq!(end - start, 120_000_000_000);
    f.excludes_second_core();
    f.advance(); // The sealed deadline - 1ns while the image read stays blocked.
    f.event("before_deadline");
    assert!(f.child.try_wait().unwrap().is_none());
    f.excludes_second_core();
    f.advance(); // The sealed deadline itself.
    assert_eq!(f.child.wait().unwrap().code(), Some(70));
    assert!(!f.data.path().join("config/physical-dropped").exists());
    let launch = LaunchGuard::acquire(&f.identity()).unwrap();
    assert!(launch.lifetime_available().unwrap());
    let database = storage::Database::open(&storage::StorageConfig {
        db_path: f.data.path().join("config/evorch-events.db"),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        database
            .restart_transaction("restart")
            .unwrap()
            .unwrap()
            .phase,
        RestartPhase::Armed
    );
}
