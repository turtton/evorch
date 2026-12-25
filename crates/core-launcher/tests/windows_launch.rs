//! SPIKE: the whole lower layer in real processes, with no product code: a launcher starts a
//! core (the harness), clients reach it through its pipe, a second core is refused, and the
//! server verifies a client of another process.
#![cfg(windows)]
use core_instance::{ConfigIdentity, PipeListener, bind_private_socket};
use core_launcher::{ConnectedCore, CoreBinary, LaunchStage, Launcher};
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use workbench_protocol::{handshake::BuildInfo, ids::ClientId};

const HARNESS: &str = env!("CARGO_BIN_EXE_core-launch-harness");
const LIMIT: Duration = Duration::from_secs(60);

/// Ends the processes a test started, whatever its result.
struct Kill(u32);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", &self.0.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct Rig {
    config: ConfigIdentity,
    stages: Arc<Mutex<Vec<String>>>,
    _temp: tempfile::TempDir,
}

impl Rig {
    /// The harness reports every step on a control pipe and waits for the answer.
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let config = ConfigIdentity::new(&temp.path().join("config")).unwrap();
        let id = format!("{0}{0}", uuid::Uuid::new_v4().simple());
        let control = format!(r"\\.\pipe\evorch-core-{id}");
        std::fs::write(config.config_dir().join("control"), &control).unwrap();
        std::fs::write(config.config_dir().join("runtime"), "unused").unwrap();
        let stages = Arc::new(Mutex::new(Vec::new()));
        let listener = bind_private_socket(Path::new(&control)).unwrap();
        tokio::spawn(answer(listener, stages.clone()));
        Self {
            config,
            stages,
            _temp: temp,
        }
    }

    fn launcher(&self, name: &str) -> Launcher {
        let client = workbench_client::ClientConfig::new(
            ClientId::new(name).unwrap(),
            BuildInfo {
                name: "spike".into(),
                version: "1".into(),
                revision: None,
            },
        );
        Launcher::with_socket(
            self.config.clone(),
            CoreBinary::explicit(Path::new(HARNESS)).unwrap(),
            client,
            self.config.default_socket().unwrap(),
        )
        .unwrap()
        .diagnostic_after(LIMIT)
    }

    fn harness(&self, extra: &[&str]) -> Child {
        Command::new(HARNESS)
            .arg("--config-dir")
            .arg(self.config.config_dir())
            .args(extra)
            .stdin(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn seen(&self, stage: &str) -> usize {
        let stages = self.stages.lock().unwrap();
        stages.iter().filter(|s| *s == stage).count()
    }
}

async fn answer(mut listener: PipeListener, stages: Arc<Mutex<Vec<String>>>) {
    while let Ok(pipe) = listener.accept().await {
        let stages = stages.clone();
        tokio::spawn(async move {
            let mut pipe = BufReader::new(pipe);
            let mut line = String::new();
            while pipe.read_line(&mut line).await.unwrap_or(0) != 0 {
                let event: serde_json::Value = serde_json::from_str(&line).unwrap();
                let stage = event["stage"].as_str().unwrap().to_owned();
                stages.lock().unwrap().push(stage);
                line.clear();
                if pipe.get_mut().write_all(b"\n").await.is_err() {
                    break;
                }
            }
        });
    }
}

fn epoch(core: &ConnectedCore) -> u64 {
    core.client.server_hello().instance_epoch.0
}

#[tokio::test(flavor = "multi_thread")]
async fn one_core_is_started_shared_exclusive_and_replaced_after_a_crash() {
    let rig = Rig::new();
    let spawned = Mutex::new(Vec::new());
    let first = rig
        .launcher("first")
        .connect_or_start_with_endpoint_observed(|stage| {
            if let LaunchStage::Spawned(pid) = stage {
                spawned.lock().unwrap().push(Kill(pid));
            }
        })
        .await
        .unwrap();
    let pid = first.peer_pid.unwrap();
    assert_eq!(
        spawned.lock().unwrap()[0].0,
        pid,
        "the pipe's owner is the core"
    );
    assert_eq!(
        rig.seen("scan-clean"),
        1,
        "the core's child has no launch lock"
    );

    let second = rig.launcher("second");
    let shared = second.connect_existing(LIMIT).await.unwrap().unwrap();
    assert_eq!(
        (shared.peer_pid, epoch(&shared)),
        (Some(pid), epoch(&first))
    );

    let mut rival = rig.harness(&[]);
    let _rival = Kill(rival.id());
    let status = tokio::task::spawn_blocking(move || rival.wait().unwrap())
        .await
        .unwrap();
    assert_eq!(
        status.code(),
        Some(2),
        "a second core is refused as already running"
    );

    let before = epoch(&first);
    drop(spawned.lock().unwrap().remove(0));
    let next = tokio::time::timeout(LIMIT, async {
        loop {
            // The killed core's pipe can outlive the kill for a moment.
            if let Ok(core) = second.connect_or_start_with_endpoint().await
                && core.peer_pid != Some(pid)
            {
                return core;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let _next = Kill(next.peer_pid.unwrap());
    assert_ne!(epoch(&next), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_verifies_a_client_of_another_process_after_its_hello() {
    let rig = Rig::new();
    let mut listener = bind_private_socket(&rig.config.default_socket().unwrap()).unwrap();
    let client = rig.harness(&["--client"]);
    let _client = Kill(client.id());
    let mut pipe = tokio::time::timeout(LIMIT, listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut hello = vec![0; pipe.read_u32().await.unwrap() as usize];
    pipe.read_exact(&mut hello).await.unwrap();
    assert!(serde_json::from_slice::<serde_json::Value>(&hello).is_ok());
    workbench_authority::verify_unix_peer(&pipe).unwrap();
}
