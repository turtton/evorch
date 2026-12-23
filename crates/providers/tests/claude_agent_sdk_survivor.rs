//! The survivor test of the pinned CLI on macOS (ADR 0053 D4, owner decision 2). macOS confirms
//! that a launch's tree is gone by its process group: a descendant that left the group is not
//! seen. This test stops each launch mode (normally, by a retirement in the middle of a turn, by
//! a cancelled start, by the death of its owner, and a sign-in) and checks against a process
//! table taken just before the launch that no process the launch started remains. A CLI version
//! that leaves its group fails here and needs a new decision.
//!
//! The processes of a launch are the ones that appeared after the baseline and run the bundle's
//! programs, the launcher or `sandbox-exec`. Ignored by default and run alone (one test at a
//! time) by the macOS CI job, with the darwin bundle in `EVORCH_CLAUDE_AGENT_SDK_BUNDLE`.

#![cfg(target_os = "macos")]

#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/profile.rs"]
mod profile;

use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, Read as _, Write as _},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use mock::Mock;
use providers::provider::claude_agent_sdk::{
    BridgeBundle, BridgeConfig, BridgeFrame, BridgeSession, CatalogTool, HostProc,
    LoopbackUpstream, ProcSource, SignInAttempt, SignInConfig,
};
use sandbox::SpawnLedger;
use serde_json::json;

const WAIT: Duration = Duration::from_secs(60);
const OWNER_FIXTURE: &str = "EVORCH_TEST_SDK_SURVIVOR_OWNER";

fn bundle_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE").expect(
        "EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the darwin bundle; these tests never skip",
    ))
}

fn bundle() -> BridgeBundle {
    BridgeBundle::open(&bundle_dir()).expect("bundle")
}

/// Every process now, by PID and start time (a PID alone can be reused).
fn table() -> BTreeSet<(u32, u64)> {
    HostProc
        .pids()
        .unwrap()
        .into_iter()
        .filter_map(|pid| Some((pid, HostProc.stat(pid).ok()??.start)))
        .collect()
}

fn command_of(pid: u32) -> String {
    let out = std::process::Command::new("ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// The processes that appeared after `baseline` and belong to a launch: they run a program of
/// the bundle, the launcher or `sandbox-exec`.
fn launched_since(baseline: &BTreeSet<(u32, u64)>) -> Vec<(u32, String)> {
    let bundle = bundle_dir().to_string_lossy().into_owned();
    table()
        .difference(baseline)
        .map(|(pid, _)| (*pid, command_of(*pid)))
        .filter(|(_, command)| {
            command.contains(&bundle)
                || command.contains("/launcher-")
                || command.starts_with("/usr/bin/sandbox-exec")
        })
        .collect()
}

/// Waits until no process of the launch is left, then fails if one still is.
async fn assert_nothing_left(baseline: &BTreeSet<(u32, u64)>, mode: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let left = launched_since(baseline);
        if left.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{mode}: processes of the launch are still running: {left:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn catalog() -> Vec<CatalogTool> {
    vec![CatalogTool {
        name: "read_file".to_owned(),
        description: "Host tool read_file.".to_owned(),
        input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
    }]
}

struct Launch {
    _mock: Mock,
    config: BridgeConfig,
    _dir: tempfile::TempDir,
}

async fn launch() -> Launch {
    let mock = Mock::start().await;
    let dir = tempfile::Builder::new()
        .prefix("sdk")
        .tempdir_in(mock::SHORT_TMP)
        .unwrap();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let config = BridgeConfig::offline(
        bundle(),
        dir.path().join("session"),
        "claude-sonnet-4-6".to_owned(),
        "Offline test.".to_owned(),
        catalog(),
        SpawnLedger::new(),
        LoopbackUpstream::new(mock.addr, ca).unwrap(),
    );
    Launch {
        _mock: mock,
        config,
        _dir: dir,
    }
}

async fn turn(session: &mut BridgeSession, id: &str) {
    session.send_turn(id, "hello").await.unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            if matches!(
                session.next_frame().await.unwrap(),
                BridgeFrame::TurnResult { .. }
            ) {
                return;
            }
        }
    })
    .await
    .expect("the turn ended");
}

// Given: a process table taken before the launch
// When: a session runs a turn and is shut down
// Then: no process the launch started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_session_shut_down_leaves_no_process() {
    let baseline = table();
    let launch = launch().await;
    let mut session = BridgeSession::start(launch.config.clone()).await.unwrap();
    turn(&mut session, "t1").await;
    session.shutdown().await.unwrap();
    assert_nothing_left(&baseline, "shutdown").await;
}

// Given: a process table taken before the launch
// When: a session is retired while its turn is still running (the cancellation of a run)
// Then: no process the launch started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_session_retired_in_its_turn_leaves_no_process() {
    let baseline = table();
    let launch = launch().await;
    let mut session = BridgeSession::start(launch.config.clone()).await.unwrap();
    session.send_turn("t1", "hello").await.unwrap();
    session.retire().await.unwrap();
    drop(session);
    assert_nothing_left(&baseline, "retirement").await;
}

// Given: a process table taken before the launch
// When: the start is dropped while the bridge is starting (a cancelled launch)
// Then: no process the launch started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_start_leaves_no_process() {
    let baseline = table();
    let launch = launch().await;
    let mut start = Box::pin(BridgeSession::start(launch.config.clone()));
    let deadline = Instant::now() + WAIT;
    let started = loop {
        tokio::select! {
            started = &mut start => break Some(started),
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        if launched_since(&baseline)
            .iter()
            .any(|(_, command)| command.contains("node"))
        {
            break None;
        }
        assert!(Instant::now() < deadline, "the bridge never started");
    };
    assert!(
        started.is_none(),
        "the start ended before it could be cancelled"
    );
    drop(start);
    assert_nothing_left(&baseline, "cancelled start").await;
}

/// The owner that `a_killed_owner_leaves_no_process` starts and kills: it starts a session, runs a
/// turn, reports, and blocks until it is killed. Started any other way it does nothing.
#[ignore = "the owner process of a_killed_owner_leaves_no_process; idle on its own"]
#[tokio::test(flavor = "multi_thread")]
async fn survivor_owner_process() {
    if std::env::var_os(OWNER_FIXTURE).is_none() {
        return;
    }
    let launch = launch().await;
    let mut session = BridgeSession::start(launch.config.clone()).await.unwrap();
    turn(&mut session, "t1").await;
    println!("ready");
    std::io::stdout().flush().unwrap();
    let _ = std::io::stdin().read(&mut [0]);
    drop(session);
}

// Given: a process table taken before an owner process starts a session and runs a turn
// When: the owner is killed with SIGKILL, so it runs no cleanup
// Then: the launcher sees its control channel end, and no process the launch started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_owner_leaves_no_process() {
    let baseline = table();
    let mut owner = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "survivor_owner_process",
            "--ignored",
            "--nocapture",
        ])
        .env(OWNER_FIXTURE, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = owner.stdout.take().unwrap();
    let ready = tokio::task::spawn_blocking(move || {
        BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .any(|line| line == "ready")
    });
    assert!(
        tokio::time::timeout(WAIT, ready).await.unwrap().unwrap(),
        "the owner never reported its session"
    );
    assert!(
        !launched_since(&baseline).is_empty(),
        "the control: the owner's launch is seen"
    );
    owner.kill().unwrap();
    owner.wait().unwrap();
    assert_nothing_left(&baseline, "owner death").await;
}

// Given: a process table taken before a sign-in begins
// When: the sign-in's login shows its page and the attempt is released
// Then: no process the launch started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_released_sign_in_leaves_no_process() {
    let baseline = table();
    let mock = Mock::start().await;
    let root = tempfile::Builder::new()
        .prefix("sg")
        .tempdir_in(mock::SHORT_TMP)
        .unwrap();
    let ca = root.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    mock.enable_oauth("not-issued-yet", "not-issued-yet");
    let config = SignInConfig::new(bundle(), root.path().join("p"), SpawnLedger::new())
        .redirected_to(LoopbackUpstream::new(mock.addr, ca).unwrap());
    let attempt = SignInAttempt::begin(config).await.unwrap();
    assert!(attempt.url().starts_with("https://"));
    assert!(
        !launched_since(&baseline).is_empty(),
        "the control: the login's launch is seen"
    );
    attempt.release().await.unwrap();
    assert_nothing_left(&baseline, "sign-in").await;
    assert!(Path::new(root.path()).exists());
}
