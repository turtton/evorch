//! A cloud run through the agent loop, the real `SessionPool`, the local test provider and
//! the real `evorch-tool-executor` (ADR 0056, issue #2110 criterion (a)).
//!
//! Only the model is scripted. The pool installs and starts the executor, the core keeps its
//! dispatch journal in storage and the executor keeps its ledger in the environment. A
//! restart is a core whose Tokio runtime is dropped, followed by one over the same database
//! and environment. Every wait is for the run, for the model or for a process of the
//! environment to open a FIFO.
//!
//! With `EVORCH_CLOUD_ENV_BUNDLE` (scripts/cloud-env-bundle.sh) the environment is given the
//! distributed bundle and nothing else: the static executor, its guard helper and manifest.
//! CI sets `EVORCH_REQUIRE_CLOUD_ENV_BUNDLE`, which refuses any other source. Without either,
//! it needs `EVORCH_PROCESS_GUARD_BUNDLE` and fails without it, and the executor is the one of
//! `EVORCH_TOOL_EXECUTOR_EXE` or is built here.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use cloud::local::{LocalOptions, LocalProvider};
use cloud::{CloudProvider, CreateSpec, EnvironmentId, EnvironmentName};
use event_bus::{AgentRunPhase, EventBus, EventKind, EventReceiver, LifecycleEvent};
use providers::{ContentBlock, FinishReason, Message, ToolResultContent};
use remote_exec::connect::ConnectOptions;
use remote_exec::install::{BUNDLE_DIR_ENV, ExecutorBundle};
use remote_exec::layout;
use remote_exec::ledger::Ledger;
use remote_exec::protocol::{MAX_CONTENT, State, WireResult};
use remote_exec::session::recovery::{EnvState, ThreadEnvironment};
use remote_exec::session::{
    BlockedNotice, CallLease, CloudTarget, EnvironmentHandle, Handoff, Incarnation, LeaseError,
    PoolConfig, PoolObserver, RemoteExecutionResolver, Resolution, ResolveError, ResolveRequest,
    SessionKey, SessionPool,
};
use runtime::cloud_exec::{CloudExecution, RecoveryEnvironmentSource};
use runtime::{AgentRuntime, Role, RunConfig, RunId};
use serde_json::{Value, json};
use storage::cloud_ledger::{CloudDispatch, CloudDispatchRead};
use tools::output::PREVIEW_BYTES;

use crate::support::{ScriptedModel, text_response, tool_response};

const THREAD: &str = "cloud-e2e";
/// The core's delivery ceiling for the text of one result: the preview and its reference.
const DELIVERED_CEILING: usize = PREVIEW_BYTES + 2048;

/// The executor binary under test: the prebuilt one of the test run, or one built now.
fn executor_exe() -> PathBuf {
    if let Some(path) = std::env::var_os("EVORCH_TOOL_EXECUTOR_EXE") {
        return path.into();
    }
    // `CARGO_BIN_EXE_*` names only binaries of this package.
    let output = Command::new(env!("CARGO"))
        .args([
            "build",
            "--locked",
            "--offline",
            "-p",
            "remote-exec",
            "--bin",
            layout::EXECUTOR_FILE,
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(output.status.success(), "the executor did not build");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|message| {
            message["reason"] == "compiler-artifact"
                && message["target"]["name"] == layout::EXECUTOR_FILE
                && message["executable"].is_string()
        })
        .map(|message| message["executable"].as_str().unwrap().into())
        .expect("cargo names the executable it built")
}

/// The distributed bundle as it is, which is the environment recipe's.
fn distributed_bundle(dir: &Path) -> ExecutorBundle {
    let manifest = fs::read(dir.join(layout::GUARD_MANIFEST_FILE)).unwrap();
    let manifest: Value = serde_json::from_slice(&manifest).unwrap();
    assert_eq!(manifest["target"], "x86_64-unknown-linux-musl");
    assert_eq!(manifest["purpose"], "distribution");
    let [caller] = &manifest["callers"].as_array().unwrap()[..] else {
        panic!("the environment bundle names one caller");
    };
    assert_eq!(caller["role"], "executor");
    ExecutorBundle::load(dir).unwrap()
}

/// The executor with the guard helper and manifest of this test run.
fn local_bundle() -> ExecutorBundle {
    let manifest_path =
        PathBuf::from(std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE").expect(
            "EVORCH_PROCESS_GUARD_BUNDLE: run scripts/guard-artifact.sh prepare --profile release --out DIR",
        ));
    let manifest = fs::read(&manifest_path).unwrap();
    let parsed: Value = serde_json::from_slice(&manifest).unwrap();
    let helper = manifest_path
        .parent()
        .unwrap()
        .join(parsed["helper"]["file"].as_str().unwrap());
    ExecutorBundle::from_parts(
        fs::read(executor_exe()).unwrap(),
        fs::read(helper).unwrap(),
        manifest,
    )
    .unwrap()
}

/// The bundle the environments are given, made once. It reads files and may run cargo: call it
/// on a blocking thread.
fn test_bundle() -> Arc<ExecutorBundle> {
    static BUNDLE: OnceLock<Arc<ExecutorBundle>> = OnceLock::new();
    Arc::clone(BUNDLE.get_or_init(|| {
        if let Some(dir) = std::env::var_os(BUNDLE_DIR_ENV) {
            return Arc::new(distributed_bundle(Path::new(&dir)));
        }
        assert!(
            std::env::var_os("EVORCH_REQUIRE_CLOUD_ENV_BUNDLE")
                .is_none_or(|value| value.is_empty()),
            "{BUNDLE_DIR_ENV} is required: scripts/cloud-env-bundle.sh install"
        );
        Arc::new(local_bundle())
    }))
}

struct Lease {
    key: SessionKey,
    provider: Arc<LocalProvider>,
}

impl CallLease for Lease {
    fn key(&self) -> &SessionKey {
        &self.key
    }

    fn provider(&self) -> Arc<dyn CloudProvider> {
        self.provider.clone()
    }
}

/// The one environment of the thread.
#[derive(Clone)]
struct Binding {
    key: SessionKey,
    provider: Arc<LocalProvider>,
}

#[async_trait]
impl EnvironmentHandle for Binding {
    async fn lease(&self) -> Result<Box<dyn CallLease>, LeaseError> {
        Ok(Box::new(Lease {
            key: self.key.clone(),
            provider: Arc::clone(&self.provider),
        }))
    }
}

#[async_trait]
impl RemoteExecutionResolver for Binding {
    async fn resolve(&self, _: &ResolveRequest) -> Result<Resolution, ResolveError> {
        Ok(Resolution::Cloud(CloudTarget(Arc::new(self.clone()))))
    }
}

impl RecoveryEnvironmentSource for Binding {
    fn environments(&self, _: &str, _: &str) -> Option<Vec<ThreadEnvironment>> {
        Some(vec![ThreadEnvironment {
            key: self.key.clone(),
            state: EnvState::Live,
        }])
    }
}

/// These tests look at what the run is told; no handoff or blocked notice is consumed.
struct Unobserved;

impl PoolObserver for Unobserved {
    fn handoff(&self, _: Handoff) {}

    fn blocked(&self, _: &SessionKey, _: &BlockedNotice) {}
}

/// What outlives a core: the database, this machine's workspace and the environment.
struct World {
    dir: tempfile::TempDir,
    host: PathBuf,
    database: PathBuf,
    provider: Arc<LocalProvider>,
    env: EnvironmentId,
    bundle: Arc<ExecutorBundle>,
}

/// One core: a runtime with a session pool of its own.
struct Core {
    runtime: AgentRuntime,
    model: Arc<ScriptedModel>,
    storage: storage::Storage,
    events: EventReceiver,
}

impl World {
    /// The host workspace and the checkout hold a file of the same name with other content.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let provider = Arc::new(LocalProvider::new(
            base.join("cloud"),
            LocalOptions::default(),
        ));
        let spec = CreateSpec {
            name: EnvironmentName::new("env-e2e").unwrap(),
        };
        let env = provider.create(&spec).await.unwrap().id;
        let bundle = tokio::task::spawn_blocking(test_bundle).await.unwrap();
        let world = Self {
            host: base.join("host"),
            database: base.join("cloud.db"),
            dir,
            provider,
            env,
            bundle,
        };
        for (root, body) in [
            (world.host.clone(), "host body\n"),
            (world.checkout(), "environment body\n"),
        ] {
            fs::create_dir_all(root.join("notes")).unwrap();
            fs::write(root.join("notes/data.txt"), body).unwrap();
        }
        world
    }

    /// The environment's root, as the executor resolves it.
    fn root(&self) -> PathBuf {
        self.provider.workspace(&self.env).canonicalize().unwrap()
    }

    fn checkout(&self) -> PathBuf {
        self.provider
            .workspace(&self.env)
            .join(layout::CHECKOUT_DIR)
    }

    fn key(&self) -> SessionKey {
        SessionKey {
            env: self.env.clone(),
            incarnation: Incarnation(1),
        }
    }

    fn core(&self, script: Vec<providers::ChatResponse>) -> Core {
        let config = storage::StorageConfig {
            db_path: self.database.clone(),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(4096));
        let events = bus.subscribe();
        let mut executor = tools::ToolExecutor::with_standard_tools_in(
            bus.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
            Some(self.host.clone()),
        );
        executor.set_policy(sandbox::ApprovalPolicy::allow_all());
        let model = Arc::new(ScriptedModel::new(script.into_iter().map(Ok)));
        let runtime = AgentRuntime::new(bus, Arc::new(executor), model.clone())
            .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
        let binding = Arc::new(Binding {
            key: self.key(),
            provider: Arc::clone(&self.provider),
        });
        let pool = SessionPool::new(
            PoolConfig {
                bundle: Arc::clone(&self.bundle),
                connect: ConnectOptions::default(),
            },
            Arc::new(Unobserved),
        );
        assert!(runtime.install_cloud_execution(
            CloudExecution::new(binding.clone(), pool).with_recovery_environments(binding)
        ));
        Core {
            runtime,
            model,
            storage,
            events,
        }
    }

    fn config(&self) -> RunConfig {
        RunConfig {
            project_root: Some(self.host.clone()),
            ..Default::default()
        }
    }

    /// A chat that stays open for its user, which a later core can continue.
    fn chat(&self) -> RunConfig {
        RunConfig {
            interactive: true,
            keep_alive: true,
            ..self.config()
        }
    }

    /// The start records of the environment's ledger: one for every call it admitted.
    fn starts(&self) -> Vec<(String, Value)> {
        let mut starts: Vec<_> = fs::read_dir(self.root().join(layout::LEDGER_DIR))
            .unwrap()
            .filter_map(|entry| {
                let path = entry.unwrap().path();
                let id = path
                    .file_name()?
                    .to_str()?
                    .strip_suffix(".start")?
                    .to_owned();
                Some((
                    id,
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap(),
                ))
            })
            .collect();
        starts.sort_by(|a, b| a.0.cmp(&b.0));
        starts
    }

    /// The ledger ids under which the call `call_id` was admitted.
    fn started_as(&self, call_id: &str) -> Vec<String> {
        self.starts()
            .into_iter()
            .filter(|(_, record)| record["call_id"] == call_id)
            .map(|(id, _)| id)
            .collect()
    }

    fn state(&self, id: &str) -> State {
        Ledger::new(&self.root()).state(id)
    }

    /// The result the ledger holds for a call it proved finished, and how it stopped.
    fn finished(&self, id: &str) -> (WireResult, Value) {
        let State::Finished { result } = self.state(id) else {
            panic!("{id} is not finished: {:?}", self.state(id));
        };
        let stop = self
            .root()
            .join(layout::LEDGER_DIR)
            .join(format!("{id}.stop"));
        let stop: Value = serde_json::from_slice(&fs::read(stop).unwrap()).unwrap();
        (result, stop["outcome"].clone())
    }
}

/// The dispatch journal's rows of the call `call_id`.
fn journaled(core: &Core, run: RunId, call_id: &str) -> Vec<CloudDispatch> {
    core.storage
        .handle()
        .cloud_dispatches_of_run(run.to_string())
        .unwrap()
        .into_iter()
        .map(|row| match row {
            CloudDispatchRead::Readable(row) => row,
            unreadable @ CloudDispatchRead::Unreadable { .. } => panic!("{unreadable:?}"),
        })
        .filter(|row| row.call_id == call_id)
        .collect()
}

/// The text and error flag of the result of `id` in a request.
fn result_of(messages: &[Message], id: &str) -> (String, bool) {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } if tool_call_id == id => match content.as_slice() {
                [ToolResultContent::Text { text }] => Some((text.clone(), *is_error)),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| panic!("no text result for {id}"))
}

fn texts(messages: &[Message]) -> String {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn done() -> providers::ChatResponse {
    text_response("done", FinishReason::Stop)
}

/// Delegates a one-shot run, waits for its end and returns what the model was last sent.
async fn run_to_done(world: &World, core: &Core) -> (RunId, Vec<Message>) {
    let run = core
        .runtime
        .delegate_chat(THREAD, Role::Worker, "go".into(), world.config())
        .unwrap();
    assert_eq!(core.runtime.wait(run).await.unwrap(), AgentRunPhase::Done);
    (run, core.model.observed().await.pop().unwrap())
}

#[tokio::test]
async fn environment_tools_run_in_the_checkout_and_both_sides_record_them() {
    let world = World::new().await;
    // One call per response: the environment takes one call at a time.
    let calls = [
        ("read-call", "read", json!({"path": "notes/data.txt"})),
        (
            "write-call",
            "write",
            json!({"path": "notes/written.txt", "content": "written by write\n"}),
        ),
        (
            "edit-call",
            "edit",
            json!({
                "path": "notes/data.txt",
                "old_string": "environment body",
                "new_string": "edited by edit",
            }),
        ),
        (
            "shell-call",
            "shell",
            json!({"command": "pwd -P; cat notes/data.txt notes/written.txt; echo ran > by-shell.txt"}),
        ),
    ];
    let mut script: Vec<_> = calls
        .iter()
        .map(|(id, tool, args)| tool_response(id, tool, args.clone()))
        .collect();
    script.push(done());
    let core = world.core(script);

    let (run, history) = run_to_done(&world, &core).await;

    // The pool installed the bundle itself and published it as ready.
    let installed = world.root().join(layout::BIN_DIR).join(world.bundle.bid());
    assert!(installed.join(layout::READY_FILE).is_file());
    assert!(installed.join(layout::EXECUTOR_FILE).is_file());

    // Each result reached the model, and each came from the checkout.
    let results: Vec<_> = calls
        .iter()
        .map(|(id, ..)| {
            let (text, is_error) = result_of(&history, id);
            assert!(!is_error, "{id}: {text}");
            text
        })
        .collect();
    assert!(results[0].contains("environment body"), "{}", results[0]);
    assert!(!results[0].contains("host body"), "{}", results[0]);
    let checkout = world.checkout().canonicalize().unwrap();
    for expected in [
        checkout.to_str().unwrap(),
        "edited by edit",
        "written by write",
    ] {
        assert!(results[3].contains(expected), "{}", results[3]);
    }
    let read = |path: PathBuf| fs::read_to_string(path).unwrap();
    assert_eq!(read(checkout.join("notes/data.txt")), "edited by edit\n");
    assert_eq!(
        read(checkout.join("notes/written.txt")),
        "written by write\n"
    );
    assert_eq!(read(checkout.join("by-shell.txt")), "ran\n");
    // Nothing of it happened in the workspace of this machine.
    assert_eq!(read(world.host.join("notes/data.txt")), "host body\n");
    assert!(!world.host.join("notes/written.txt").exists());
    assert!(!world.host.join("by-shell.txt").exists());

    // The core's journal and the environment's ledger hold the same calls under one id each,
    // and the ledger holds how each ended.
    assert_eq!(world.starts().len(), calls.len());
    for ((call_id, tool, _), delivered) in calls.iter().zip(&results) {
        let [row] = &journaled(&core, run, call_id)[..] else {
            panic!("{call_id} is not journaled once");
        };
        assert_eq!(
            (row.tool.as_str(), row.env_id.as_str(), row.incarnation),
            (*tool, world.env.as_str(), 1)
        );
        assert_eq!(world.started_as(call_id), [row.record_id.as_str()]);
        let start = world.starts();
        let (_, start) = start.iter().find(|(id, _)| *id == row.record_id).unwrap();
        assert_eq!(start["tool"], *tool);
        assert_eq!(start["run_id"], run.to_string());
        let (result, outcome) = world.finished(&row.record_id);
        assert_eq!(outcome, "completed");
        assert!(!result.is_error, "{call_id}: {}", result.content);
        assert!(
            delivered.contains(result.content.trim_end()),
            "{call_id}: {delivered} / {}",
            result.content
        );
    }
}

/// The executor bounds what a tool returns, but not the message of a tool that failed below
/// the protocol's 64 KiB, so that message reaches the core over the core's own limit.
#[tokio::test]
async fn a_result_over_the_core_limit_is_cut_by_the_core() {
    let world = World::new().await;
    let long = "a".repeat(40_000);
    // An unclosed group: the error quotes the whole pattern.
    let core = world.core(vec![
        tool_response(
            "grep-call",
            "grep",
            json!({"pattern": format!("({long}"), "path": "."}),
        ),
        done(),
    ]);

    let (_, history) = run_to_done(&world, &core).await;

    let [id] = &world.started_as("grep-call")[..] else {
        panic!("the environment did not run the call once");
    };
    let (sent, _) = world.finished(id);
    assert!(sent.is_error);
    assert!(sent.content.contains(&long));
    assert!(
        sent.content.len() > DELIVERED_CEILING && sent.content.len() <= MAX_CONTENT,
        "{}",
        sent.content.len()
    );

    let (delivered, is_error) = result_of(&history, "grep-call");
    assert!(is_error);
    assert!(delivered.len() <= DELIVERED_CEILING, "{}", delivered.len());
    assert!(!delivered.contains(&long));
    // The core kept the whole of it, on this machine.
    let artifact = delivered
        .split_once("[Output artifact: ")
        .and_then(|(_, rest)| rest.split_once(';'))
        .map(|(path, _)| PathBuf::from(path))
        .unwrap_or_else(|| panic!("no artifact reference: {delivered}"));
    assert!(!artifact.starts_with(world.root()), "{artifact:?}");
    assert!(fs::read_to_string(&artifact).unwrap().contains(&long));
}

/// Returns once the run's turn is over and it waits for its user.
async fn waiting(events: &mut EventReceiver, run: RunId) {
    let id = run.to_string();
    loop {
        let event = events.recv().await.expect("the run is still publishing");
        let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = event.kind
        else {
            continue;
        };
        if run_id != id {
            continue;
        }
        match to {
            AgentRunPhase::Waiting => return,
            AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped => {
                panic!("the run ended as {to:?}: {reason:?}")
            }
            AgentRunPhase::Pending | AgentRunPhase::Running => {}
        }
    }
}

fn fifo(path: &Path) {
    let status = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(status.success());
}

/// Ends a command that still reads the FIFO, if any: the writer it waits for comes and goes.
struct Release(PathBuf);

impl Drop for Release {
    fn drop(&mut self) {
        // Without a reader this fails at once and nothing is left to end.
        let writer = fs::OpenOptions::new()
            .write(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed())
            .open(&self.0);
        if let Ok(mut writer) = writer {
            let _ = writer.write_all(b"\n");
        }
    }
}

fn on_a_core<T>(work: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(work)
}

#[test]
fn a_call_in_flight_at_a_restart_is_not_sent_again() {
    // The environment outlives the cores, so it is made on a runtime that is no core's.
    let world = on_a_core(World::new());
    let started = world.dir.path().join("started");
    let release = world.dir.path().join("release");
    fifo(&started);
    fifo(&release);
    let _release = Release(release.clone());
    // `runs.log` gets one line each time the command runs.
    let command = format!(
        "echo run >> runs.log; echo started > '{}'; cat '{}'",
        started.display(),
        release.display()
    );
    let runs = || fs::read_to_string(world.checkout().join("runs.log")).unwrap();

    // The first core is lost while the command runs.
    let (run, record) = on_a_core(async {
        let core = world.core(vec![tool_response(
            "shell-call",
            "shell",
            json!({"command": command}),
        )]);
        let run = core
            .runtime
            .delegate_chat(THREAD, Role::Worker, "go".into(), world.chat())
            .unwrap();
        // A thread of its own, so that a run that fails first does not wait for it.
        let (opened, signal) = tokio::sync::oneshot::channel();
        let path = started.clone();
        std::thread::spawn(move || opened.send(fs::read_to_string(path)));
        tokio::select! {
            read = signal => assert_eq!(read.unwrap().unwrap(), "started\n"),
            ended = core.runtime.wait(run) => panic!(
                "the run ended before the command started: {ended:?} {:?}",
                core.model.observed().await.last()
            ),
        }

        let [row] = &journaled(&core, run, "shell-call")[..] else {
            panic!("the call is not journaled once");
        };
        assert_eq!(world.started_as("shell-call"), [row.record_id.as_str()]);
        assert!(matches!(world.state(&row.record_id), State::Running));
        assert_eq!(runs(), "run\n");
        (run, row.record_id.clone())
    });

    on_a_core(async {
        let mut core = world.core(vec![
            tool_response("read-after", "read", json!({"path": "notes/data.txt"})),
            done(),
        ]);
        core.runtime
            .continue_goal(run, "continue".into(), world.chat())
            .unwrap();
        waiting(&mut core.events, run).await;
        let requests = core.model.observed().await;

        // The run is told that the call may have executed.
        let told = texts(&requests[0]);
        for expected in [
            "[Runtime tool error: ToolExecutionOutcomeUnknown]\n{\"call_id\":\"shell-call\",\"tool_name\":\"shell\"}",
            "[Runtime notice: CloudToolRecovery]",
            "Tool call shell-call (tool shell) may have executed; its outcome is unknown. \
             evorch has not replayed it and will not replay it automatically.",
        ] {
            assert!(told.contains(expected), "{told}");
        }

        // The environment is asked again for the next call, and still holds the old one.
        let (refused, is_error) = result_of(requests.last().unwrap(), "read-after");
        assert!(is_error, "{refused}");
        assert!(
            refused.contains("another call holds the environment"),
            "{refused}"
        );
        assert_eq!(journaled(&core, run, "read-after").len(), 1);
        assert_eq!(world.started_as("read-after"), Vec::<String>::new());

        // The interrupted call was started once, journaled once and run once.
        assert_eq!(world.started_as("shell-call"), [record.as_str()]);
        assert_eq!(world.starts().len(), 1);
        assert_eq!(journaled(&core, run, "shell-call").len(), 1);
        assert_eq!(runs(), "run\n");
        assert!(matches!(
            world.state(&record),
            State::Running | State::StopUnconfirmed
        ));
        core.runtime.cancel(run).unwrap();
        let _ = core.runtime.wait(run).await;
    });
}
