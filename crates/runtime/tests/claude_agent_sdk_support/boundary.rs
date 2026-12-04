//! Launch the G1 observation client with the product inference sandbox and ledger.
//! This uses the real pinned SDK but deliberately bypasses the text-only product
//! bridge protocol. A result here says nothing about whether the host can reach it.
use super::{HOST_TOOL_DESCRIPTION, MODEL, PNG, bundle_dir, host_tool_schema, huge_png, mock};
use base64::{Engine, engine::general_purpose::STANDARD};
use providers::provider::claude_agent_sdk::{BridgeBundle, MAX_FRAME_BYTES};
use sandbox::{
    ChildKind, SpawnLedger,
    egress::{EgressPolicy, EgressRelay},
    inference::*,
    ledger::ChildStats,
    owned::OwnedChild,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, process::Stdio, sync::Arc};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

pub const OPUS: &str = "claude-opus-4-6";
pub const OLD_PROMPT: &str = "G1 host base. Model preset: OLD-SONNET.";
pub const NEW_PROMPT: &str = "G1 host base. Model preset: NEW-OPUS.";

pub struct Observation {
    pub trace: Vec<Value>,
    pub wire: Vec<mock::Recorded>,
    pub checkpoints: Vec<(String, usize)>,
}

/// One checkpoint a probe reached: the Messages requests the Rust-side mock had counted
/// at that moment (it counts a request when its headers arrive) and what the probe
/// attached to it.
#[derive(Clone, Debug)]
pub struct Checkpoint {
    pub name: String,
    pub requests: usize,
    pub info: Value,
}

/// How one probe process ended. A probe killed at a checkpoint never prints its trace.
pub struct Ran {
    pub trace: Option<Vec<Value>>,
    pub checkpoints: Vec<Checkpoint>,
    pub child_stats: ChildStats,
    /// The probe's whole process tree, taken just before the harness killed it (empty when
    /// it was not killed).
    pub tree_at_kill: Vec<Proc>,
}

impl Ran {
    pub fn checkpoint(&self, name: &str) -> &Checkpoint {
        let hits: Vec<_> = self.checkpoints.iter().filter(|c| c.name == name).collect();
        assert_eq!(hits.len(), 1, "{name}: {:?}", self.checkpoints);
        hits[0]
    }
}

/// The pinned bundle, the offline mock, the egress relay and one spawn ledger, shared by
/// every probe process of one observation. The config dir is shared too, so a later
/// probe sees what an earlier one left on disk.
pub struct Harness {
    pub mock: mock::Mock,
    dir: test_socket_dir::SplitDir,
    relay: EgressRelay,
    pub ledger: SpawnLedger,
    bundle: BridgeBundle,
    sdk_sha: String,
    manifest: Value,
    ca: PathBuf,
    pub config: PathBuf,
}

impl Harness {
    pub async fn start() -> Self {
        let mock = mock::Mock::start().await;
        let dir = test_socket_dir::SplitDir::new();
        let ca = dir.sockets().join("ca.pem");
        let config = dir.sockets().join("config");
        std::fs::create_dir(&config).unwrap();
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let addr = mock.addr; // No DNS, and no other possible target.
        let relay = EgressRelay::start(
            dir.sockets().join("e.sock"),
            EgressPolicy::anthropic_inference(),
            Arc::new(move |_, _| Box::pin(TcpStream::connect(addr))),
        )
        .unwrap();
        let ledger = SpawnLedger::new();
        let root = bundle_dir();
        let bundle = BridgeBundle::open_trusted(&root).unwrap();
        bundle.verify_cli().unwrap();
        let pin: Value = serde_json::from_slice(include_bytes!(
            "../../../../sidecars/claude-agent-sdk/pin.json"
        ))
        .unwrap();
        let sdk = std::fs::read(
            bundle
                .entry()
                .parent()
                .unwrap()
                .join("node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs"),
        )
        .unwrap();
        let sdk_sha = format!("{:x}", Sha256::digest(sdk));
        assert_eq!(sdk_sha, pin["sdk"]["sdkMjsSha256"]);
        assert_eq!(bundle.sdk_version(), pin["sdk"]["version"]);
        assert_eq!(
            bundle.claude_code_version(),
            pin["sdk"]["claudeCodeVersion"]
        );
        let manifest: Value =
            serde_json::from_slice(&std::fs::read(root.join("bundle.json")).unwrap()).unwrap();
        assert_eq!(
            manifest["cli_sha256"],
            pin["platforms"]["x86_64-linux"]["cliSha256"]
        );
        Self {
            mock,
            dir,
            relay,
            ledger,
            bundle,
            sdk_sha,
            manifest,
            ca,
            config,
        }
    }

    /// Run one probe process. `budget` bounds the Messages requests of the whole mock.
    /// `extra` is merged into the probe's spec. With `kill_at`, the harness kills the
    /// probe's whole process group (`OwnedChild::kill_and_wait`: Node, the CLI and every
    /// descendant) the moment the probe reports that checkpoint, and never acknowledges it.
    pub async fn run(&self, mode: &str, budget: usize, extra: Value, kill_at: Option<&str>) -> Ran {
        let mock = &self.mock;
        if mode == "interrupted" {
            // Capture the self-started request as sent; only the mock reply waits for MCP.
            mock.hold_response(3);
        }
        let mut sandbox = InferenceSandbox::detect(
            self.bundle.ro_paths().to_vec(),
            Some(self.bundle.loader().to_path_buf()),
            self.config.clone(),
            self.relay.socket_path().to_path_buf(),
            Some(&self.ledger),
        )
        .unwrap()
        .with_ro_file(self.ca.clone(), PathBuf::from("/ca/trusted.pem"))
        .unwrap();
        if mode == "large-image" {
            let large = self.dir.sockets().join("large.png");
            let data = huge_png();
            assert!(data.len() <= 3_932_160);
            assert!(STANDARD.encode(&data).len() > MAX_FRAME_BYTES);
            std::fs::write(&large, data).unwrap();
            sandbox = sandbox
                .with_ro_file(large, PathBuf::from("/large.png"))
                .unwrap();
        }
        let mut spec = json!({"mode": mode, "entry": self.bundle.entry(), "cli": self.bundle.cli(), "library_path": self.bundle.library_path(),
            "relay": SANDBOX_RELAY_SOCKET, "home": SANDBOX_HOME, "work": SANDBOX_WORK, "config": SANDBOX_CONFIG_DIR, "tmp": SANDBOX_TMP,
            "sonnet": MODEL, "opus": OPUS, "old_prompt": OLD_PROMPT, "new_prompt": NEW_PROMPT, "png": PNG,
            "tool_description": HOST_TOOL_DESCRIPTION, "tool_schema": host_tool_schema()});
        for (key, value) in extra.as_object().into_iter().flatten() {
            spec[key] = value.clone();
        }
        let live = std::env::var_os("EVORCH_PROBE_DEBUG").is_some();
        spec["debug"] = json!(live);
        let mut command = sandbox.command(
            self.bundle.node(),
            &[
                "--input-type=module".into(),
                "-e".into(),
                include_str!("boundary_probe.mjs").into(),
                spec.to_string(),
            ],
            &[
                ("NODE_EXTRA_CA_CERTS".into(), "/ca/trusted.pem".into()),
                ("HOME".into(), SANDBOX_HOME.into()),
                ("TMPDIR".into(), SANDBOX_TMP.into()),
            ],
        );
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = OwnedChild::spawn_blocking(
            Some(self.ledger.clone()),
            ChildKind::ClaudeAgentSdk,
            None,
            command,
        )
        .await
        .unwrap();
        let mut stdin = child.take_stdin().unwrap();
        let mut stdout = BufReader::new(child.take_stdout().unwrap()).lines();
        let stderr = child.take_stderr().unwrap();
        let errors = tokio::spawn(async move {
            let mut err = String::new();
            let mut lines = BufReader::new(stderr).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                if live {
                    eprintln!("probe stderr: {line}");
                }
                err.push_str(&line);
                err.push('\n');
            }
            err
        });
        let mut checkpoints = Vec::new();
        let mut tree_at_kill = Vec::new();
        let root = child.id().expect("a running probe has a pid");
        let read_trace = async {
            let mut trace = String::new();
            while let Some(line) = stdout.next_line().await? {
                let msg: Value = serde_json::from_str(&line)?;
                if let Some(name) = msg["checkpoint"].as_str() {
                    let requests = mock.requests().len();
                    let mut info = msg["info"].clone();
                    if let Some(session) = info["session_id"].as_str() {
                        info["processes_naming_session"] = json!(processes_naming(session));
                    }
                    checkpoints.push(Checkpoint {
                        name: name.to_owned(),
                        requests,
                        info,
                    });
                    if kill_at == Some(name) {
                        tree_at_kill = process_tree(root)
                            .unwrap_or_else(|e| panic!("old process tree unobservable: {e}"));
                        return Ok::<_, std::io::Error>((String::new(), true));
                    }
                    if mode == "interrupted" && name == "resume-catalog-ready" {
                        mock.release();
                    }
                    stdin
                        .write_all(format!("{{\"requests\":{requests}}}\n").as_bytes())
                        .await?;
                } else {
                    trace = line;
                }
            }
            Ok((trace, false))
        };
        let (out, killed, status) = tokio::select! {
            biased;
            () = mock.wait_requests(budget + 1) => {
                child.kill().unwrap();
                child.wait().await.unwrap();
                panic!("{mode}: exceeded budget of {budget} Messages requests");
            }
            result = async {
                let (trace, killed) = read_trace.await.unwrap();
                let status = if killed {
                    child.kill_and_wait().await.unwrap()
                } else {
                    child.wait().await.unwrap()
                };
                (trace, killed, status)
            } => result,
        };
        let err = errors.await.unwrap();
        self.ledger.reap_all_children().await.unwrap();
        let child_stats = self.ledger.child_stats();
        assert_eq!(child_stats.unconfirmed, 0);
        assert_eq!(child_stats.reaped, child_stats.registered);
        let summary: Vec<_> = mock.requests().iter().map(summarize_wire).collect();
        eprintln!(
            "{mode} {extra}: SDK={} sha256={}; CLI={} sha256={}; Node={}
SDK trace: {out}
Wire counts at checkpoints: {:?}
Messages: {}
Other HTTP: {:?}",
            self.bundle.sdk_version(),
            self.sdk_sha,
            self.bundle.claude_code_version(),
            self.manifest["cli_sha256"],
            self.bundle.node_version(),
            checkpoints
                .iter()
                .map(|c| (c.name.as_str(), c.requests))
                .collect::<Vec<_>>(),
            json!(summary),
            mock.other_paths()
        );
        if killed {
            return Ran {
                trace: None,
                checkpoints,
                child_stats,
                tree_at_kill,
            };
        }
        assert!(status.success(), "{mode}: {status}: {err}");
        let evidence: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(evidence["node"], format!("v{}", self.bundle.node_version()));
        assert_eq!(evidence["isolation"]["ok"], true);
        Ran {
            trace: Some(evidence["trace"].as_array().unwrap().clone()),
            checkpoints,
            child_stats,
            tree_at_kill,
        }
    }
}

/// A process of the host, identified by pid and start time so that a reused pid is not
/// mistaken for it. Parent, group and start time come from one read of `/proc/<pid>/stat`;
/// the command line is extra information that may be unreadable, and its absence never
/// removes a process from a tree.
#[derive(Clone, Debug, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub start: u64,
    pub cmdline: Option<String>,
}

impl Proc {
    pub fn label(&self) -> String {
        format!("{}@{}", self.pid, self.start)
    }

    pub fn names(&self, text: &str) -> bool {
        self.cmdline.as_deref().is_some_and(|c| c.contains(text))
    }
}

struct Stat {
    state: char,
    ppid: u32,
    pgid: u32,
    start: u64,
}

/// One read of `/proc/<pid>/stat`: `Ok(None)` when the process does not exist (any more),
/// `Err` when it cannot be observed (permission, I/O, an unparsable line). The command name
/// may hold spaces and parentheses, so the fields are counted after its last `)`.
fn read_stat(pid: u32) -> Result<Option<Stat>, String> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => {
            return Ok(None);
        }
        Err(e) => return Err(format!("pid {pid}: cannot read stat: {e}")),
    };
    let bad = || format!("pid {pid}: unparsable stat {stat:?}");
    let rest = &stat[stat.rfind(')').ok_or_else(bad)? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let field = |i: usize| fields.get(i).ok_or_else(bad);
    Ok(Some(Stat {
        state: field(0)?.chars().next().ok_or_else(bad)?,
        ppid: field(1)?.parse().map_err(|_| bad())?,
        pgid: field(2)?.parse().map_err(|_| bad())?,
        start: field(19)?.parse().map_err(|_| bad())?,
    }))
}

/// `root` and everything below it by parent links, plus every process in its process group
/// when it leads one (a descendant that was re-parented keeps the group). Command lines are
/// not consulted: a descendant that never names the session is in the tree all the same.
/// A process that cannot be observed is an error, never an absence.
pub fn process_tree(root: u32) -> Result<Vec<Proc>, String> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir("/proc").map_err(|e| format!("cannot list /proc: {e}"))? {
        let name = entry
            .map_err(|e| format!("cannot list /proc: {e}"))?
            .file_name();
        let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Some(stat) = read_stat(pid)? {
            all.push(Proc {
                pid,
                ppid: stat.ppid,
                pgid: stat.pgid,
                start: stat.start,
                cmdline: std::fs::read(format!("/proc/{pid}/cmdline"))
                    .ok()
                    .map(|c| String::from_utf8_lossy(&c).replace('\0', " ")),
            });
        }
    }
    let leader = all.iter().any(|p| p.pid == root && p.pgid == root);
    let mut members = vec![root];
    let mut grown = true;
    while grown {
        grown = false;
        for p in &all {
            let in_tree = members.contains(&p.ppid) || (leader && p.pgid == root);
            if in_tree && !members.contains(&p.pid) {
                members.push(p.pid);
                grown = true;
            }
        }
    }
    if !members.iter().all(|m| all.iter().any(|p| p.pid == *m)) {
        return Err(format!("the root {root} of the tree does not exist"));
    }
    Ok(all
        .into_iter()
        .filter(|p| members.contains(&p.pid))
        .collect())
}

/// Those of `tree` that still run: same pid and start time, not a zombie (whose process is
/// gone and waits only for its parent's `wait`). A gone process, a reused pid and a zombie
/// are not running; a process that cannot be observed is an `Err` naming it.
pub fn still_running(tree: &[Proc]) -> Result<Vec<Proc>, String> {
    let mut running = Vec::new();
    for p in tree {
        if read_stat(p.pid)?.is_some_and(|s| s.state != 'Z' && s.start == p.start) {
            running.push(p.clone());
        }
    }
    Ok(running)
}

/// Waits until nothing of `tree` runs. The processes are not children of this one, so nothing
/// signals their exit: `/proc` is looked at again at intervals, elapsed time is never the
/// success condition, and a process that never goes away is a hang that nextest bounds. What
/// is left is printed whenever it changes.
pub async fn wait_until_gone(tree: &[Proc]) {
    let mut shown = Vec::new();
    loop {
        let running = still_running(tree).unwrap_or_else(|e| panic!("process unobservable: {e}"));
        if running.is_empty() {
            return;
        }
        let labels: Vec<String> = running.iter().map(Proc::label).collect();
        if labels != shown {
            eprintln!("waiting for process(es) to exit: {labels:?}");
            shown = labels;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Host processes whose command line names this session ID. A positive count while the
/// session lives is what makes a later zero mean something.
pub fn processes_naming(session: &str) -> usize {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
        })
        .filter_map(|entry| std::fs::read(entry.path().join("cmdline")).ok())
        .filter(|cmdline| String::from_utf8_lossy(cmdline).contains(session))
        .count()
}

pub async fn observe(mode: &str, budget: usize) -> Observation {
    let harness = Harness::start().await;
    let ran = harness.run(mode, budget, json!({}), None).await;
    let wire = harness.mock.requests();
    assert!(wire.len() <= budget);
    assert!(
        wire.iter().all(|r| !r.body.is_null()),
        "header without body"
    );
    Observation {
        trace: ran.trace.unwrap(),
        wire,
        checkpoints: ran
            .checkpoints
            .into_iter()
            .map(|c| (c.name, c.requests))
            .collect(),
    }
}

fn summarize_wire(request: &mock::Recorded) -> Value {
    fn shape(value: &Value) -> Value {
        match value {
            Value::Array(items) => Value::Array(items.iter().map(shape).collect()),
            Value::Object(map) if value["type"] == "image" => {
                let data = STANDARD
                    .decode(value["source"]["data"].as_str().unwrap())
                    .unwrap();
                json!({"type": "image", "mime": map["source"]["media_type"], "bytes": data.len(),
                    "sha256": format!("{:x}", Sha256::digest(&data))})
            }
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter(|(k, _)| *k != "cache_control")
                    .map(|(k, v)| (k.clone(), shape(v)))
                    .collect(),
            ),
            Value::String(text) if text.len() > 256 => {
                json!({"start": text.chars().take(200).collect::<String>(),
                "bytes": text.len(), "sha256": format!("{:x}", Sha256::digest(text))})
            }
            _ => value.clone(),
        }
    }
    json!({ "model": request.model, "stream": request.body["stream"], "prompt_bytes": request.prompt_bytes, "cached_bytes": request.cached_bytes,
        "system": shape(&request.body["system"]), "tools": shape(&request.body["tools"]), "messages": shape(&request.body["messages"]) })
}
