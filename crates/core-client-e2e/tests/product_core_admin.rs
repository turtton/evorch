//! The management CLI disposes of captured work on a running macOS core (ADR 0054 step 3, D4):
//! two real executables, the sealed product core (`EVORCH_PRODUCT_CORE_EXE`) and the `evorch` CLI
//! (`EVORCH_CLI_EXE`), each a process of its own, as a user runs them. Publication alone does not
//! prove that the management effects are enabled, so this test performs them.
//!
//! 1. The product serves a conversation on an offline provider; `evorch core stop` stops it
//!    cleanly, and the seal captures the conversation.
//! 2. The seal is rewritten as one an older storage version wrote, so the next cold start quarantines its
//!    graph instead of resuming it.
//! 3. `evorch core quarantine discard` revokes that graph on the restarted core (the captured
//!    thread's scratch stays to clean, so the operation reports `failed`, discard `partial`), and
//!    `evorch core stop` stops the core again.
//!
//! Every wait is for an event: a line the core or the CLI prints, or a process's exit. A hang is
//! ended by the test runner. The core runs under the product-exec fixture's reaper, a process
//! group of its own that the runner's kill does not reach: when this test is killed, the reaper
//! sees its control socket end and kills and reaps the core's family.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

#[path = "../../evorch-core/shared-test-support/product_exec.rs"]
mod product_exec;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use product_exec::process::{LaunchSpec, ManagedProcess};
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_protocol::commands::{Command as UiCommand, ComposerRole, SendChat};
use workbench_protocol::handshake::BuildInfo;
use workbench_protocol::ids::{ClientId, ProjectId, SubmissionId, ThreadId};
use workbench_protocol::namespaces::ConversationCommand;

/// The `evorch` CLI executable, built by `cargo build -p evorch --bin evorch` and handed over the
/// way the sealed product is: a test never builds or guesses it.
const CLI_ENV: &str = "EVORCH_CLI_EXE";
const KEY_ENV: &str = "EVORCH_PRODUCT_ADMIN_KEY";

struct Dirs {
    _root: tempfile::TempDir,
    root: PathBuf,
    sockets: test_socket_dir::SocketDir,
}

impl Dirs {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        Self {
            _root: dir,
            root,
            sockets: test_socket_dir::SocketDir::new(),
        }
    }
    fn config(&self) -> PathBuf {
        self.root.join("config")
    }
    fn project(&self) -> PathBuf {
        self.root.join("project")
    }
    /// The environment the core and the CLI share, so that the CLI finds this core.
    fn vars(&self) -> Vec<(&'static str, OsString)> {
        vec![
            ("HOME", self.root.join("home").into()),
            ("XDG_STATE_HOME", self.root.join("state").into()),
            ("XDG_CACHE_HOME", self.root.join("cache").into()),
            ("XDG_RUNTIME_DIR", self.sockets.path().into()),
            (
                "DBUS_SESSION_BUS_ADDRESS",
                test_support::absent_user_bus(self.sockets.path()).into(),
            ),
            ("TOKIO_WORKER_THREADS", "2".into()),
        ]
    }
    fn write_config(&self, base_url: &str) {
        let config = self.config();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(self.project()).unwrap();
        std::fs::write(
            config.join("config.toml"),
            format!(
                r#"
[core]
idle_grace_secs = 3600
[providers.local]
type = "openai-compatible"
base_url = "{base_url}"
api_key_env = "{KEY_ENV}"
models = ["mock-model"]
default_model = "mock-model"
[[routing.routes.worker]]
profile = "local"
[compaction]
context_window_tokens = 1000000
"#
            ),
        )
        .unwrap();
        let catalog = test_support::model_catalog_dir().join("models-dev.json");
        for directory in [self.root.join("cache/evorch"), config.join("catalog")] {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::copy(&catalog, directory.join("models-dev.json")).unwrap();
        }
        let mut sidebar = workspace_state::SidebarState::default();
        sidebar
            .add_project(
                workspace_state::ProjectId::new("p"),
                "admin",
                &self.project(),
            )
            .unwrap();
        sidebar.projects[0].trust = workspace_state::TrustState::Approved;
        std::fs::write(
            config.join("sidebar.json"),
            serde_json::to_vec(&sidebar).unwrap(),
        )
        .unwrap();
    }
}

/// A running product core, the leader of a family its reaper takes back on drop.
struct Core {
    process: ManagedProcess,
    socket: PathBuf,
}

impl Core {
    fn start(dirs: &Dirs) -> Self {
        let artifact = test_support::product_artifact::require_from_env();
        let mut spec = LaunchSpec::new(&artifact.exe);
        spec.arg("--config-dir")
            .arg(dirs.config())
            .env(KEY_ENV, "offline")
            .current_dir(&dirs.root);
        for (name, value) in dirs.vars() {
            spec.env(name, value);
        }
        let mut process = ManagedProcess::spawn(spec).unwrap();
        let (socket, _) = process
            .wait_for_event(|line| {
                let ready: serde_json::Value = serde_json::from_str(line).ok()?;
                if ready["status"] != "ready" {
                    return None;
                }
                ready["socket"].as_str().map(PathBuf::from)
            })
            .unwrap_or_else(|error| panic!("the core ended before Ready: {error:?}"));
        Self { process, socket }
    }

    fn exited(mut self) -> (std::process::ExitStatus, String) {
        let status = self.process.wait_exit_event().expect("the core's exit");
        let report = self.process.join();
        assert!(
            report.orphans.is_empty() && !report.reaper_lost,
            "{report:?}"
        );
        (status, report.stderr)
    }
}

fn cli(dirs: &Dirs, args: &[&str]) -> (i32, String) {
    let exe = std::env::var_os(CLI_ENV)
        .unwrap_or_else(|| panic!("{CLI_ENV} must name the `evorch` CLI executable"));
    let output = Command::new(exe)
        .envs(dirs.vars())
        .current_dir(&dirs.root)
        .arg("core")
        .args(args)
        .arg("--user-config")
        .arg(dirs.config())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.code().unwrap(), text)
}

async fn converse(socket: &Path) {
    let client = WorkbenchClient::connect(
        UnixTransport::connect(socket).await.unwrap(),
        ClientConfig::new(
            ClientId::new("product-admin").unwrap(),
            BuildInfo {
                name: "product-admin-test".into(),
                version: "1".into(),
                revision: None,
            },
        ),
    )
    .await
    .unwrap();
    let reply = client
        .command(UiCommand::Conversation(ConversationCommand::SendChat(
            SendChat {
                project: ProjectId::new("p").unwrap(),
                thread: ThreadId::new("captured").unwrap(),
                submission_id: SubmissionId::new("before-stop").unwrap(),
                composer_role: ComposerRole::Worker,
                text: "A conversation the clean stop captures".into(),
                skills: vec![],
                attachments: vec![],
                model_preference: None,
                fork_seed: None,
                thread_review: None,
            },
        )))
        .await
        .unwrap();
    assert!(reply.run_id.is_some(), "{reply:?}");
}

/// The id of the seal `evorch core stop` confirmed: `Seal confirmed (<id>, revision <n>)`.
fn sealed(output: &str) -> String {
    let start = output
        .find("Seal confirmed (")
        .unwrap_or_else(|| panic!("no seal: {output}"))
        + "Seal confirmed (".len();
    let rest = &output[start..];
    rest[..rest.find(',').unwrap()].to_owned()
}

/// The first id the CLI lists, the one argument its `show` and disposal commands take.
fn listed_id(output: &str) -> String {
    output
        .lines()
        .skip(1)
        .find_map(|line| line.trim().split_once(" (revision "))
        .map(|(graph, _)| graph.to_owned())
        .unwrap_or_else(|| panic!("no graph listed: {output}"))
}

#[test]
#[ignore = "role: the reaper of one supervised family (product_exec::reaper)"]
fn f4p_family_reaper() {
    product_exec::reaper::run();
}

#[test]
fn the_cli_revokes_a_quarantined_graph_and_stops_a_running_product_core() {
    let dirs = Dirs::new();
    let provider = StreamingMockOpenAi::spawn(vec![ScriptedResponse::text_stream(
        "answer",
        "mock-model",
        ["Answered before the stop."],
    )]);
    dirs.write_config(&provider.base_url());

    // 1. A clean stop seals the conversation.
    let core = Core::start(&dirs);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(converse(&core.socket));
    let (code, stopped) = cli(&dirs, &["stop", "--yes"]);
    assert_eq!(code, 0, "{stopped}");
    let seal = sealed(&stopped);
    let (status, log) = core.exited();
    assert!(status.success(), "{status}: {log}");

    // 2. The seal of an older storage version: the next cold start quarantines its graph.
    let storage = storage::StorageConfig {
        db_path: dirs.config().join("evorch-events.db"),
        ..Default::default()
    };
    let current = *storage::supported_schema_versions().unwrap().end();
    storage::Database::open(&storage)
        .unwrap()
        .rewrite_clean_seal_storage_version_for_test(&seal, current - 1)
        .unwrap();

    // 3. The restarted core lists the quarantined graph, and the CLI discards it.
    let core = Core::start(&dirs);
    let tx = storage::Database::open_read_only(&storage.db_path)
        .unwrap()
        .restart_transaction(&seal)
        .unwrap()
        .unwrap();
    assert_eq!(
        tx.failure_reason.as_deref(),
        Some(
            format!(
                "clean stop seal storage_version mismatch: sealed={}, current={current}",
                current - 1
            )
            .as_str()
        ),
        "the graph is quarantined for the storage version, not for a build identity: {tx:?}"
    );
    let (code, before) = cli(&dirs, &["quarantine", "list"]);
    assert_eq!(code, 0, "{before}");
    assert!(before.starts_with("1 quarantined graph(s)"), "{before}");
    let graph = listed_id(&before);
    let (code, discarded) = cli(&dirs, &["quarantine", "discard", &graph, "--yes"]);
    // Revocation alone is not success: the leaf cannot prove the captured
    // thread's scratch clean, so the operation completes as failed.
    assert_eq!(code, 1, "{discarded}");
    assert!(
        discarded.contains("completed, outcome failed"),
        "{discarded}"
    );
    let (code, shown) = cli(&dirs, &["quarantine", "show", &graph]);
    assert_eq!(code, 0, "{shown}");
    assert!(
        shown.contains("eligibility revoked") && shown.contains("discard partial"),
        "{shown}"
    );
    let quarantine = storage::Database::open_read_only(&storage.db_path)
        .unwrap()
        .quarantine_snapshot(10)
        .unwrap();
    let revoked: Vec<bool> = quarantine
        .graphs
        .iter()
        .filter(|graph| graph.restart_id == seal)
        .map(|graph| graph.revoked)
        .collect();
    assert_eq!(revoked, [true], "{quarantine:?}");

    // The core stops cleanly again, through the same CLI.
    let (code, stopped) = cli(&dirs, &["stop", "--yes"]);
    assert_eq!(code, 0, "{stopped}");
    let (status, log) = core.exited();
    assert!(status.success(), "{status}: {log}");
}
