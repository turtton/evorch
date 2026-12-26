//! The lower layers on Windows, in real processes: a core (the harness) holds the single
//! instance and publishes its pipe, a second core is refused, a crashed one is replaced, and
//! the pipe's server verifies a client of another process.
//!
//! No step waits on a clock. Each ends on an event of another process (a control stage, a
//! child's exit, an accept, a completed read), and a hang is the runner's to end (nextest).
//! A step that fails kills its child and reports the child's status and stderr.
#![cfg(windows)]
use core_instance::{ConfigIdentity, PipeListener, bind_private_socket};
use core_launcher::{ConnectedCore, CoreBinary, Launcher};
use std::{
    future::Future,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::NamedPipeServer,
    process::{Child, Command},
    sync::Notify,
    task::{JoinHandle, JoinSet},
};
use workbench_protocol::{handshake::BuildInfo, ids::ClientId};

const HARNESS: &str = env!("CARGO_BIN_EXE_core-launch-harness");

/// The stages the harness processes reported, each with the reporting pid.
#[derive(Default)]
struct Events {
    seen: Mutex<Vec<(String, u32)>>,
    added: Notify,
}

impl Events {
    fn count(&self, stage: &str, pid: Option<u32>) -> usize {
        let seen = self.seen.lock().expect("events");
        seen.iter()
            .filter(|(s, p)| s == stage && pid.is_none_or(|pid| *p == pid))
            .count()
    }

    async fn until(&self, done: impl Fn(&Self) -> bool) {
        loop {
            // Registered before the check, so no event falls between the two.
            let added = self.added.notified();
            tokio::pin!(added);
            added.as_mut().enable();
            if done(self) {
                return;
            }
            added.await;
        }
    }
}

/// Ends only by a panic: its own, or one of a connection it serves.
async fn answer(mut listener: PipeListener, events: Arc<Events>) {
    let mut connections = JoinSet::new();
    loop {
        // `accept` only awaits the pipe's connect, so dropping it here loses nothing.
        let pipe = tokio::select! {
            accepted = listener.accept() => accepted.expect("accept on the control pipe"),
            Some(ended) = connections.join_next() => {
                ended.expect("serve a control connection");
                continue;
            }
        };
        let events = events.clone();
        connections.spawn(async move {
            let mut pipe = BufReader::new(pipe);
            let mut line = String::new();
            while pipe.read_line(&mut line).await.unwrap_or(0) != 0 {
                let event: serde_json::Value = serde_json::from_str(&line).expect("control event");
                let stage = event["stage"].as_str().expect("stage").to_owned();
                let pid = event["pid"].as_u64().expect("pid") as u32;
                events.seen.lock().expect("events").push((stage, pid));
                events.added.notify_waiters();
                line.clear();
                if pipe.get_mut().write_all(b"\n").await.is_err() {
                    break;
                }
            }
        });
    }
}

struct Rig {
    config: ConfigIdentity,
    events: Arc<Events>,
    /// The task answering the control pipe; a step fails if it ends.
    control: JoinHandle<()>,
    /// The harness, copied to where a launcher trusts it.
    core: PathBuf,
    _temp: tempfile::TempDir,
}

impl Rig {
    /// The harness reports every step on a control pipe and waits for the answer.
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temporary directory");
        let config = ConfigIdentity::new(&temp.path().join("config")).expect("config directory");
        let id = format!("{0}{0}", uuid::Uuid::new_v4().simple());
        let control = format!(r"\\.\pipe\evorch-core-{id}");
        std::fs::write(config.config_dir().join("control"), &control).expect("control name");
        std::fs::write(config.config_dir().join("runtime"), "unused").expect("runtime name");
        let listener = bind_private_socket(Path::new(&control)).expect("bind control pipe");
        let events = Arc::new(Events::default());
        let control = tokio::spawn(answer(listener, events.clone()));
        let core = temp.path().join("bin").join("evorch-core.exe");
        std::fs::create_dir(temp.path().join("bin")).expect("binary directory");
        std::fs::copy(HARNESS, &core).expect("copy the harness");
        Self {
            config,
            events,
            control,
            core,
            _temp: temp,
        }
    }

    fn launcher(&self, name: &str) -> Launcher {
        let client = workbench_client::ClientConfig::new(
            ClientId::new(name).expect("client id"),
            BuildInfo {
                name: "test".into(),
                version: "1".into(),
                revision: None,
            },
        );
        let binary = CoreBinary::explicit(&self.core).expect("trusted harness");
        Launcher::new(self.config.clone(), binary, client).expect("launcher")
    }
}

/// A failed step: its stage, the error, and a pipe it still holds.
type Failed = (&'static str, String, Option<NamedPipeServer>);

/// A harness process, killed if the test drops it.
struct Proc {
    label: &'static str,
    pid: u32,
    child: Child,
    stderr: JoinHandle<std::io::Result<Vec<u8>>>,
}

impl Proc {
    fn harness(label: &'static str, rig: &Rig, extra: &[&str]) -> Self {
        let mut child = Command::new(&rig.core)
            .arg("--config-dir")
            .arg(rig.config.config_dir())
            .args(extra)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start the harness");
        let pid = child.id().expect("a running child has a pid");
        let mut pipe = child.stderr.take().expect("piped stderr");
        // Drained beside the test, so a full pipe never stalls the child.
        let stderr = tokio::spawn(async move {
            let mut out = Vec::new();
            pipe.read_to_end(&mut out).await.map(|_| out)
        });
        Self {
            label,
            pid,
            child,
            stderr,
        }
    }

    /// Runs one step while the child and the control task live. A step that fails, or either
    /// of them ending first (reported as stage `before`), fails the test with the child's
    /// diagnostics.
    async fn step<T>(
        &mut self,
        before: &'static str,
        control: &mut JoinHandle<()>,
        work: impl Future<Output = Result<T, Failed>>,
    ) -> T {
        let (stage, error, pipe) = tokio::select! {
            // A finished step counts even if the child has ended since.
            biased;
            result = work => match result {
                Ok(value) => return value,
                Err(failed) => failed,
            },
            // Before the child: a child may end because the control task did.
            ended = control => (before, format!("the control task ended first: {ended:?}"), None),
            status = self.child.wait() => (before, format!("the child ended first: {status:?}"), None),
        };
        self.fail(stage, error, pipe).await
    }

    async fn fail(&mut self, stage: &str, error: String, pipe: Option<NamedPipeServer>) -> ! {
        // Killed before the pipe closes. It may already have ended, which is not an error.
        let _ = self.child.start_kill();
        drop(pipe);
        let status = self.child.wait().await;
        let stderr = (&mut self.stderr)
            .await
            .map(|read| read.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()));
        panic!(
            "{stage} failed: {label} (pid {pid}), status {status:?}: {error}\nstderr: {stderr:?}",
            label = self.label,
            pid = self.pid,
        );
    }

    /// Waits until `done` holds for the reported events.
    async fn until(&mut self, stage: &'static str, rig: &mut Rig, done: impl Fn(&Events) -> bool) {
        self.step(stage, &mut rig.control, async {
            rig.events.until(done).await;
            Ok(())
        })
        .await;
    }

    /// Connects to this core. `MAX` sets no deadline (tokio treats an overflowing one as far
    /// future): this is called only after `ready`, and a core that ends fails the step.
    async fn connect(
        &mut self,
        stage: &'static str,
        launcher: &Launcher,
        control: &mut JoinHandle<()>,
    ) -> ConnectedCore {
        self.step(stage, control, async {
            match launcher.connect_existing(Duration::MAX).await {
                Ok(Some(connected)) => Ok(connected),
                Ok(None) => Err((stage, "no core answered".to_owned(), None)),
                Err(e) => Err((stage, format!("{e:?}"), None)),
            }
        })
        .await
    }
}

fn epoch(core: &ConnectedCore) -> u64 {
    core.client.server_hello().instance_epoch.0
}

#[tokio::test(flavor = "multi_thread")]
async fn one_core_is_started_shared_exclusive_and_replaced_after_a_crash() {
    let mut rig = Rig::new();
    let mut a = Proc::harness("core A", &rig, &[]);
    let pid = a.pid;
    a.until("ready", &mut rig, |e| e.count("ready", Some(pid)) > 0)
        .await;
    let first = a
        .connect("first connect", &rig.launcher("first"), &mut rig.control)
        .await;
    assert_eq!(first.peer_pid, Some(pid), "the pipe's server is the core");
    assert_eq!(
        rig.events.count("scan-clean", None),
        1,
        "the core's child ran its check"
    );
    let second = rig.launcher("second");
    let shared = a.connect("second connect", &second, &mut rig.control).await;
    assert_eq!(
        (shared.peer_pid, epoch(&shared)),
        (Some(pid), epoch(&first))
    );

    let mut rival = Proc::harness("rival core", &rig, &[]);
    // The rival reports to the control pipe too, so it cannot end without the control task.
    let status = tokio::select! {
        biased;
        status = rival.child.wait() => Ok(status),
        ended = &mut rig.control => Err(ended),
    };
    let status = match status {
        Ok(status) => status,
        Err(ended) => {
            let error = format!("the control task ended first: {ended:?}");
            rival.fail("rival", error, None).await
        }
    };
    if status.as_ref().ok().and_then(|s| s.code()) != Some(2) {
        rival
            .fail("rival", "expected exit 2, already running".into(), None)
            .await;
    }

    let before = epoch(&first);
    // Every client handle must be released before the crash, so that no connection
    // keeps the pipe name alive for the successor.
    drop(first);
    drop(shared);
    a.until("release of both connections", &mut rig, |e| {
        e.count("closed", Some(pid)) == e.count("accepted", Some(pid))
    })
    .await;
    a.child.start_kill().expect("kill core A");
    a.child.wait().await.expect("reap core A");

    let mut b = Proc::harness("core B", &rig, &[]);
    let next_pid = b.pid;
    b.until("successor ready", &mut rig, |e| {
        e.count("ready", Some(next_pid)) > 0
    })
    .await;
    let next = b
        .connect("successor connect", &second, &mut rig.control)
        .await;
    assert_eq!(next.peer_pid, Some(next_pid));
    assert_ne!(epoch(&next), before);
    // The killed core left its record behind, and the successor has replaced it. A record
    // names no pid: the connection above tried its pipe first and found the successor's pid.
    let record = rig
        .config
        .read_record()
        .expect("read the endpoint record")
        .expect("the successor published a record");
    assert_eq!(
        (record.epoch, record.socket),
        (epoch(&next), next.endpoint.clone())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_verifies_a_client_of_another_process_after_its_hello() {
    let mut rig = Rig::new();
    let name = rig.config.default_socket().expect("product pipe name");
    let mut listener = bind_private_socket(&name).expect("bind product pipe");
    let mut client = Proc::harness("client", &rig, &["--client"]);
    let (pipe, hello) = client
        .step("before hello", &mut rig.control, async {
            let mut pipe = listener
                .accept()
                .await
                .map_err(|e| ("accept", format!("{e:?}"), None))?;
            let len = match pipe.read_u32().await {
                Ok(len) => len,
                Err(e) => return Err(("hello length", format!("{e:?}"), Some(pipe))),
            };
            let mut hello = vec![0; len as usize];
            if let Err(e) = pipe.read_exact(&mut hello).await {
                return Err(("hello body", format!("{e:?}"), Some(pipe)));
            }
            Ok((pipe, hello))
        })
        .await;
    serde_json::from_slice::<serde_json::Value>(&hello).expect("the hello is JSON");
    workbench_authority::verify_unix_peer(&pipe).expect("peer verification");
    // Ended before the pipe closes: a client that loses it would go on to start a core.
    client.child.start_kill().expect("kill the client");
    client.child.wait().await.expect("reap the client");
}
