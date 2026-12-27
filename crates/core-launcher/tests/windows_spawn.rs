//! The launcher starts the core on Windows, in real processes. The harness is copied to
//! `bin\evorch-core.exe` and stands in for the core; it reports every step on a control pipe
//! and waits for the answer, which a test may withhold.
//!
//! No step waits on a clock. Each ends on an event of another process (a control stage, a
//! process's exit, a completed connect), and a hang is the runner's to end (nextest).
//! Every core a test started is ended through a handle before the test ends.
#![cfg(windows)]
use core_instance::{ConfigIdentity, PipeListener, bind_private_socket};
use core_launcher::{
    BudgetError, ConnectedCore, CoreBinary, CrashBudget, LaunchError, LaunchStage, Launcher,
};
use std::{
    fs,
    io::{self, Write},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{Notify, watch},
    task::{JoinHandle, JoinSet},
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};
use workbench_protocol::{handshake::BuildInfo, ids::ClientId};

const HARNESS: &str = env!("CARGO_BIN_EXE_core-launch-harness");

/// A process held by handle, so its pid cannot be reused while the test refers to it.
#[derive(Clone)]
struct Process(Arc<OwnedHandle>);

impl Process {
    /// Called while the process is alive (it waits for a control answer).
    fn open(pid: u32) -> Self {
        let access = PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        // SAFETY: opening by the pid of a live process.
        let handle = unsafe { OpenProcess(access, 0, pid) };
        assert!(!handle.is_null(), "{}", io::Error::last_os_error());
        // SAFETY: the open transfers the handle to us.
        Self(Arc::new(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }

    /// Blocks until the process has ended and returns its exit code.
    fn wait_blocking(&self) -> u32 {
        let mut code = 0;
        // SAFETY: a live process handle.
        unsafe {
            WaitForSingleObject(self.0.as_raw_handle(), INFINITE);
            assert_ne!(GetExitCodeProcess(self.0.as_raw_handle(), &mut code), 0);
        }
        code
    }

    fn terminate(&self) {
        // SAFETY: a live process handle. It fails if the process has already ended.
        unsafe { TerminateProcess(self.0.as_raw_handle(), 1) };
    }

    async fn exit_code(&self) -> u32 {
        let process = self.clone();
        tokio::task::spawn_blocking(move || process.wait_blocking())
            .await
            .expect("wait for the process")
    }
}

/// What the harness processes reported, and the stages whose answers are withheld.
struct Events {
    seen: Mutex<Vec<(String, u32, u32)>>,
    cores: Mutex<Vec<(u32, Process)>>,
    added: Notify,
    held: watch::Sender<Vec<&'static str>>,
}

impl Events {
    fn matching(&self, stage: &str, pid: Option<u32>) -> Vec<(u32, u32)> {
        let seen = self.seen.lock().expect("events");
        seen.iter()
            .filter(|(s, p, _)| s == stage && pid.is_none_or(|pid| *p == pid))
            .map(|(_, p, value)| (*p, *value))
            .collect()
    }

    fn count(&self, stage: &str) -> usize {
        self.matching(stage, None).len()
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

    fn hold(&self, stage: &'static str) {
        self.held.send_modify(|held| held.push(stage));
    }

    fn release(&self, stage: &str) {
        self.held.send_modify(|held| held.retain(|s| *s != stage));
    }

    async fn serve(self: Arc<Self>, pipe: tokio::net::windows::named_pipe::NamedPipeServer) {
        let mut pipe = BufReader::new(pipe);
        let mut held = self.held.subscribe();
        let mut line = String::new();
        while pipe.read_line(&mut line).await.unwrap_or(0) != 0 {
            let event: serde_json::Value = serde_json::from_str(&line).expect("control event");
            let stage = event["stage"].as_str().expect("stage").to_owned();
            let pid = event["pid"].as_u64().expect("pid") as u32;
            let value = event["value"].as_u64().expect("value") as u32;
            // A core's first report: it is alive until it is answered.
            if stage == "inherited" {
                let core = Process::open(pid);
                self.cores.lock().expect("cores").push((pid, core));
            }
            self.seen
                .lock()
                .expect("events")
                .push((stage.clone(), pid, value));
            self.added.notify_waiters();
            held.wait_for(|held| !held.iter().any(|h| *h == stage))
                .await
                .expect("the rig is alive");
            line.clear();
            if pipe.get_mut().write_all(b"\n").await.is_err() {
                break;
            }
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
        connections.spawn(events.clone().serve(pipe));
    }
}

/// A client harness process: its launcher starts the core if none runs.
struct Client {
    child: Child,
    pid: u32,
    stderr: PathBuf,
}

impl Client {
    async fn succeed(mut self) {
        let status = self.child.wait().await.expect("wait for the client");
        let stderr = fs::read_to_string(&self.stderr);
        assert!(status.success(), "{status}: {stderr:?}");
    }

    /// Fails the test when the client ends, for waits during which no client can finish:
    /// the reports waited for would then never come.
    async fn ended_early(&mut self) {
        let status = self.child.wait().await.expect("wait for the client");
        let stderr = fs::read_to_string(&self.stderr);
        panic!("the client ended early: {status}: {stderr:?}");
    }
}

struct Rig {
    config: ConfigIdentity,
    /// The harness, copied to where a launcher trusts it, under the core's name.
    core: PathBuf,
    events: Arc<Events>,
    control: JoinHandle<()>,
    temp: tempfile::TempDir,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.control.abort();
        for (_, core) in self.events.cores.lock().expect("cores").iter() {
            core.terminate();
            core.wait_blocking();
        }
    }
}

impl Rig {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temporary directory");
        // Spaces and non-ASCII names cross the core's command line.
        let config = ConfigIdentity::new(&temp.path().join("設定 dir")).expect("config directory");
        let bin = temp.path().join("bin");
        fs::create_dir(&bin).expect("binary directory");
        let core = bin.join("evorch-core.exe");
        fs::copy(HARNESS, &core).expect("copy the harness");
        let id = format!("{0}{0}", uuid::Uuid::new_v4().simple());
        let control = format!(r"\\.\pipe\evorch-core-{id}");
        fs::write(config.config_dir().join("control"), &control).expect("control name");
        fs::write(config.config_dir().join("runtime"), "unused").expect("runtime name");
        let listener = bind_private_socket(Path::new(&control)).expect("bind control pipe");
        let events = Arc::new(Events {
            seen: Mutex::default(),
            cores: Mutex::default(),
            added: Notify::new(),
            held: watch::Sender::new(Vec::new()),
        });
        let control = tokio::spawn(answer(listener, events.clone()));
        Self {
            config,
            core,
            events,
            control,
            temp,
        }
    }

    fn launcher(&self) -> Launcher {
        let client = workbench_client::ClientConfig::new(
            ClientId::new("test").expect("client id"),
            BuildInfo {
                name: "test".into(),
                version: "1".into(),
                revision: None,
            },
        );
        let binary = CoreBinary::explicit(&self.core).expect("trusted harness");
        Launcher::new(self.config.clone(), binary, client)
            .expect("launcher")
            // No deadline: the runner ends a hang.
            .diagnostic_after(Duration::MAX)
    }

    /// Connect or start, with the stages the launcher went through.
    async fn launch(
        &self,
        launcher: &Launcher,
    ) -> (Result<ConnectedCore, LaunchError>, Vec<LaunchStage>) {
        let stages = Mutex::new(Vec::new());
        let result = launcher
            .connect_or_start_with_endpoint_observed(|stage| {
                stages.lock().expect("stages").push(stage);
            })
            .await;
        (result, stages.into_inner().expect("stages"))
    }

    /// A launch that starts exactly one core and connects to it.
    async fn start(&self, launcher: &Launcher) -> (ConnectedCore, u32) {
        let (connected, stages) = self.launch(launcher).await;
        let connected = connected.expect("connected");
        let pids = spawned(&stages);
        assert_eq!(pids.len(), 1, "{stages:?}");
        (connected, pids[0])
    }

    fn client(&self, name: &str) -> Client {
        // A file, not a pipe: the core inherits it, and outlives the client.
        let stderr = self.temp.path().join(format!("{name}.stderr"));
        let child = Command::new(&self.core)
            .arg("--config-dir")
            .arg(self.config.config_dir())
            .arg("--client")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&stderr).expect("stderr file"))
            .kill_on_drop(true)
            .spawn()
            .expect("start a client");
        let pid = child.id().expect("a running child has a pid");
        Client { child, pid, stderr }
    }

    fn core_process(&self, pid: u32) -> Process {
        let cores = self.events.cores.lock().expect("cores");
        let found = cores.iter().find(|(p, _)| *p == pid);
        found.expect("the core reported").1.clone()
    }

    async fn kill_core(&self, pid: u32) {
        let core = self.core_process(pid);
        core.terminate();
        core.exit_code().await;
    }

    fn set(&self, flag: &str) {
        fs::write(self.config.config_dir().join(flag), "").expect("flag file");
    }

    fn ledger(&self) -> PathBuf {
        self.config.config_dir().join(".evorch-core.crash-budget")
    }

    fn crashes(&self) -> u32 {
        CrashBudget::recent_crashes(self.config.config_dir()).expect("readable ledger")
    }
}

fn spawned(stages: &[LaunchStage]) -> Vec<u32> {
    stages
        .iter()
        .filter_map(|stage| match stage {
            LaunchStage::Spawned(pid) => Some(*pid),
            _ => None,
        })
        .collect()
}

fn epoch(core: &ConnectedCore) -> u64 {
    core.client.server_hello().instance_epoch.0
}

fn icacls(path: &Path, rights: &str) {
    let status = std::process::Command::new("icacls")
        .arg(path)
        .arg("/grant")
        .arg(format!("*S-1-1-0:{rights}"))
        .status()
        .expect("icacls");
    assert!(status.success(), "icacls {rights}: {status}");
}

#[tokio::test(flavor = "multi_thread")]
async fn t1_a_started_core_adopts_the_election_and_is_connected() {
    let rig = Rig::new();
    let (connected, pid) = rig.start(&rig.launcher()).await;
    assert_eq!(
        connected.peer_pid,
        Some(pid),
        "the pipe's server is the child"
    );
    assert_eq!(rig.events.matching("adopted", Some(pid)), [(pid, 1)]);
    // Reported by the process the core started, which checks what it inherited.
    let checked = rig.events.matching("no-leak", None);
    assert_eq!(checked.iter().map(|(_, ok)| *ok).collect::<Vec<_>>(), [1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn t2_racing_clients_start_one_core() {
    let rig = Rig::new();
    rig.events.hold("adopted");
    // PipeListener::accept installs the next control pipe instance before we
    // see client-start. Serialize only setup, then let both launchers race.
    rig.events.hold("client-start");
    let mut a = rig.client("a");
    tokio::select! {
        () = rig.events.until(|e| e.count("client-start") == 1) => {}
        () = a.ended_early() => {}
    }
    let mut b = rig.client("b");
    tokio::select! {
        () = rig.events.until(|e| e.count("client-start") == 2) => {}
        () = a.ended_early() => {}
        () = b.ended_early() => {}
    }
    rig.events.release("client-start");
    // The winner's core waits with the election; the loser says it waits.
    tokio::select! {
        () = rig.events.until(|e| e.count("adopted") == 1 && e.count("waiting-launch") > 0) => {}
        () = a.ended_early() => {}
        () = b.ended_early() => {}
    }
    rig.events.release("adopted");
    a.succeed().await;
    b.succeed().await;
    assert_eq!(rig.events.count("spawned"), 1);
    assert_eq!(rig.events.count("inherited"), 1);
    let connected = rig.events.matching("connected", None);
    assert_eq!(connected.len(), 2);
    assert_eq!(connected[0].1, connected[1].1, "one epoch");
}

#[tokio::test(flavor = "multi_thread")]
async fn t3_three_failed_starts_exhaust_the_budget() {
    let rig = Rig::new();
    rig.set("fail-before-ready");
    let launcher = rig.launcher();
    for _ in 0..3 {
        let (result, stages) = rig.launch(&launcher).await;
        assert!(matches!(result, Err(LaunchError::Exited(_))));
        assert_eq!(spawned(&stages).len(), 1, "{stages:?}");
    }
    let (result, stages) = rig.launch(&launcher).await;
    assert!(matches!(
        result,
        Err(LaunchError::Budget(BudgetError::Exhausted { used: 3, .. }))
    ));
    assert_eq!(spawned(&stages), [0u32; 0]);
    assert_eq!(rig.events.count("inherited"), 3);
    let ledger = core_instance::open_private_file(&rig.ledger()).expect("private ledger");
    assert!(ledger.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn t3b_an_untrusted_ledger_stops_the_start_and_is_left_alone() {
    const VALID: &[u8] = br#"{"version":1,"crashes_ms":[]}"#;
    for damage in ["not json", "another reader", "hard link"] {
        let rig = Rig::new();
        let mut ledger = core_instance::create_private_file(&rig.ledger()).expect("private ledger");
        let content: &[u8] = if damage == "not json" { b"{" } else { VALID };
        ledger.write_all(content).expect("ledger content");
        drop(ledger);
        match damage {
            "another reader" => icacls(&rig.ledger(), "(R)"),
            "hard link" => {
                fs::hard_link(rig.ledger(), rig.temp.path().join("alias")).expect("hard link")
            }
            _ => (),
        }
        let (result, stages) = rig.launch(&rig.launcher()).await;
        assert!(
            matches!(result, Err(LaunchError::Budget(BudgetError::Ledger { .. }))),
            "{damage}: {:?}",
            result.err()
        );
        assert_eq!(spawned(&stages), [0u32; 0], "{damage}");
        assert_eq!(fs::read(rig.ledger()).expect("ledger"), content, "{damage}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn t4_a_killed_core_is_counted_once_and_replaced() {
    let rig = Rig::new();
    let launcher = rig.launcher();
    let (first, first_pid) = rig.start(&launcher).await;
    let first_epoch = epoch(&first);
    drop(first);
    // Dropping the client makes the harness report "closed". Killing it
    // mid-report would leave a partial JSON line on the control pipe.
    rig.events
        .until(|e| !e.matching("closed", Some(first_pid)).is_empty())
        .await;
    rig.kill_core(first_pid).await;
    assert!(rig.config.read_record().expect("record").is_some());
    let (next, next_pid) = rig.start(&launcher).await;
    assert_ne!(next_pid, first_pid);
    assert_ne!(epoch(&next), first_epoch);
    assert_eq!(rig.crashes(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn t5_a_connection_held_to_a_dead_core_does_not_block_its_successor() {
    let rig = Rig::new();
    let launcher = rig.launcher();
    let (held, first_pid) = rig.start(&launcher).await;
    rig.kill_core(first_pid).await;
    let (next, next_pid) = rig.start(&launcher).await;
    assert_eq!(next.peer_pid, Some(next_pid));
    assert_ne!(next.endpoint, held.endpoint);
}

/// The start is refused before anything is started or counted.
async fn assert_refused(rig: &Rig, launcher: &Launcher) {
    let (result, stages) = rig.launch(launcher).await;
    match result {
        Err(LaunchError::Io(error)) => {
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        }
        other => panic!("not refused: {:?}", other.err()),
    }
    assert_eq!(spawned(&stages), [0u32; 0]);
    assert!(!rig.ledger().exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn t6_a_core_that_others_may_rewrite_is_not_started() {
    let rig = Rig::new();
    let launcher = rig.launcher();
    icacls(&rig.core, "(W)");
    assert_refused(&rig, &launcher).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn t6b_a_core_that_others_may_replace_through_a_parent_is_not_started() {
    let rig = Rig::new();
    let launcher = rig.launcher();
    icacls(rig.temp.path(), "(DC)");
    assert_refused(&rig, &launcher).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn t7_a_core_keeps_the_election_when_its_launcher_ends_before_ready() {
    let rig = Rig::new();
    rig.events.hold("adopted");
    let mut a = rig.client("a");
    tokio::select! {
        () = rig.events.until(|e| e.count("adopted") == 1 && e.count("spawned") == 1) => {}
        () = a.ended_early() => {}
    }
    a.child.kill().await.expect("kill the first launcher");
    let mut b = rig.client("b");
    let b_pid = b.pid;
    tokio::select! {
        () = rig.events.until(|e| !e.matching("waiting-launch", Some(b_pid)).is_empty()) => {}
        () = b.ended_early() => {}
    }
    rig.events.release("adopted");
    b.succeed().await;
    assert_eq!(rig.events.count("inherited"), 1);
    for stage in ["before-spawn", "spawned"] {
        assert!(
            rig.events.matching(stage, Some(b_pid)).is_empty(),
            "{stage}"
        );
    }
    let core = rig.events.matching("inherited", None)[0].0;
    assert!(!rig.events.matching("accepted", Some(core)).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn t8_a_clean_exit_is_not_counted() {
    let rig = Rig::new();
    rig.set("exit-after-first-hello");
    let launcher = rig.launcher();
    let (first, first_pid) = rig.start(&launcher).await;
    drop(first);
    assert_eq!(rig.core_process(first_pid).exit_code().await, 0);
    let (_next, next_pid) = rig.start(&launcher).await;
    assert_ne!(next_pid, first_pid);
    assert_eq!(rig.crashes(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn t9_a_core_that_finds_another_running_is_not_counted() {
    let rig = Rig::new();
    rig.events.hold("adopted");
    let launcher = rig.launcher();
    let (sender, mut stages) = tokio::sync::mpsc::unbounded_channel();
    let launching = launcher.connect_or_start_with_endpoint_observed(move |stage| {
        // The receiver ends with the test.
        let _ = sender.send(stage);
    });
    let rival = async {
        rig.events.until(|e| e.count("adopted") == 1).await;
        // The test takes the lifetime lock, as a competing core would.
        let lifetime = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(rig.config.config_dir().join(".evorch-core.lock"))
            .expect("free lifetime lock");
        rig.events.release("adopted");
        while stages.recv().await.expect("launcher stages") != LaunchStage::AlreadyRunning {}
        lifetime
    };
    let _lifetime = tokio::select! {
        result = launching => panic!("the launcher ended: {:?}", result.err()),
        lifetime = rival => lifetime,
    };
    let pid = rig.events.matching("inherited", None)[0].0;
    assert_eq!(rig.core_process(pid).exit_code().await, 2);
    assert_eq!(rig.crashes(), 0);
}
