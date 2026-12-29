//! R3-DIAG-6 on the product path: an identifying value that a failing child could print, put on
//! the real stderr of Claude Code (N), on the bridge's own stderr (R), or into the service's
//! answer to a refused credential (P), is looked for everywhere the product shows or keeps what
//! a failure leaves: the error the host shows, the log, every answer and history the run
//! produced, every request that reached the (stand-in) service, and the whole of the run's own
//! areas, the raw bytes of the pipe in both directions included. The same scenario run offline
//! is the positive control: the scan must find the value where the offline launch is allowed
//! to carry it, so that "not found" is not "could not look".
//!
//! Known limit, reported apart: Claude Code's own transcript copy may keep the text of a
//! service's error; it is not a place the host shows, and it is listed, not excluded silently.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "claude_agent_sdk_bridge/diag.rs"]
mod diag;
#[path = "claude_agent_sdk_bridge/live_rig.rs"]
mod live_rig;
#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/profile.rs"]
mod profile;
#[path = "claude_agent_sdk_bridge/tree.rs"]
#[allow(dead_code)]
mod tree;

use std::sync::{Arc, Mutex, OnceLock};

#[cfg(target_os = "linux")]
use diag::kill_claude_of_ledger;
use diag::{Cli, Entry, contains, marker, scan_tree, stand_in_bundle};
use live_rig::{LiveRig, RigSpec};
use mock::MessagesFailure;
use profile::private_dir;
use providers::{
    ChatResponse, ContentBlock, Message, ProviderError, Role,
    provider::claude_agent_sdk::{
        HostProc, StopCause, TreeWatch, confirm_stopped, run_copy_dir,
        suspend_all_confirmed_for_tests, wait_retired,
    },
};

/// The log, as one string: every event of this process, formatted.
fn log() -> &'static Arc<Mutex<Vec<u8>>> {
    static LOG: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOG.get_or_init(|| {
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buffer);
                Ok(buffer.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let shared = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::clone(&shared);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || Sink(Arc::clone(&writer)))
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        shared
    })
}

fn logged() -> String {
    String::from_utf8_lossy(&log().lock().unwrap()).into_owned()
}

/// Everything the product showed or kept of one scenario, as text per place.
struct Seen {
    /// What the user and the lead are shown, and what the model is given: errors, answers.
    shown: String,
    log: String,
    /// What reached the stand-in service (the model's input, ToolResults included).
    requests: String,
    /// The run's own areas: how many files were read, the files that hold the value, and
    /// the raw bytes of the pipe in both directions.
    files_read: usize,
    file_hits: Vec<String>,
    pipe_out: Vec<u8>,
    pipe_in: Vec<u8>,
}

#[cfg(target_os = "linux")]
fn text_of(response: &ChatResponse) -> String {
    format!("{:?}", response.message)
}

/// What the test's run started that could write below the rig's base.
enum Started<'a> {
    /// A session, whose last launch is on record, and the trees of its earlier launches (the
    /// record names the last one only).
    Session(&'a str, Vec<TreeWatch>),
    /// The stand-in bridge that ends before it is ready, and with it no CLI.
    BridgeOnly(&'a str),
}

impl Started<'_> {
    /// Fails the test unless every process that could write is seen gone.
    fn assert_over(self) {
        match self {
            Self::Session(run, earlier) => {
                confirm_stopped(run)
                    .unwrap_or_else(|why| panic!("{run} is not confirmed stopped: {why:?}"));
                for mut tree in earlier {
                    let running = tree.observe(&HostProc).expect("the tree is observed whole");
                    assert!(running.is_empty(), "{run} still runs: {running:?}");
                }
            }
            // The record of a launch that made no session names no tree. The bridge is the only
            // process that starts a CLI, it is over, and nothing was ever written to the config.
            Self::BridgeOnly(run) => {
                let why = confirm_stopped(run).expect_err("the launch made a session");
                assert_eq!(why.cause(), StopCause::LaunchUnconfirmed, "{why:?}");
                let config = run_copy_dir(run).unwrap().join("config");
                let mut entries = std::fs::read_dir(config).expect("the run's config is listed");
                assert!(
                    entries.next().is_none(),
                    "something wrote the config of {run}"
                );
            }
        }
    }
}

/// The trees of the sessions that run now.
fn running_trees(rig: &LiveRig) -> Vec<TreeWatch> {
    let leaders = rig.ledger.children().into_iter().map(|child| child.leader);
    let trees: Vec<TreeWatch> = leaders
        .map(|leader| {
            let leader = u32::try_from(leader.expect("the launch runs")).unwrap();
            let root = TreeWatch::identify(&HostProc, leader).expect("the launch is observed");
            TreeWatch::take(&HostProc, root).expect("the tree is taken whole")
        })
        .collect();
    assert!(!trees.is_empty(), "no session runs");
    trees
}

/// Looks at every place once no CLI of the rig runs. A reply leaves the CLI running, and a turn
/// that failed leaves its session to be stopped on a task of its own: either CLI can remove
/// `.claude.json.lock` between the listing of its config and the visit of the lock directory.
/// The sessions are stopped and the runs are not ended, so that the strict scan still sees the
/// CLI's copy. Waiting for the stops does not say that they were confirmed: `started` does.
async fn look(rig: &LiveRig, started: Started<'_>, shown: &str, values: &[String]) -> Seen {
    suspend_all_confirmed_for_tests().await;
    wait_retired().await;
    let children = rig.ledger.child_stats();
    assert_eq!(children.unconfirmed, 0);
    assert_eq!(children.reaped, children.registered);
    started.assert_over();
    let scan = scan_tree(&rig.base, values, &[]).expect("the run areas are scanned whole");
    let mut pipe_out = Vec::new();
    let mut pipe_in = Vec::new();
    let mut pending = vec![rig.base.clone()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.file_name().is_some_and(|n| n == diag::TEE_OUT) {
                pipe_out.extend(std::fs::read(&path).unwrap());
            } else if path.file_name().is_some_and(|n| n == diag::TEE_IN) {
                pipe_in.extend(std::fs::read(&path).unwrap());
            }
        }
    }
    Seen {
        shown: shown.to_owned(),
        log: logged(),
        requests: rig
            .mock
            .requests()
            .iter()
            .map(|r| r.body.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        files_read: scan.files,
        file_hits: scan.hits,
        pipe_out,
        pipe_in,
    }
}

impl Seen {
    /// The places the value is in, by name.
    fn holds(&self, value: &str) -> Vec<&'static str> {
        let mut places = Vec::new();
        if self.shown.contains(value) {
            places.push("shown");
        }
        if self.log.contains(value) {
            places.push("log");
        }
        if self.requests.contains(value) {
            places.push("requests");
        }
        if contains(&self.pipe_out, value) {
            places.push("pipe_out");
        }
        if contains(&self.pipe_in, value) {
            places.push("pipe_in");
        }
        if !self.file_hits.is_empty() {
            places.push("files");
        }
        places
    }
}

async fn user_turn(
    rig: &LiveRig,
    run: &str,
    history: &mut Vec<Message>,
    text: &str,
) -> Result<ChatResponse, ProviderError> {
    history.push(LiveRig::text(Role::User, text));
    let response = rig.send(run, history).await?;
    history.push(response.message.clone());
    Ok(response)
}

fn private_stub() -> tempfile::TempDir {
    private_dir()
}

// Given: a stand-in Claude Code that writes an identifying value to its real stderr, with the
//        pipe's two directions kept by a tee; the real one behind it; run offline (the control)
//        and live
// When: a normal turn runs, then Claude Code is ended from outside and the next turn is sent
// Then: offline, the value is found in the pipe's raw bytes (so the scan can see it); live, it
//       is in no place: not in what is shown, the log, the answers, the requests that reached the
//       service, any file of the run's areas, or either direction of the pipe
// macOS: a stand-in CLI cannot run under the exec allowlist (ADR 0053 D4).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_cli_stderr_value_reaches_the_offline_pipe_and_no_place_of_a_live_run() {
    let _ = log();
    for offline in [true, false] {
        let value = marker("cli-stderr");
        let stub = private_stub();
        let _ = stand_in_bundle(stub.path(), Entry::Tee, Cli::Stderr(&value));
        let rig = LiveRig::with(RigSpec {
            bundle: Some(stub.path().to_path_buf()),
            offline,
            ..Default::default()
        })
        .await;
        let mut history = Vec::new();
        let mut shown = String::new();
        let first = user_turn(&rig, "run-n", &mut history, "hello there").await;
        if first.is_err() {
            eprintln!("LOG {}", logged());
        }
        let first = first.unwrap();
        shown.push_str(&text_of(&first));
        let started = Started::Session("run-n", running_trees(&rig));
        kill_claude_of_ledger(&rig.ledger);
        let second = user_turn(&rig, "run-n", &mut history, "and again").await;
        match &second {
            Ok(response) => shown.push_str(&text_of(response)),
            Err(error) => shown.push_str(&format!("{error} {error:?}")),
        }
        let seen = look(&rig, started, &shown, std::slice::from_ref(&value)).await;
        assert!(seen.files_read > 0 && !seen.pipe_out.is_empty() && !seen.pipe_in.is_empty());
        let places = seen.holds(&value);
        if offline {
            assert!(
                places.contains(&"pipe_out"),
                "the positive control: the offline pipe carries the stderr: {places:?}"
            );
        } else {
            assert_eq!(
                places,
                Vec::<&str>::new(),
                "a live run shows or keeps the value"
            );
        }
    }
}

// Given: a bridge stand-in that writes an identifying value to its own stderr and closes
// When: the product client sends a turn, offline (the control) and live
// Then: offline, the value is in the log (the end of the pipe carries it); live, in no place
#[tokio::test(flavor = "multi_thread")]
async fn a_bridge_stderr_value_reaches_the_offline_log_and_no_place_of_a_live_run() {
    let _ = log();
    for offline in [true, false] {
        let value = marker("bridge-stderr");
        let stub = private_stub();
        let _ = stand_in_bundle(stub.path(), Entry::NoisyAndGone(&value), Cli::PassThrough);
        let rig = LiveRig::with(RigSpec {
            bundle: Some(stub.path().to_path_buf()),
            offline,
            ..Default::default()
        })
        .await;
        let mut history = Vec::new();
        let error = user_turn(&rig, "run-r", &mut history, "hello there")
            .await
            .expect_err("the stand-in ends before it is ready");
        let shown = format!("{error} {error:?}");
        let started = Started::BridgeOnly("run-r");
        let seen = look(&rig, started, &shown, std::slice::from_ref(&value)).await;
        let places = seen.holds(&value);
        if offline {
            assert!(places.contains(&"log"), "the positive control: {places:?}");
        } else {
            assert_eq!(places, Vec::<&str>::new());
        }
    }
}

// Given: a service that refuses the credential with a body that carries an identifying value,
//        offline (the control: the same status through the offline path) and live
// When: a turn is sent and fails
// Then: live, the value is in no place the host shows or keeps; the one place that may keep
//       the service's error text is Claude Code's own transcript copy, which is reported
#[tokio::test(flavor = "multi_thread")]
async fn a_service_error_text_is_in_no_place_the_host_shows_or_keeps() {
    let _ = log();
    for offline in [true, false] {
        let rig = LiveRig::with(RigSpec {
            offline,
            ..Default::default()
        })
        .await;
        let value = if offline {
            let value = marker("service-error");
            rig.mock.fail_messages(MessagesFailure::Status(
                401,
                format!(r#"{{"type":"error","error":{{"type":"authentication_error","message":"{value}"}}}}"#),
            ));
            value
        } else {
            rig.mock.oauth_revoke_messages();
            mock::REVOKED_MARKER.to_owned()
        };
        let mut history = Vec::new();
        let error = user_turn(&rig, "run-p", &mut history, "hello there")
            .await
            .expect_err("the credential is refused");
        let shown = format!("{error} {error:?}");
        let started = Started::Session("run-p", Vec::new());
        let seen = look(&rig, started, &shown, std::slice::from_ref(&value)).await;
        let places = seen.holds(&value);
        // The transcript copy of Claude Code is the one place that may hold the text.
        let outside_transcript: Vec<&String> = seen
            .file_hits
            .iter()
            .filter(|path| !(path.contains("/projects/") && path.ends_with(".jsonl")))
            .collect();
        if offline {
            assert!(
                places.contains(&"shown"),
                "the positive control: the offline error shows the service text: {places:?}"
            );
        } else {
            assert!(seen.files_read > 0);
            assert!(
                !places
                    .iter()
                    .any(|p| matches!(*p, "shown" | "log" | "requests" | "pipe_out" | "pipe_in")),
                "live: {places:?}"
            );
            assert!(outside_transcript.is_empty(), "{outside_transcript:?}");
            eprintln!(
                "transcript copies holding the service text (known limit): {:?}",
                seen.file_hits
            );
        }
    }
}

// Given: a tool call the host answers with a ToolResult that carries an identifying value
// When: the answer reaches the product client and the model's next input is recorded
// Then: the value reaches the model's input exactly where the host put it, and nothing else of
//       the run (log, files other than the CLI's copy) holds it more than the control: the scan
//       sees values that really passed through
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_result_reaches_the_model_and_the_scan_can_see_it() {
    let _ = log();
    let rig = LiveRig::new().await;
    let value = marker("tool-result");
    let mut history = vec![LiveRig::text(
        Role::User,
        r#"go [call-tool:read:{"path":"fixture"}]"#,
    )];
    let first = rig.send("run-tool", &history).await.unwrap();
    let call = first
        .message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("the model asked for the tool");
    history.push(first.message.clone());
    history.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: call,
            content: vec![providers::ToolResultContent::Text {
                text: value.clone(),
            }],
            is_error: false,
        }],
    });
    rig.send("run-tool", &history).await.unwrap();
    let started = Started::Session("run-tool", running_trees(&rig));
    let seen = look(&rig, started, "", std::slice::from_ref(&value)).await;
    assert!(
        seen.holds(&value).contains(&"requests"),
        "the ToolResult is what the model was given"
    );
}
