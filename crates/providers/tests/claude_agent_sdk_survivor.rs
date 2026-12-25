//! The survivor test of the pinned CLI on macOS (ADR 0053 D4, owner decision 2). macOS confirms
//! that a launch's tree is gone by its process group: a descendant that left the group is not
//! seen. This suite starts every launch mode the product has offline (the resident session, a
//! structured auxiliary request, the `WebSearch` session, the `/btw` fork, the sign-in's login and
//! its account check, and the re-proof after a rotated credential), stops each one, and checks
//! against a process table taken just before the launch that no process the launch started
//! remains. A CLI version that leaves its group fails here and needs a new decision.
//!
//! Each in-flight cancellation or retirement comes only once the CLI is known to run: the stand-in
//! service holds the CLI's first request of the stopped phase (a Messages request, or the profile
//! lookup of a start or a check), the test waits for that request to arrive and for the CLI's
//! process to be listed, and only then stops the launch. Answered calls, the login at its page and the killed owner have
//! the CLI's answer, page or completed turn and a listed CLI instead; a start dropped as soon as
//! Node runs is a case of its own, which does not establish whether the CLI exists yet.
//!
//! The processes of a launch are the ones that appeared after the baseline and run the bundle's
//! programs, the launcher or `sandbox-exec`. Ignored by default and run alone (one test at a
//! time) by the macOS CI job, with the darwin bundle in `EVORCH_CLAUDE_AGENT_SDK_BUNDLE`.

#![cfg(target_os = "macos")]

#[path = "claude_agent_sdk_bridge/live_rig.rs"]
mod live_rig;
#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/profile.rs"]
mod profile;

use std::{
    collections::BTreeSet,
    future::Future,
    io::{BufRead, BufReader, Read as _, Write as _},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use event_bus::RequestPurpose;
use live_rig::{LiveRig, RigSpec};
use mock::{Arrival, Mock, SearchScript};
use profile::{Profile, private};
use providers::{
    ChatRequest, HostedWebSearch, HostedWebSearchRequest, JsonSchema, Message, ProviderClient,
    Role, SideQuestion,
    provider::claude_agent_sdk::{
        BridgeBundle, BridgeConfig, BridgeFrame, BridgeSession, CatalogTool, HostProc,
        LoopbackUpstream, ProcSource, SignInAttempt, SignInConfig, release_run, wait_retired,
    },
};
use sandbox::SpawnLedger;
use serde_json::json;

const WAIT: Duration = Duration::from_secs(60);
const OWNER_FIXTURE: &str = "EVORCH_TEST_SDK_SURVIVOR_OWNER";
/// The pinned CLI inside the bundle, as its process lists it.
const CLI: &str = "/claude-agent-sdk-darwin-arm64/claude";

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

/// The positive control of a stop: the pinned CLI of the launch is listed as running.
fn assert_cli_running(baseline: &BTreeSet<(u32, u64)>, mode: &str) {
    let launched = launched_since(baseline);
    assert!(
        launched.iter().any(|(_, command)| command.contains(CLI)),
        "{mode}: the CLI of the launch runs before it is stopped: {launched:?}"
    );
}

/// Drives `operation` until `evidence` resolves and the launch's CLI is listed, then drops it
/// (the cancellation of its caller): the CLI is seen while the operation is still alive. Fails if
/// the operation ends first or the evidence does not come in time.
async fn cancel_once<T: std::fmt::Debug>(
    baseline: &BTreeSet<(u32, u64)>,
    operation: impl Future<Output = T>,
    evidence: impl Future<Output = ()>,
    mode: &str,
) {
    let seen = async {
        evidence.await;
        assert_cli_running(baseline, mode);
    };
    tokio::select! {
        ended = operation => panic!("{mode}: the operation ended before it was cancelled: {ended:?}"),
        reached = tokio::time::timeout(WAIT, seen) => {
            reached.unwrap_or_else(|_| panic!("{mode}: the CLI's request never arrived"));
        }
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
    mock: Mock,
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
        mock,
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

// ---- the resident session --------------------------------------------------------------------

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
    assert_cli_running(&baseline, "shutdown");
    session.shutdown().await.unwrap();
    assert_nothing_left(&baseline, "shutdown").await;
}

// Given: a process table taken before the launch, and a service that holds the first answer
// When: the turn's Messages request has arrived (the CLI is waiting for its answer), and the
//       session is retired (the cancellation of a run)
// Then: no process the launch started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_session_retired_while_its_cli_waits_for_an_answer_leaves_no_process() {
    let baseline = table();
    let launch = launch().await;
    launch.mock.hold_response(1);
    let mut session = BridgeSession::start(launch.config.clone()).await.unwrap();
    session.send_turn("t1", "hello").await.unwrap();
    tokio::time::timeout(WAIT, launch.mock.wait_requests(1))
        .await
        .expect("the turn's request arrived");
    assert_cli_running(&baseline, "retirement in a turn");
    session.retire().await.unwrap();
    drop(session);
    launch.mock.release();
    assert_nothing_left(&baseline, "retirement in a turn").await;
}

// Given: a process table taken before the launch
// When: the start is dropped as soon as a Node process of the launch is listed (an early
//       cancellation; whether the CLI exists yet is not established here)
// Then: no process the launch started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_start_cancelled_as_soon_as_node_runs_leaves_no_process() {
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
    assert_nothing_left(&baseline, "start cancelled under Node").await;
}

// Given: a process table taken before a live run's first send, and a service that holds the
//        profile lookup of the credential
// When: the lookup has arrived (the CLI of the start is running), and the send is dropped and
//       the run released (a run cancelled while its session starts)
// Then: no process the launch started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_start_cancelled_while_its_cli_starts_leaves_no_process() {
    let baseline = table();
    let rig = LiveRig::new().await;
    rig.mock.oauth_hold_profile();
    let first = [LiveRig::text(Role::User, "hello")];
    cancel_once(
        &baseline,
        rig.send("run-start", &first),
        rig.mock.wait_profile_received(1),
        "start under the CLI",
    )
    .await;
    release_run("run-start");
    wait_retired().await;
    rig.mock.oauth_release_profile();
    assert_nothing_left(&baseline, "start under the CLI").await;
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
    assert_cli_running(&baseline, "owner death");
    owner.kill().unwrap();
    owner.wait().unwrap();
    assert_nothing_left(&baseline, "owner death").await;
}

// ---- auxiliary sessions ----------------------------------------------------------------------

fn verdict_schema() -> JsonSchema {
    JsonSchema {
        name: "verdict".into(),
        schema: json!({
            "type": "object",
            "properties": {"verdict": {"type": "string"}},
            "required": ["verdict"],
            "additionalProperties": false
        }),
    }
}

fn review_request() -> ChatRequest {
    let mut request = LiveRig::request("run-review", &[LiveRig::text(Role::User, "review this")]);
    request.tools.clear();
    request.output_schema = Some(verdict_schema());
    if let Some(observation) = request.observation.as_mut() {
        observation.purpose = RequestPurpose::EscalationReview;
    }
    request
}

fn search_request() -> HostedWebSearchRequest {
    HostedWebSearchRequest {
        model: live_rig::MODEL.into(),
        query: "rust async".into(),
        max_results: None,
        reasoning_effort: None,
        observation: Some(providers::ObservationContext {
            run_id: "run-search".into(),
            purpose: RequestPurpose::Agent,
            ..Default::default()
        }),
        usage_sink: None,
    }
}

fn search_script() -> SearchScript {
    SearchScript::new(
        "rust async",
        vec![("Async book".into(), "https://example.test/a".into())],
        "Found the Async book.",
    )
}

/// The ordinal the next Messages request will have.
fn next_request(mock: &Mock) -> usize {
    mock.requests().len() + 1
}

// Given: a process table taken before each phase, and a stand-in that answers the structured tool
// When: an escalation review runs to its answer; then another is dropped while the service holds
//       its Messages request (the CLI waits for the answer)
// Then: after each, no process the auxiliary launch started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_structured_auxiliary_request_leaves_no_process() {
    let rig = LiveRig::with(RigSpec {
        offline: true,
        ..Default::default()
    })
    .await;
    rig.mock.structured_answer(json!({"verdict": "approve"}));

    let baseline = table();
    rig.client
        .send(&rig.auth, &review_request())
        .await
        .expect("the review is answered");
    assert_nothing_left(&baseline, "structured auxiliary, answered").await;

    let baseline = table();
    let held = next_request(&rig.mock);
    rig.mock.hold_response(held);
    let request = review_request();
    cancel_once(
        &baseline,
        rig.client.send(&rig.auth, &request),
        rig.mock.wait_requests(held),
        "structured auxiliary, cancelled",
    )
    .await;
    rig.mock.release();
    assert_nothing_left(&baseline, "structured auxiliary, cancelled").await;
}

// Given: a process table taken before each phase, and a stand-in that scripts the CLI's search
// When: a web search runs to its answer; then another is dropped while the service holds the
//       first Messages request of its session
// Then: after each, no process the search session started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_web_search_leaves_no_process() {
    let rig = LiveRig::with(RigSpec {
        offline: true,
        ..Default::default()
    })
    .await;

    rig.mock.web_search(search_script());
    let baseline = table();
    rig.client
        .search(&rig.auth, &search_request())
        .await
        .expect("the search is answered");
    assert_nothing_left(&baseline, "web search, answered").await;

    rig.mock.web_search(search_script());
    let baseline = table();
    let held = next_request(&rig.mock);
    rig.mock.hold_response(held);
    let request = search_request();
    cancel_once(
        &baseline,
        rig.client.search(&rig.auth, &request),
        rig.mock.wait_requests(held),
        "web search, cancelled",
    )
    .await;
    rig.mock.release();
    assert_nothing_left(&baseline, "web search, cancelled").await;
}

fn side_question(history: &[Message]) -> ChatRequest {
    let mut conversation = history.to_vec();
    conversation.push(LiveRig::text(Role::User, "what did you say?"));
    let mut request = LiveRig::request("run-btw", &conversation);
    if let Some(observation) = request.observation.as_mut() {
        observation.purpose = RequestPurpose::Btw;
    }
    request
}

// Given: a run whose session answered its first turn, and a process table taken with that session
// When: a side question is answered by a fork of the session; then another is dropped while the
//       service holds the fork's Messages request; then the run is released
// Then: after each fork no process beyond the run's session is left, and after the release none
//       of either
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_btw_fork_leaves_no_process() {
    let before_run = table();
    let rig = LiveRig::with(RigSpec {
        offline: true,
        ..Default::default()
    })
    .await;
    let mut history = vec![LiveRig::text(Role::User, "hello")];
    let answer = rig.send("run-btw", &history).await.expect("the first turn");
    history.push(answer.message);
    let settled = SideQuestion { settled: true };

    let baseline = table();
    rig.client
        .answer_side_question(&rig.auth, &side_question(&history), settled)
        .await
        .expect("the side question is answered");
    assert_nothing_left(&baseline, "/btw fork, answered").await;

    let baseline = table();
    let held = next_request(&rig.mock);
    rig.mock.hold_response(held);
    let request = side_question(&history);
    cancel_once(
        &baseline,
        rig.client
            .answer_side_question(&rig.auth, &request, settled),
        rig.mock.wait_requests(held),
        "/btw fork, cancelled",
    )
    .await;
    rig.mock.release();
    assert_nothing_left(&baseline, "/btw fork, cancelled").await;

    release_run("run-btw");
    wait_retired().await;
    assert_nothing_left(&before_run, "/btw run released").await;
}

// ---- the re-proof of a rotated credential ----------------------------------------------------

/// What another run of the profile does: the service issues a new pair and the official CLI
/// writes it back by replacing the file, after the clock moved past the old file's stamp.
fn rotate_like_another_run(rig: &LiveRig) {
    use std::os::unix::fs::MetadataExt;
    let (access, refresh) = rig.mock.oauth_rotate_externally(true);
    let store = &rig.profile.dir;
    let stamp = |meta: &std::fs::Metadata| {
        (meta.ctime(), meta.ctime_nsec()).max((meta.mtime(), meta.mtime_nsec()))
    };
    let last = stamp(&std::fs::metadata(store.join(".credentials.json")).unwrap());
    let probe = store.parent().unwrap().join("clock-probe");
    while {
        std::fs::write(&probe, b"tick").unwrap();
        stamp(&std::fs::metadata(&probe).unwrap()) <= last
    } {
        std::thread::yield_now();
    }
    let next = Profile {
        access,
        refresh,
        ..rig.profile.clone()
    };
    next.write_credentials("max", false);
    let bytes = std::fs::read(store.join(".credentials.json")).unwrap();
    let temporary = store.join(format!(".credentials.json.tmp.{}", std::process::id()));
    std::fs::write(&temporary, bytes).unwrap();
    private(&temporary, 0o600);
    std::fs::rename(&temporary, store.join(".credentials.json")).unwrap();
}

fn profile_lookups(mock: &Mock) -> u64 {
    mock.arrivals()
        .iter()
        .filter(|(arrival, _)| *arrival == Arrival::Profile)
        .count() as u64
}

// Given: a live run whose session answered its first turn, and a process table taken with it
// When: the credential is rotated by another run and the next turn is sent (the host proves the
//       new credential again before the turn is written); then it is rotated once more and the
//       turn after is dropped while the service holds the re-proof's profile lookup; then the run
//       is released
// Then: after the re-proof no process beyond the run's session is left, and after the release
//       none of either
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_re_proof_leaves_no_process() {
    let before_run = table();
    let rig = LiveRig::new().await;
    let mut history = vec![LiveRig::text(Role::User, "hello")];
    let answer = rig
        .send("run-rotate", &history)
        .await
        .expect("the first turn");
    history.push(answer.message);

    let baseline = table();
    let lookups = profile_lookups(&rig.mock);
    rotate_like_another_run(&rig);
    history.push(LiveRig::text(Role::User, "hello again"));
    let answer = rig
        .send("run-rotate", &history)
        .await
        .expect("the turn after the re-proof");
    history.push(answer.message);
    assert!(
        profile_lookups(&rig.mock) > lookups,
        "the control: the rotated credential was shown to the service again"
    );
    assert_nothing_left(&baseline, "re-proof, answered").await;

    let lookups = profile_lookups(&rig.mock);
    rotate_like_another_run(&rig);
    rig.mock.oauth_hold_profile();
    history.push(LiveRig::text(Role::User, "and once more"));
    cancel_once(
        &baseline,
        rig.send("run-rotate", &history),
        rig.mock.wait_profile_received(lookups + 1),
        "re-proof, cancelled",
    )
    .await;
    release_run("run-rotate");
    wait_retired().await;
    rig.mock.oauth_release_profile();
    assert_nothing_left(&before_run, "re-proof, cancelled and released").await;
}

// ---- the sign-in -----------------------------------------------------------------------------

struct SignIn {
    mock: Mock,
    config: SignInConfig,
    code: String,
    root: tempfile::TempDir,
}

/// A stand-in that grants a code the tokens of a synthetic profile, and serves its account.
async fn sign_in() -> SignIn {
    let mock = Mock::start().await;
    let root = tempfile::Builder::new()
        .prefix("sg")
        .tempdir_in(mock::SHORT_TMP)
        .unwrap();
    let profile = Profile::create(root.path(), "max", false);
    let ca = root.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let code = profile::unique("synthetic-code");
    mock.enable_oauth("not-issued-yet", "not-issued-yet");
    mock.grant_code(&code, &profile.access, &profile.refresh);
    mock.oauth_profile(profile.service_profile(json!(false)));
    let config = SignInConfig::new(bundle(), root.path().join("p"), SpawnLedger::new())
        .redirected_to(LoopbackUpstream::new(mock.addr, ca).unwrap());
    SignIn {
        mock,
        config,
        code,
        root,
    }
}

fn pasted(sign_in: &SignIn, attempt: &SignInAttempt) -> String {
    let state = attempt
        .url()
        .split(['?', '&'])
        .find_map(|pair| pair.strip_prefix("state="))
        // The pinned CLI's opaque page has no state, as in claude_agent_sdk_sign_in.
        .unwrap_or("stand-in-state-of-an-opaque-page");
    format!("{}#{state}", sign_in.code)
}

// Given: a process table taken before a sign-in begins
// When: the sign-in's login shows its page and the attempt is released
// Then: no process the launch started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_released_sign_in_leaves_no_process() {
    let baseline = table();
    let sign_in = sign_in().await;
    let attempt = SignInAttempt::begin(sign_in.config.clone()).await.unwrap();
    assert!(attempt.url().starts_with("https://"));
    assert_cli_running(&baseline, "sign-in");
    attempt.release().await.unwrap();
    assert_nothing_left(&baseline, "sign-in").await;
    assert!(Path::new(sign_in.root.path()).exists());
}

// Given: a process table taken before a sign-in begins
// When: the code is exchanged and the account check runs to its answer; then, on a second
//       sign-in, the check is dropped while the service holds its profile lookup
// Then: after each, no process the login or the check started is left
#[ignore = "runs the darwin bundle under sandbox-exec, alone; the macOS CI job runs it"]
#[tokio::test(flavor = "multi_thread")]
async fn a_post_login_account_check_leaves_no_process() {
    let baseline = table();
    let sign_in = sign_in().await;
    let mut attempt = SignInAttempt::begin(sign_in.config.clone()).await.unwrap();
    let input = pasted(&sign_in, &attempt);
    attempt.exchange(&input).await.unwrap();
    let checked = attempt.check().await.expect("the account check");
    assert!(
        !checked.models.is_empty(),
        "the control: the check's CLI answered"
    );
    attempt.release().await.unwrap();
    assert_nothing_left(&baseline, "account check, answered").await;

    let baseline = table();
    let mut attempt = SignInAttempt::begin(sign_in.config.clone()).await.unwrap();
    let input = pasted(&sign_in, &attempt);
    attempt.exchange(&input).await.unwrap();
    let lookups = profile_lookups(&sign_in.mock);
    sign_in.mock.oauth_hold_profile();
    cancel_once(
        &baseline,
        attempt.check(),
        sign_in.mock.wait_profile_received(lookups + 1),
        "account check, cancelled",
    )
    .await;
    attempt.release().await.unwrap();
    sign_in.mock.oauth_release_profile();
    assert_nothing_left(&baseline, "account check, cancelled").await;
}
