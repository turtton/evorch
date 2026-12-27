use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use cloud::local::{LocalOptions, LocalProvider};
use cloud::{CloudProvider, CreateSpec, EnvironmentId, EnvironmentName, ExecControl};
use remote_exec::connect::{ConnectError, ConnectOptions, Connection, connect};
use remote_exec::install::ExecutorBundle;
use remote_exec::ledger::Ledger;
use remote_exec::protocol::{CoreFrame, ExecFrame, Listed, Outcome, State, WireResult, decode};
use remote_exec::testing::Instrumented;
use serde_json::{Value, json};

pub const EXECUTOR: &str = env!("CARGO_BIN_EXE_evorch-tool-executor");
pub const RUN: &str = "run-test";

pub struct GuardParts {
    pub helper: Vec<u8>,
    pub manifest: Value,
}

/// The guard bundle of this host, given as the source of what is uploaded.
pub fn guard() -> GuardParts {
    let manifest = PathBuf::from(std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE").expect(
        "EVORCH_PROCESS_GUARD_BUNDLE: run scripts/guard-artifact.sh prepare --profile release --out DIR",
    ));
    let parsed: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let helper = manifest
        .parent()
        .unwrap()
        .join(parsed["helper"]["file"].as_str().unwrap());
    GuardParts {
        helper: fs::read(helper).unwrap(),
        manifest: parsed,
    }
}

pub fn bundle_with(manifest: &Value) -> ExecutorBundle {
    ExecutorBundle::from_parts(
        fs::read(EXECUTOR).unwrap(),
        guard().helper,
        serde_json::to_vec(manifest).unwrap(),
    )
    .unwrap()
}

pub fn bundle() -> &'static ExecutorBundle {
    static BUNDLE: OnceLock<ExecutorBundle> = OnceLock::new();
    BUNDLE.get_or_init(|| bundle_with(&guard().manifest))
}

/// A bundle as a development build delivers it, with the helper below `.evorch-guard`.
pub fn development_manifest() -> Value {
    let mut manifest = guard().manifest;
    let digest = manifest["helper"]["sha256"].as_str().unwrap().to_owned();
    manifest["purpose"] = "development".into();
    manifest["helper"]["file"] = format!(".evorch-guard/{digest}/evorch-process-guard").into();
    // The host's bundle may be a distribution one, whose recipe the guard accepts only for
    // that purpose.
    let mut recipe = vec!["build", "--locked"];
    if manifest["helper"]["profile"] == "release" {
        recipe.push("--release");
    }
    recipe.extend(["-p", "process-guard", "--bin", "evorch-process-guard"]);
    manifest["helper"]["build_args"] = json!(recipe);
    manifest["callers"] = json!([
        {"role": "core", "file": "evorch-core", "size_bytes": 1, "sha256": digest}
    ]);
    manifest
}

pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// One environment with a checkout.
pub struct Env {
    _dir: tempfile::TempDir,
    pub provider: Arc<Instrumented<LocalProvider>>,
    pub id: EnvironmentId,
}

impl Env {
    pub async fn new() -> Self {
        Self::named("env-test").await
    }

    pub async fn named(name: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(Instrumented::new(LocalProvider::new(
            dir.path(),
            LocalOptions::default(),
        )));
        let spec = CreateSpec {
            name: EnvironmentName::new(name).unwrap(),
        };
        let id = provider.create(&spec).await.unwrap().id;
        let env = Self {
            _dir: dir,
            provider,
            id,
        };
        fs::create_dir(env.checkout()).unwrap();
        env
    }

    /// The environment's root, resolved as the executor sees it.
    pub fn root(&self) -> PathBuf {
        self.provider
            .inner()
            .workspace(&self.id)
            .canonicalize()
            .unwrap()
    }

    pub fn checkout(&self) -> PathBuf {
        self.provider.inner().workspace(&self.id).join("project")
    }

    pub fn state_dir(&self) -> PathBuf {
        self.root().join(".evorch")
    }

    pub fn ledger_dir(&self) -> PathBuf {
        self.state_dir().join("ledger")
    }

    pub fn ledger(&self) -> Ledger {
        Ledger::new(&self.root())
    }

    pub fn bundle_dir(&self, bundle: &ExecutorBundle) -> PathBuf {
        self.state_dir().join("bin").join(bundle.bid())
    }

    /// Puts an installed bundle in place without the uploads, for tests of what comes
    /// after installation.
    pub fn preinstall(&self, bundle: &ExecutorBundle, manifest: &Value) {
        let dir = self.bundle_dir(bundle);
        fs::create_dir_all(&dir).unwrap();
        let helper = dir.join(bundle.helper_path());
        fs::create_dir_all(helper.parent().unwrap()).unwrap();
        let mode = |path: &Path, mode: u32| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        fs::copy(EXECUTOR, dir.join("evorch-tool-executor")).unwrap();
        mode(&dir.join("evorch-tool-executor"), 0o555);
        fs::write(&helper, guard().helper).unwrap();
        mode(&helper, 0o555);
        let manifest_path = dir.join("guard-bundle.json");
        fs::write(&manifest_path, serde_json::to_vec(manifest).unwrap()).unwrap();
        mode(&manifest_path, 0o444);
        fs::write(dir.join("ready"), format!("{}\n", bundle.bid())).unwrap();
    }

    pub async fn connect(&self) -> Result<Connection, ConnectError> {
        if !self.bundle_dir(bundle()).join("ready").exists() {
            self.preinstall(bundle(), &guard().manifest);
        }
        connect(
            &*self.provider,
            &self.id,
            bundle(),
            ConnectOptions::default(),
        )
        .await
    }

    pub async fn client(&self) -> Client {
        Client::new(self.connect().await.unwrap())
    }

    pub fn activation(&self, script: &str) {
        fs::create_dir_all(self.state_dir()).unwrap();
        fs::write(self.state_dir().join("activation.sh"), script).unwrap();
    }

    /// Replaces the fault plan of the executor; `{}` clears it. Atomically: a running
    /// executor may be reading it.
    pub fn faults(&self, plan: &Value) {
        let next = self.state_dir().join("faults.next");
        fs::write(&next, plan.to_string()).unwrap();
        fs::rename(next, self.state_dir().join("faults.json")).unwrap();
    }

    pub fn trace(&self) -> Vec<String> {
        fs::read_to_string(self.state_dir().join("faults.trace"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Holds the cursor of the output store, which every saved artifact waits for.
    pub fn lock_output_cursor(&self) -> fs::File {
        let euid = rustix::process::geteuid().as_raw();
        let root = self
            .state_dir()
            .join(format!("output/evorch-output-{euid}"));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .unwrap();
        let cursor = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(root.join(".next"))
            .unwrap();
        cursor.lock().unwrap();
        cursor
    }

    /// Takes a flock of the ledger, as another executor would.
    pub fn lock_ledger(&self, name: &str, shared: bool) -> fs::File {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.ledger_dir().join(name))
            .unwrap();
        if shared {
            file.lock_shared().unwrap();
        } else {
            file.lock().unwrap();
        }
        file
    }
}

/// A named pipe: reading it waits for a process to write it.
pub struct Fifo(tempfile::TempDir);

impl Fifo {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(dir.path().join("fifo"))
            .status()
            .unwrap();
        assert!(status.success());
        Self(dir)
    }

    pub fn path(&self) -> String {
        self.0.path().join("fifo").to_string_lossy().into_owned()
    }

    pub async fn read(&self) -> String {
        let path = self.path();
        tokio::task::spawn_blocking(move || fs::read_to_string(path).unwrap())
            .await
            .unwrap()
    }
}

/// A file a test tool waits for.
pub struct Release(tempfile::TempDir);

impl Release {
    pub fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    pub fn path(&self) -> String {
        self.0.path().join("release").to_string_lossy().into_owned()
    }

    pub fn release(&self) {
        fs::write(self.path(), "").unwrap();
    }
}

/// Whether no live process has this pid.
pub fn gone(pid: &str) -> bool {
    fs::read_to_string(format!("/proc/{}/stat", pid.trim())).map_or(true, |stat| {
        stat.rsplit_once(") ")
            .is_some_and(|(_, rest)| rest.starts_with('Z'))
    })
}

/// A connection with the frames that arrived before they were asked for.
pub struct Client {
    pub conn: Connection,
    pub stash: VecDeque<ExecFrame>,
    req: u64,
}

impl Client {
    pub fn new(conn: Connection) -> Self {
        Self {
            conn,
            stash: VecDeque::new(),
            req: 0,
        }
    }

    pub async fn send(&mut self, frame: CoreFrame) {
        self.conn.send(&frame).await.unwrap();
    }

    async fn find<T>(&mut self, mut pick: impl FnMut(&ExecFrame) -> Option<T>) -> T {
        if let Some((index, found)) = self
            .stash
            .iter()
            .enumerate()
            .find_map(|(index, frame)| Some((index, pick(frame)?)))
        {
            self.stash.remove(index);
            return found;
        }
        loop {
            let frame = self.conn.recv().await.unwrap();
            match pick(&frame) {
                Some(found) => return found,
                None => self.stash.push_back(frame),
            }
        }
    }

    pub async fn call_as(&mut self, call: &str, tool: &str, args: Value, parent: Option<&str>) {
        self.send(CoreFrame::Call {
            id: call.to_owned(),
            tool: tool.to_owned(),
            args,
            run_id: RUN.to_owned(),
            call_id: format!("call-{call}"),
            parent_call_id: parent.map(str::to_owned),
        })
        .await;
    }

    pub async fn call(&mut self, tool: &str, args: Value) -> String {
        let call = id();
        self.call_as(&call, tool, args, None).await;
        call
    }

    pub async fn outcome(&mut self, call: &str) -> Outcome {
        self.find(|frame| match frame {
            ExecFrame::Result { id, outcome } if id == call => Some(outcome.clone()),
            _ => None,
        })
        .await
    }

    /// Calls a tool that must complete with its stop proven.
    pub async fn run(&mut self, tool: &str, args: Value) -> (String, WireResult) {
        let call = self.call(tool, args).await;
        match self.outcome(&call).await {
            Outcome::Completed {
                result,
                stopped: true,
            } => (call, result),
            other => panic!("{tool}: {other:?}"),
        }
    }

    pub async fn ok(&mut self, tool: &str, args: Value) -> WireResult {
        let (_, result) = self.run(tool, args).await;
        assert!(!result.is_error, "{tool}: {}", result.content);
        result
    }

    pub async fn query(&mut self, call: &str) -> State {
        self.req += 1;
        let req = self.req;
        self.send(CoreFrame::Query {
            req,
            id: call.to_owned(),
        })
        .await;
        self.find(|frame| match frame {
            ExecFrame::State {
                req: answered,
                state,
                ..
            } if *answered == req => Some(state.clone()),
            _ => None,
        })
        .await
    }

    pub async fn cancel(&mut self, call: &str) -> bool {
        self.req += 1;
        let req = self.req;
        self.send(CoreFrame::Cancel {
            req,
            id: call.to_owned(),
        })
        .await;
        self.find(|frame| match frame {
            ExecFrame::CancelAck {
                req: answered,
                found,
                ..
            } if *answered == req => Some(*found),
            _ => None,
        })
        .await
    }

    pub async fn list(&mut self, run_id: &str, call_ids: Vec<String>) -> Listed {
        self.req += 1;
        let req = self.req;
        self.send(CoreFrame::List {
            req,
            run_id: run_id.to_owned(),
            call_ids,
        })
        .await;
        self.find(|frame| match frame {
            ExecFrame::Listed(listed) if listed.req == req => Some((**listed).clone()),
            _ => None,
        })
        .await
    }

    /// Whether a result of `call` has arrived already.
    pub fn answered(&self, call: &str) -> bool {
        self.stash
            .iter()
            .any(|frame| matches!(frame, ExecFrame::Result { id, .. } if id == call))
    }

    /// Closes the executor's input and returns every frame not yet taken, up to the end.
    pub async fn drain(self) -> Vec<ExecFrame> {
        let (stdin, mut frames, mut control) = self.conn.into_parts();
        drop(stdin);
        let mut rest = Vec::from(self.stash);
        while let Ok(Some(line)) = frames.line().await {
            rest.push(decode(&line).unwrap());
        }
        control.wait().await.unwrap();
        rest
    }

    /// Reads until the executor closes the stream, then returns how it ended.
    pub async fn ended(mut self) -> cloud::ExecOutcome {
        while self.conn.recv().await.is_ok() {}
        let (stdin, _frames, mut control): (_, _, Box<dyn ExecControl>) = self.conn.into_parts();
        drop(stdin);
        control.wait().await.unwrap()
    }
}
