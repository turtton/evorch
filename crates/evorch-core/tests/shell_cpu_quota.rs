#![cfg(target_os = "linux")]
//! Opt-in acceptance against the product, user manager, and kernel. No fixture
//! does CPU work before the driver has verified its host cgroup.

#[path = "../shared-test-support/product_exec.rs"]
mod product_exec;

use mock_openai::{ResponseGate, ScriptedResponse, StreamingMockOpenAi};
use product_exec::{
    env::IsolatedEnv,
    process::{LaunchSpec, ManagedProcess},
};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command as OsCommand,
};
use tokio::io::unix::AsyncFd;
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_protocol::{
    commands::{Command, ComposerRole, SendChat},
    events::{Subscribe, SubscriptionScope, UiEvent},
    handshake::{BuildInfo, LocalSurface},
    ids::{ClientId, ProjectId, SubmissionId, ThreadId},
    namespaces::{
        ConversationCommand, ExecutionEvent, ExecutionQuery, ExecutionReply, LifecycleQuery,
        LifecycleReply,
        execution::shell::{ReadShellOutput, ShellJobState, ShellJobView},
    },
    queries::{Query, QueryReply},
};

const BUS_ENV: &str = "DBUS_SESSION_BUS_ADDRESS";
const KEY: &str = "EVORCH_CPU_FIXTURE_KEY";

#[test]
#[ignore = "role: the reaper of one supervised family (product_exec::reaper)"]
fn f4p_family_reaper() {
    product_exec::reaper::run();
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

struct Pipe {
    path: PathBuf,
    file: AsyncFd<File>,
}
impl Pipe {
    fn new(root: &Path, name: &str) -> Self {
        let path = root.join(name);
        assert!(
            OsCommand::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        Self {
            path,
            file: AsyncFd::new(file).unwrap(),
        }
    }
    async fn until(&self, needles: &[&str]) {
        let mut found = String::new();
        while !needles.iter().all(|s| found.contains(s)) {
            let mut ready = self.file.readable().await.unwrap();
            if let Ok(n) = ready.try_io(|fd| {
                let mut bytes = [0_u8; 128];
                let n = fd.get_ref().read(&mut bytes)?;
                found.push_str(std::str::from_utf8(&bytes[..n]).unwrap());
                Ok(n)
            }) {
                assert_ne!(n.unwrap(), 0);
            }
        }
    }
    fn send(&self, line: &str) {
        self.file.get_ref().write_all(line.as_bytes()).unwrap();
    }
}

struct ShellFixture {
    name: &'static str,
    emit: Pipe,
    go: Pipe,
    hold: Pipe,
}
impl ShellFixture {
    fn new(root: &Path, name: &'static str) -> Self {
        Self {
            name,
            emit: Pipe::new(root, &format!("{name}-events")),
            go: Pipe::new(root, &format!("{name}-go")),
            hold: Pipe::new(root, &format!("{name}-hold")),
        }
    }
    fn call(&self, interactive: bool) -> ScriptedResponse {
        let cmd = format!(
            "sh -c 'printf \"READY child\\n\" >\"$1\"; read -r _ <\"$2\"' evorch-cpu-child-{} {} {} & \
             printf 'READY main\\n' >{}; read -r gate <{}; test \"$gate\" = GO || exit 4; \
             n=0; while [ \"$n\" -lt 500000 ]; do n=$((n+1)); done; \
             printf 'DONE\\n' >{}; printf 'cpu fixture done\\n'; wait",
            self.name,
            quote(&self.emit.path),
            quote(&self.hold.path),
            quote(&self.emit.path),
            quote(&self.go.path),
            quote(&self.emit.path),
        );
        tool(
            self.name,
            json!({"command":cmd,"interactive":interactive,"yield_ms":0}),
        )
    }
}

fn tool(call: &str, args: Value) -> ScriptedResponse {
    ScriptedResponse::tool_call(call, "mock-model", 0, call, "shell", [args.to_string()])
}

struct Release(ResponseGate);
impl Drop for Release {
    fn drop(&mut self) {
        self.0.release();
    }
}

fn read(p: impl AsRef<Path>) -> String {
    let p = p.as_ref();
    fs::read_to_string(p)
        .unwrap_or_else(|error| panic!("{}: {error}", p.display()))
        .trim()
        .to_owned()
}

fn cgroup(pid: i32) -> PathBuf {
    let path = read(format!("/proc/{pid}/cgroup"));
    Path::new("/sys/fs/cgroup").join(path.strip_prefix("0::/").expect("unified cgroup"))
}

fn quota(dir: &Path, expected: &str) {
    assert_eq!(read(dir.join("cpu.max")), expected, "{}", dir.display());
}

fn throttle(dir: &Path) -> (u64, u64) {
    let stat = read(dir.join("cpu.stat"));
    let field = |key| {
        stat.lines()
            .find_map(|l| l.split_once(' ').filter(|(k, _)| *k == key))
            .unwrap()
            .1
            .parse::<u64>()
            .unwrap()
    };
    (field("nr_throttled"), field("throttled_usec"))
}

fn pids(dir: &Path) -> Vec<i32> {
    read(dir.join("cgroup.procs"))
        .lines()
        .map(|line| line.parse().unwrap())
        .collect()
}

fn assert_scope(parent: &Path, fixture: &ShellFixture) -> (PathBuf, Vec<i32>) {
    let marker = format!("evorch-cpu-child-{}", fixture.name);
    for e in fs::read_dir(parent).unwrap() {
        let scope = e.unwrap().path();
        if scope.extension().is_none_or(|ext| ext != "scope") {
            continue;
        }
        let pids = pids(&scope);
        if pids.iter().any(|pid| {
            fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|args| args.split(|&b| b == 0).any(|arg| arg == marker.as_bytes()))
        }) {
            assert!(pids.len() >= 3, "expected guard, shell and descendant");
            for pid in &pids {
                assert_eq!(cgroup(*pid), scope);
            }
            let own = fs::read_to_string(scope.join("cpu.max"));
            match own {
                Ok(own) => assert!(own.starts_with("max ")),
                Err(error) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
                    assert!(
                        !read(scope.join("cgroup.controllers"))
                            .split_whitespace()
                            .any(|c| c == "cpu")
                    );
                }
            }
            eprintln!("{} scope={} pids={pids:?}", fixture.name, scope.display());
            return (scope, pids);
        }
    }
    panic!("no shell descendant {marker} under {}", parent.display());
}

fn manager_output(args: &[&str]) -> String {
    let result = OsCommand::new("systemctl")
        .args(["--user", "--no-pager", "--no-ask-password"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

struct Slices(Vec<String>);
impl Drop for Slices {
    fn drop(&mut self) {
        for name in self.0.iter().rev() {
            let ctl = |args: &[&str]| {
                OsCommand::new("systemctl")
                    .args(["--user", "--no-pager", "--no-ask-password"])
                    .args(args)
                    .output()
            };
            let ours = ctl(&["show", "-p", "Description", "--value", name]).is_ok_and(|out| {
                String::from_utf8_lossy(&out.stdout).trim()
                    == format!("evorch sandbox CPU budget {name}")
            });
            if ours {
                let _ = ctl(&["stop", name]);
            }
        }
    }
}

async fn connect(socket: &Path) -> WorkbenchClient {
    let mut config = ClientConfig::new(
        ClientId::new("cpu-quota-driver").unwrap(),
        BuildInfo {
            name: "cpu-quota-driver".into(),
            version: "1".into(),
            revision: None,
        },
    );
    config.local_surface = Some(LocalSurface::Desktop);
    WorkbenchClient::connect(UnixTransport::connect(socket).await.unwrap(), config)
        .await
        .unwrap()
}

fn core(env: &IsolatedEnv, address: &str) -> (ManagedProcess, PathBuf) {
    let mut spec = LaunchSpec::new(std::env::var_os("CARGO_BIN_EXE_evorch-core").unwrap());
    spec.arg("--config-dir")
        .arg(env.config_dir())
        .arg("--foreground");
    env.apply(
        &mut spec,
        &[(KEY, "cpu-fixture-key".into()), (BUS_ENV, address.into())],
    );
    let mut child = ManagedProcess::spawn(spec).unwrap();
    let (socket, _) = child
        .wait_for_event(|line| {
            let val = serde_json::from_str::<Value>(line).ok()?;
            (val["status"] == "ready").then(|| PathBuf::from(val["socket"].as_str().unwrap()))
        })
        .unwrap();
    (child, socket)
}

async fn start(
    client: &WorkbenchClient,
    project: &str,
    thread: &str,
) -> workbench_protocol::ids::RunId {
    client
        .command(Command::Conversation(ConversationCommand::SendChat(
            SendChat {
                project: ProjectId::new(project).unwrap(),
                thread: ThreadId::new(thread).unwrap(),
                submission_id: SubmissionId::new(format!("work-{thread}")).unwrap(),
                composer_role: ComposerRole::Worker,
                text: "Run the local CPU fixture once.".into(),
                skills: vec![],
                attachments: vec![],
                model_preference: None,
                fork_seed: None,
            },
        )))
        .await
        .unwrap()
        .run_id
        .expect("worker run")
}

async fn job(
    sub: &mut workbench_client::Subscription,
    run: &workbench_protocol::ids::RunId,
    state: ShellJobState,
) -> ShellJobView {
    while let Some(ev) = sub.next().await {
        if let UiEvent::Execution(ExecutionEvent::ShellJobChanged { job }) = ev.event
            && job.run == *run
        {
            if job.state == state {
                return job;
            }
            assert_eq!(job.state, ShellJobState::Running, "{job:?}");
        }
    }
    panic!("subscription ended before {run:?} reached {state:?}");
}

async fn output_arrived(sub: &mut workbench_client::Subscription, uid: &str, text: &str) {
    let mut output = String::new();
    while let Some(ev) = sub.next().await {
        if let UiEvent::Execution(ExecutionEvent::ShellJobOutput { job_uid, chunk, .. }) = ev.event
            && job_uid == uid
        {
            output.push_str(&chunk);
            if output.contains(text) {
                return;
            }
        }
    }
    panic!("subscription ended before expected output from {uid}: {output:?}");
}

fn stop(mut child: ManagedProcess, env: &IsolatedEnv) -> Vec<f64> {
    let pid = child.pid();
    assert!(child.signal(rustix::process::Signal::TERM));
    let status = child.wait_exit_event().unwrap();
    let report = child.join();
    let logs = fs::read_to_string(env.state_dir().join(format!("evorch/logs/core-{pid}.log")))
        .unwrap_or_default();
    for line in logs.lines().filter(|l| l.contains("sandbox::cpu_budget")) {
        eprintln!("{line}");
    }
    assert!(status.success() && report.success(), "{report:?}");
    logs.lines()
        .filter(|line| line.contains("sandbox shell CPU placement confirmed"))
        .map(|line| line.split_once("elapsed_ms=").unwrap().1.parse().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires explicit opt-in, a real systemd user manager and verified host cgroup v2"]
async fn real_shell_cpu_quota() {
    if std::env::var("TEST_EVORCH_REAL_CGROUP").as_deref() != Ok("1") {
        eprintln!("not run: TEST_EVORCH_REAL_CGROUP=1 and a successful host probe are required");
        return;
    }
    assert!(std::thread::available_parallelism().unwrap().get() >= 2);
    let address = std::env::var(BUS_ENV).unwrap_or_else(|_| {
        format!(
            "unix:path={}/bus",
            std::env::var("XDG_RUNTIME_DIR").unwrap()
        )
    });
    let app = Path::new("/sys/fs/cgroup").join(
        manager_output(&["show", "-p", "ControlGroup", "--value", "app.slice"])
            .trim_start_matches('/'),
    );
    assert!(
        read(app.join("cgroup.controllers"))
            .split_whitespace()
            .any(|c| c == "cpu")
    );
    eprintln!(
        "load={} PSI={}",
        read("/proc/loadavg"),
        read("/proc/pressure/cpu")
    );
    let env = IsolatedEnv::new();
    let second = env.root().join("other");
    fs::create_dir_all(second.join(".evorch")).unwrap();
    fs::write(
        second.join(".evorch/config.toml"),
        "[sandbox]\ncpu_limit=8\n",
    )
    .unwrap();
    fs::create_dir(env.project_dir().join(".evorch")).unwrap();
    fs::write(
        env.project_dir().join(".evorch/config.toml"),
        "[sandbox]\ncpu_limit=1\n",
    )
    .unwrap();
    let pipe = ShellFixture::new(&env.project_dir(), "pipe");
    let pty = ShellFixture::new(&second, "pty");
    let (first_gate, first_arrival) = ResponseGate::new();
    let (other_gate, other_arrival) = ResponseGate::new();
    let (stop_gate, stop_arrival) = ResponseGate::new();
    let server = StreamingMockOpenAi::spawn(vec![
        pipe.call(false),
        tool(
            "poll-pipe",
            json!({"action":"poll","job_id":"job-0","return_on":"output","cursor":0}),
        )
        .with_gate(first_gate.clone()),
        pty.call(true),
        ScriptedResponse::text_stream("hold-pty", "mock-model", ["done"])
            .with_gate(other_gate.clone()),
        tool("stop-pipe", json!({"action":"stop","job_id":"job-0"})).with_gate(stop_gate.clone()),
        ScriptedResponse::text_stream("stopped", "mock-model", ["done"])
            .with_gate(other_gate.clone()),
    ]);
    let (_release_first, _release_other, _release_stop) = (
        Release(first_gate.clone()),
        Release(other_gate),
        Release(stop_gate.clone()),
    );
    env.write_product_config(&server.base_url(), KEY);
    let config = env.config_dir().join("config.toml");
    let base = read(&config);
    fs::write(
        &config,
        format!("{base}\n[sandbox]\ncpu_limit=1\n[core]\nidle_grace_secs=3600\n"),
    )
    .unwrap();
    let sidebar = env.config_dir().join("sidebar.json");
    let mut projects: workspace_state::SidebarState =
        serde_json::from_str(&read(&sidebar)).unwrap();
    projects
        .add_project(workspace_state::ProjectId::new("q"), "other", &second)
        .unwrap();
    for project in ["p", "q"] {
        projects
            .set_project_trust(
                &workspace_state::ProjectId::new(project),
                workspace_state::TrustState::Approved,
            )
            .unwrap();
    }
    fs::write(&sidebar, serde_json::to_vec(&projects).unwrap()).unwrap();
    let id = core_instance::ConfigIdentity::new(&env.config_dir()).unwrap();
    let name = format!("app-evorch{}.slice", id.identity());
    let parent = app.join(&name);
    assert!(!parent.exists(), "test must own a previously unused slice");
    let mut cleanup = Slices(vec![name.clone()]);
    let (child, socket) = core(&env, &address);
    let core_pid = child.pid();
    let source = cgroup(core_pid);
    eprintln!(
        "fixture root {}; own parent {}",
        env.root().display(),
        parent.display()
    );
    let client = connect(&socket).await;
    let mut sub = client
        .subscribe(Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .await
        .unwrap();
    let run1 = start(&client, "p", "pipe").await;
    let job1 = job(&mut sub, &run1, ShellJobState::Running).await;
    assert_eq!(job1.handle, "job-0");
    pipe.emit.until(&["READY main", "READY child"]).await;
    first_arrival.recv().unwrap();
    let run2 = start(&client, "q", "pty").await;
    job(&mut sub, &run2, ShellJobState::Running).await;
    pty.emit.until(&["READY main", "READY child"]).await;
    other_arrival.recv().unwrap();
    quota(&parent, "100000 100000");
    assert!(!source.starts_with(&parent));
    let (a, p1) = assert_scope(&parent, &pipe);
    let (b, p2) = assert_scope(&parent, &pty);
    assert_ne!(a, b);
    let before = throttle(&parent);
    pipe.go.send("GO\n");
    pty.go.send("GO\n");
    tokio::join!(pipe.emit.until(&["DONE"]), pty.emit.until(&["DONE"]));
    let after = throttle(&parent);
    eprintln!(
        "core {core_pid} in {}; parent {} cpu.max={}; cpu.stat throttle {before:?} -> {after:?}",
        source.display(),
        parent.display(),
        read(parent.join("cpu.max"))
    );
    assert!(after.0 > before.0 && after.1 > before.1);
    output_arrived(&mut sub, &job1.job_uid, "cpu fixture done").await;

    // The load is generated only by the existing, independently checked scope
    // script. The ready/stop FIFOs keep the scope live until the wire round trips.
    let entered = Pipe::new(env.root(), "repro-ready");
    let finish = Pipe::new(env.root(), "repro-finish");
    let script = Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("../../scripts/reproduce-under-limits.sh")
        .canonicalize()
        .unwrap();
    let mut repro = LaunchSpec::new(script);
    repro
        .args([
            "--slice",
            &name,
            "--cpus",
            "2",
            "--memory",
            "1G",
            "--tasks",
            "128",
            "--timeout",
            "90s",
            "--stress-cpus",
            "4",
            "--",
            "sh",
            "-c",
        ])
        .arg(format!(
            "printf 'READY\\n' >{}; read -r _ <{}",
            quote(&entered.path),
            quote(&finish.path)
        ));
    let mut stress = ManagedProcess::spawn(repro).unwrap();
    entered.until(&["READY"]).await;
    // sysfs has no notification for cpu.stat updates; wait for the external
    // counter instead of treating the passage of time as evidence of load.
    while throttle(&parent).0 <= after.0 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    for n in 1..=3 {
        let reply = client
            .query(Query::Lifecycle(LifecycleQuery::GetCoreStatus))
            .await
            .unwrap();
        assert!(matches!(
            reply,
            QueryReply::Lifecycle(LifecycleReply::CoreStatus(_))
        ));
        eprintln!("same connection GetCoreStatus {n}: reply");
    }
    let reply = client
        .query(Query::Execution(ExecutionQuery::ReadShellOutput(
            ReadShellOutput {
                thread: job1.thread,
                run: run1.clone(),
                job_uid: job1.job_uid,
                offset: 0,
                max_bytes: 4096,
            },
        )))
        .await
        .unwrap();
    assert!(
        matches!(&reply, QueryReply::Execution(ExecutionReply::ShellOutput(out)) if out.chunk.contains("cpu fixture done")),
        "{reply:?}"
    );
    first_gate.release();
    stop_arrival.recv().unwrap();
    assert!(
        server.recorded_requests().iter().any(|request| {
            request.body["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|m| {
                    m["tool_call_id"] == "poll-pipe"
                        && m["content"]
                            .as_str()
                            .is_some_and(|s| s.contains("cpu fixture done"))
                })
            })
        }),
        "the shell poll returned the output while under load"
    );
    stop_gate.release();
    job(&mut sub, &run1, ShellJobState::Cancelled).await;
    let stressed = throttle(&parent);
    assert!(stressed.0 > after.0 && stressed.1 > after.1);
    eprintln!(
        "shell poll, output query and stop during stress; parent cpu.stat throttle {after:?} -> {stressed:?}"
    );
    finish.send("STOP\n");
    let stress_status = stress.wait_exit_event().unwrap();
    let stress = stress.join();
    eprintln!("reproduce-under-limits: {}", stress.stderr);
    assert!(stress_status.success() && stress.success(), "{stress:?}");
    pty.hold.send("STOP\n");
    job(&mut sub, &run2, ShellJobState::Completed).await;
    drop(client);
    let first_placement = stop(child, &env);
    assert_eq!(first_placement.len(), 2, "{first_placement:?}");
    for pid in p1.into_iter().chain(p2) {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "unreaped PID {pid}"
        );
    }
    assert!(!a.exists() && !b.exists());

    let tighter = ShellFixture::new(&env.project_dir(), "tighter");
    let (next_gate, _) = ResponseGate::new();
    let restart_server = StreamingMockOpenAi::spawn(vec![
        tighter.call(false),
        ScriptedResponse::text_stream("hold-tight", "mock-model", ["done"])
            .with_gate(next_gate.clone()),
    ]);
    let _release_next = Release(next_gate);
    let base = base.replace(&server.base_url(), &restart_server.base_url());
    fs::write(
        &config,
        format!("{base}\n[sandbox]\ncpu_limit=2\n[core]\nidle_grace_secs=3600\n"),
    )
    .unwrap();
    let (child, socket) = core(&env, &address);
    let client = connect(&socket).await;
    let run = start(&client, "p", "tight").await;
    assert!(!run.as_str().is_empty());
    tighter.emit.until(&["READY main", "READY child"]).await;
    quota(&parent, "200000 100000");
    let project = fs::read_dir(&parent)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "slice"))
        .unwrap();
    cleanup
        .0
        .push(project.file_name().unwrap().to_str().unwrap().to_owned());
    quota(&project, "100000 100000");
    let (c, p3) = assert_scope(&project, &tighter);
    eprintln!(
        "restart: same parent {} quota={}, project {} quota={}",
        parent.display(),
        read(parent.join("cpu.max")),
        project.display(),
        read(project.join("cpu.max"))
    );
    let restart_placement = stop(child, &env);
    assert_eq!(restart_placement.len(), 1, "{restart_placement:?}");
    assert!(
        first_placement
            .iter()
            .chain(&restart_placement)
            .all(|&ms| ms <= 500.0)
    );
    for pid in p3 {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "unreaped PID {pid}"
        );
    }
    assert!(!c.exists());
    drop(cleanup);
    assert!(
        !parent.exists() && !project.exists(),
        "residual owned cgroup"
    );
    eprintln!("all owned processes and cgroups reclaimed");
}

fn stats(label: &str, samples: &[f64]) {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let median = (sorted[(n - 1) / 2] + sorted[n / 2]) / 2.0;
    let p95 = sorted[(95 * n).div_ceil(100) - 1];
    eprintln!(
        "{label} ms: individual={samples:?}, median={median:.3}, p95={p95:.3}, max={:.3}",
        sorted[n - 1]
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires explicit opt-in and a real, previously probed cgroup v2 user manager"]
async fn real_shell_cpu_placement_cost() {
    if std::env::var("TEST_EVORCH_REAL_CGROUP").as_deref() != Ok("1") {
        return;
    }
    let address = std::env::var(BUS_ENV).unwrap_or_else(|_| {
        format!(
            "unix:path={}/bus",
            std::env::var("XDG_RUNTIME_DIR").unwrap()
        )
    });
    let app = Path::new("/sys/fs/cgroup").join(
        manager_output(&["show", "-p", "ControlGroup", "--value", "app.slice"])
            .trim_start_matches('/'),
    );
    eprintln!(
        "placement samples load={} PSI={}",
        read("/proc/loadavg"),
        read("/proc/pressure/cpu")
    );
    let (mut placement_round_trip, mut control_round_trip) = (Vec::new(), Vec::new());
    for enabled in [false, true] {
        let env = IsolatedEnv::new();
        let ready = Pipe::new(&env.project_dir(), "sample-ready");
        let done = Pipe::new(&env.project_dir(), "sample-release");
        let id = core_instance::ConfigIdentity::new(&env.config_dir()).unwrap();
        let name = format!("app-evorch{}.slice", id.identity());
        let parent = app.join(&name);
        assert!(!parent.exists());
        let cleanup = Slices(vec![name]);
        let mut scripts = Vec::new();
        let mut releases = Vec::new();
        let mut arrivals = Vec::new();
        for i in 0..31 {
            let command = format!(
                "printf 'READY {i}\\n' >{}; read -r _ <{}; printf 'DONE {i}\\n'",
                quote(&ready.path),
                quote(&done.path),
            );
            let (release, arrival) = ResponseGate::new();
            scripts.push(
                tool(&format!("sample-{i}"), json!({"command":command})).with_gate(release.clone()),
            );
            releases.push(Release(release));
            arrivals.push(arrival);
        }
        let (last_gate, last_arrival) = ResponseGate::new();
        scripts.push(
            ScriptedResponse::text_stream("last", "mock-model", ["done"])
                .with_gate(last_gate.clone()),
        );
        let server = StreamingMockOpenAi::spawn(scripts);
        let (_last, releases) = (Release(last_gate), releases);
        env.write_product_config(&server.base_url(), KEY);
        let config = env.config_dir().join("config.toml");
        fs::write(
            &config,
            format!("{}\n[sandbox]\ncpu_limit=1\n", read(&config)),
        )
        .unwrap();
        let sidebar = env.config_dir().join("sidebar.json");
        let mut projects: workspace_state::SidebarState =
            serde_json::from_str(&read(&sidebar)).unwrap();
        projects
            .set_project_trust(
                &workspace_state::ProjectId::new("p"),
                workspace_state::TrustState::Approved,
            )
            .unwrap();
        fs::write(&sidebar, serde_json::to_vec(&projects).unwrap()).unwrap();
        let bus = if enabled {
            address.clone()
        } else {
            test_support::absent_user_bus(env.runtime_dir())
        };
        let (child, socket) = core(&env, &bus);
        let client = connect(&socket).await;
        start(&client, "p", "samples").await;
        let mut scopes = Vec::new();
        for (i, gate) in releases.iter().enumerate() {
            arrivals[i].recv().unwrap();
            let start = std::time::Instant::now();
            gate.0.release();
            ready.until(&[&format!("READY {i}\n")]).await;
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            if enabled {
                quota(&parent, "100000 100000");
                let mut placed = fs::read_dir(&parent)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .filter(|p| p.extension().is_some_and(|e| e == "scope") && !pids(p).is_empty());
                let scope = placed.next().expect("live verified placement");
                assert!(placed.next().is_none(), "one live measured scope");
                assert!(pids(&scope).len() >= 2);
                scopes.push(scope);
                if i != 0 {
                    placement_round_trip.push(elapsed_ms);
                }
            } else {
                assert!(!parent.exists(), "explicit bad bus must not fall back");
                if i != 0 {
                    control_round_trip.push(elapsed_ms);
                }
            }
            done.send("continue\n");
        }
        last_arrival.recv().unwrap();
        let placements = stop(child, &env);
        if enabled {
            assert_eq!(
                placements.len(),
                31,
                "warmup and all samples must confirm membership and quota"
            );
            stats(
                "guard Ready through reap and quota (excluding warmup)",
                &placements[1..],
            );
            assert!(placements.iter().all(|ms| *ms <= 500.0));
        } else {
            assert!(placements.is_empty());
        }
        drop(cleanup);
        assert!(!parent.exists() && scopes.iter().all(|p| !p.exists()));
    }
    stats(
        "control (mock release to shell readiness)",
        &control_round_trip,
    );
    stats(
        "placed (mock release to shell readiness)",
        &placement_round_trip,
    );
    let delta: Vec<_> = placement_round_trip
        .iter()
        .zip(control_round_trip)
        .map(|(placed, control)| placed - control)
        .collect();
    stats("paired mock-to-shell readiness delta", &delta);
}
