#![cfg(target_os = "linux")]
//! The record of a run's last SDK launch and the judgement built on it: what each launch of a
//! run (a started one, a failed one, a cancelled one, a refused one) leaves in `launch.json`, and
//! when `confirm_stopped` calls the old session stopped. The SDK client runs against the pinned
//! (MCP-observing) bundle in the product sandbox and the offline loopback mock; nothing leaves
//! the machine.
//!
//! No test here waits on a clock: each one waits for an event (a hold that a launch reaches, a
//! retirement, a response).
mod claude_agent_sdk_support;

use std::sync::Arc;

use claude_agent_sdk_support::mock::Mock;
use claude_agent_sdk_support::observed_bundle_dir;
use claude_agent_sdk_support::proc_tree;
use providers::{
    ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient, Role,
    provider::claude_agent_sdk::{
        ClaudeAgentSdkClient, OFFLINE_ACCOUNT_ID, RecordFault, SdkLaunch, SdkSettings, StopCause,
        confirm_stopped, fail_the_spawn_for_tests, fail_tree_capture_for_tests, finish_run,
        forget_run, hold_launch_records_for_tests, hold_spawns_for_tests, install_host_services,
        live_sessions, release_run, run_copy_dir, script_launch_record_faults_for_tests,
        take_launch_failure, wait_retired,
    },
};
use sandbox::SpawnLedger;
use serde_json::Value;

const MODEL: &str = "claude-sonnet-4-6";

struct Rig {
    mock: Mock,
    client: Arc<ClaudeAgentSdkClient>,
    ledger: SpawnLedger,
    auth: ProviderAuth,
    base: std::path::PathBuf,
    _dir: test_socket_dir::SplitDir,
}

impl Rig {
    async fn new() -> Self {
        let mock = Mock::start().await;
        let dir = test_socket_dir::SplitDir::new();
        let ca = dir.sockets().join("mock-ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        let base = dir.sockets().join("sdk");
        install_host_services(ledger.clone(), &base).unwrap();
        let client = Arc::new(ClaudeAgentSdkClient::new(
            SdkSettings {
                profile: "claude".into(),
                account_id: OFFLINE_ACCOUNT_ID.into(),
                models: vec![MODEL.into()],
                bundle_dir: observed_bundle_dir(),
                launch: SdkLaunch::Offline {
                    addr: mock.addr,
                    ca,
                },
            },
            None,
        ));
        Self {
            mock,
            client,
            ledger,
            auth: ProviderAuth::new(OFFLINE_ACCOUNT_ID),
            base,
            _dir: dir,
        }
    }

    fn request(run: &str, history: &[Message]) -> ChatRequest {
        let mut messages = vec![Message {
            role: Role::System,
            content: vec![ContentBlock::Text {
                text: "instructions".into(),
            }],
        }];
        messages.extend_from_slice(history);
        ChatRequest {
            sdk_boundary: None,
            responses_replay: None,
            model: MODEL.into(),
            messages,
            tools: vec![providers::ToolSpec {
                name: "read".into(),
                description: "A host tool of the stop-evidence test".into(),
                description_overridden: false,
                codex_nullable_closed_v1: false,
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"],
                }),
            }],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            service_tier: None,
            access_program: None,
            output_schema: None,
            tool_choice: None,
            observation: Some(ObservationContext {
                run_id: run.into(),
                ..Default::default()
            }),
        }
    }

    /// The conversation after the user says `text`: the request to send.
    fn ask(run: &str, history: &mut Vec<Message>, text: &str) -> ChatRequest {
        history.push(Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        });
        Self::request(run, history)
    }

    /// Sends a request and, on success, adds the answer to the conversation.
    async fn say(&self, run: &str, history: &mut Vec<Message>, text: &str) -> Message {
        let request = Self::ask(run, history, text);
        let answered = self.client.send(&self.auth, &request).await.unwrap();
        history.push(answered.message.clone());
        answered.message
    }

    /// The first request of a run, its end as a finished run and the retirement of its session:
    /// the next request resumes the run's copy in a new launch.
    async fn first_then_finished(&self, run: &str) -> Vec<Message> {
        let mut history = Vec::new();
        self.say(run, &mut history, "hello").await;
        finish_run(run);
        wait_retired().await;
        history
    }

    /// A core that started again over the same base: a new ledger, nothing held in memory.
    fn restart(&self) {
        install_host_services(SpawnLedger::new(), &self.base).unwrap();
    }
}

fn launch_file(run: &str) -> std::path::PathBuf {
    run_copy_dir(run).unwrap().join("launch.json")
}

fn launch_bytes(run: &str) -> Option<Vec<u8>> {
    std::fs::read(launch_file(run)).ok()
}

fn launch_json(run: &str) -> Value {
    serde_json::from_slice(&launch_bytes(run).expect("a launch record")).unwrap()
}

fn binding_bytes(run: &str) -> Vec<u8> {
    std::fs::read(run_copy_dir(run).unwrap().join("binding.json")).unwrap()
}

fn judged(run: &str) -> Result<(), StopCause> {
    confirm_stopped(run)
        .map(|_| ())
        .map_err(|refusal| refusal.cause())
}

fn launch_id(run: &str) -> String {
    launch_json(run)["launch"].as_str().unwrap().to_owned()
}

// Given: a run served by one session
// When: its first request is answered, and then it is finished, and another run ended as a
//       terminal run
// Then: the record names the session's tree as `recorded` and the session is `still_running`;
//       once the finished run's session is retired it is evidence (the copy and the record are
//       kept); a run that ended with nothing to keep leaves its launch record alone, which is the
//       evidence of its last tree's stop that a continuation of the finished run reads
#[tokio::test(flavor = "multi_thread")]
async fn a_started_session_is_recorded_and_its_retirement_is_evidence() {
    const RUN: &str = "stop-evidence-1a";
    const ENDED: &str = "stop-evidence-1b";
    let rig = Rig::new().await;
    let mut history = Vec::new();
    rig.say(RUN, &mut history, "hello").await;
    assert_eq!(launch_json(RUN)["state"], "recorded");
    assert_eq!(judged(RUN), Err(StopCause::StillRunning));
    finish_run(RUN);
    wait_retired().await;
    assert!(judged(RUN).is_ok(), "{:?}", judged(RUN));
    assert_eq!(
        launch_json(RUN)["state"],
        "recorded",
        "judging changes nothing"
    );

    let mut other = Vec::new();
    rig.say(ENDED, &mut other, "hello").await;
    let ended_dir = run_copy_dir(ENDED).unwrap();
    release_run(ENDED);
    wait_retired().await;
    assert_eq!(
        std::fs::read_dir(&ended_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>(),
        ["launch.json"],
        "nothing of the run is kept but its launch record"
    );
    assert!(judged(ENDED).is_ok(), "{:?}", judged(ENDED));
    forget_run(ENDED);
    forget_run(RUN);
    wait_retired().await;
}

// Given: a run whose session was retired, and a launch that is held just before its final
//        record
// When: the launch is abandoned there, and then the core starts again over the same state
// Then: the record says `launching` all along and is never evidence; the next request of the run
//       starts a session and the record says `recorded` again
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_that_never_recorded_its_tree_is_never_evidence() {
    const RUN: &str = "stop-evidence-2";
    let rig = Rig::new().await;
    let mut history = rig.first_then_finished(RUN).await;
    let first = launch_id(RUN);
    let hold = hold_launch_records_for_tests(true).unwrap();
    let request = Rig::ask(RUN, &mut history, "and again");
    let in_flight = {
        let (client, auth) = (rig.client.clone(), rig.auth.clone());
        tokio::spawn(async move { client.send(&auth, &request).await })
    };
    hold.reached().await;
    let held = launch_json(RUN);
    assert_eq!(held["state"], "launching");
    assert_ne!(held["launch"].as_str().unwrap(), first, "this launch's own");
    assert_eq!(judged(RUN), Err(StopCause::LaunchUnconfirmed));

    in_flight.abort();
    let _ = in_flight.await;
    hold_launch_records_for_tests(false);
    wait_retired().await;
    assert_eq!(launch_json(RUN), held, "nothing was rolled back");
    assert_eq!(judged(RUN), Err(StopCause::LaunchUnconfirmed));
    rig.restart();
    assert_eq!(judged(RUN), Err(StopCause::LaunchUnconfirmed));

    let request = Rig::request(RUN, &history);
    rig.client.send(&rig.auth, &request).await.unwrap();
    assert_eq!(launch_json(RUN)["state"], "recorded");
    assert_ne!(launch_id(RUN), first);
    forget_run(RUN);
    wait_retired().await;
}

// Given: a run whose session was retired, and a launch that is held where its child is about to
//        be spawned
// When: the request is cancelled there
// Then: the marker is already on the disk (before the spawn), the cancellation leaves it, and it
//       is not evidence
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_cancelled_before_its_spawn_leaves_its_marker() {
    const RUN: &str = "stop-evidence-3";
    let rig = Rig::new().await;
    let mut history = rig.first_then_finished(RUN).await;
    let hold = hold_spawns_for_tests(true).unwrap();
    let request = Rig::ask(RUN, &mut history, "and again");
    let in_flight = {
        let (client, auth) = (rig.client.clone(), rig.auth.clone());
        tokio::spawn(async move { client.send(&auth, &request).await })
    };
    hold.reached().await;
    assert_eq!(launch_json(RUN)["state"], "launching");
    in_flight.abort();
    let _ = in_flight.await;
    hold_spawns_for_tests(false);
    wait_retired().await;
    assert_eq!(launch_json(RUN)["state"], "launching");
    assert_eq!(judged(RUN), Err(StopCause::LaunchUnconfirmed));
    forget_run(RUN);
    wait_retired().await;
}

// Given: a run whose session was retired, and a launch whose spawn fails after it was tried
// When: the next request is made
// Then: it fails, the record says `launching` (nothing is guessed about the child), the session
//       record is byte for byte what it was, and the launch noted that a spawn was attempted
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_spawn_leaves_the_marker_and_the_session_record_alone() {
    const RUN: &str = "stop-evidence-4";
    let rig = Rig::new().await;
    let mut history = rig.first_then_finished(RUN).await;
    let binding_before = binding_bytes(RUN);
    fail_the_spawn_for_tests(true);
    let request = Rig::ask(RUN, &mut history, "and again");
    let failed = rig.client.send(&rig.auth, &request).await;
    fail_the_spawn_for_tests(false);
    assert!(failed.is_err());
    assert!(take_launch_failure(RUN).is_some_and(|note| note.spawn_attempted));
    assert_eq!(launch_json(RUN)["state"], "launching");
    assert_eq!(judged(RUN), Err(StopCause::LaunchUnconfirmed));
    assert_eq!(binding_bytes(RUN), binding_before);
    forget_run(RUN);
    wait_retired().await;
}

// Given: a run whose session was retired, and a launch whose marker can be neither written nor
//        removed
// When: the next request is made
// Then: it is refused before anything is spawned (no child, no request to the model), and the
//       launch record and the session record are byte for byte what they were
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_whose_marker_can_be_neither_written_nor_removed_spawns_nothing() {
    const RUN: &str = "stop-evidence-5";
    let rig = Rig::new().await;
    let mut history = rig.first_then_finished(RUN).await;
    let (launch_before, binding_before) = (launch_bytes(RUN), binding_bytes(RUN));
    let (spawned, requests) = (
        rig.ledger.child_stats().registered,
        rig.mock.requests().len(),
    );
    script_launch_record_faults_for_tests(RUN, vec![RecordFault::Io, RecordFault::Io]);
    let request = Rig::ask(RUN, &mut history, "and again");
    let refused = rig
        .client
        .send(&rig.auth, &request)
        .await
        .expect_err("a launch with no record is refused");
    assert!(
        refused.to_string().contains("Nothing was started"),
        "{refused}"
    );
    assert_eq!(
        rig.ledger.child_stats().registered,
        spawned,
        "nothing spawned"
    );
    assert_eq!(
        rig.mock.requests().len(),
        requests,
        "nothing reached the model"
    );
    assert_eq!(launch_bytes(RUN), launch_before);
    assert_eq!(binding_bytes(RUN), binding_before);
    assert_eq!(live_sessions(), 0);
    forget_run(RUN);
    wait_retired().await;
}

// Given: a run whose session was retired
// When: the next launch's marker cannot be written (the file is removed instead) and its final
//       record fails too; and, in another run, only the marker fails
// Then: the first is served and leaves no record (never evidence); the second is served and its
//       final record is written whole
#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_fails_to_write_is_removed_or_written_by_the_final_record() {
    const NO_RECORD: &str = "stop-evidence-6a";
    const MARKER_ONLY: &str = "stop-evidence-6b";
    let rig = Rig::new().await;
    for (run, faults, state) in [
        (
            NO_RECORD,
            vec![RecordFault::Io, RecordFault::None, RecordFault::Io],
            None,
        ),
        (MARKER_ONLY, vec![RecordFault::Io], Some("recorded")),
    ] {
        let mut history = rig.first_then_finished(run).await;
        let before = launch_id(run);
        script_launch_record_faults_for_tests(run, faults);
        let request = Rig::ask(run, &mut history, "and again");
        rig.client.send(&rig.auth, &request).await.unwrap();
        match state {
            None => {
                assert_eq!(launch_bytes(run), None, "{run}: no record is kept");
                assert_eq!(judged(run), Err(StopCause::NotRecorded), "{run}");
            }
            Some(state) => {
                assert_eq!(launch_json(run)["state"], state, "{run}");
                assert_ne!(launch_id(run), before, "{run}: this launch's own record");
            }
        }
        forget_run(run);
        wait_retired().await;
    }
}

// Given: a run whose session was retired, and a launch that could not take its tree whole
// When: it is served, and then the run is finished and served again
// Then: the first launch's record is `capture_failed` (never evidence, even once the session is
//       gone), and the next launch that takes its tree writes `recorded` again
#[tokio::test(flavor = "multi_thread")]
async fn a_tree_that_could_not_be_taken_is_not_evidence_until_a_launch_takes_it() {
    const RUN: &str = "stop-evidence-7";
    let rig = Rig::new().await;
    let mut history = rig.first_then_finished(RUN).await;
    fail_tree_capture_for_tests(RUN);
    rig.say(RUN, &mut history, "and again").await;
    assert_eq!(launch_json(RUN)["state"], "capture_failed");
    finish_run(RUN);
    wait_retired().await;
    assert_eq!(judged(RUN), Err(StopCause::CaptureFailed));
    rig.say(RUN, &mut history, "and once more").await;
    assert_eq!(launch_json(RUN)["state"], "recorded");
    finish_run(RUN);
    wait_retired().await;
    assert!(judged(RUN).is_ok());
    forget_run(RUN);
    wait_retired().await;
}

async fn stop_held_launch(ledger: &SpawnLedger) {
    use rustix::process::{Pid, PidfdFlags, pidfd_open};

    let own = std::process::id();
    let mut tree = proc_tree::process_tree(own).unwrap();
    tree.retain(|p| p.pid != own);
    assert!(!tree.is_empty());
    assert!(ledger.stop_all_children() > 0);
    for process in &tree {
        let pid = Pid::from_raw(process.pid.try_into().unwrap()).unwrap();
        let fd = match pidfd_open(pid, PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::SRCH) => continue,
            Err(error) => panic!("cannot observe {}: {error}", process.label()),
        };
        // The original process may have exited and its PID been reused before pidfd_open.
        if !proc_tree::still_running(std::slice::from_ref(process))
            .unwrap()
            .is_empty()
        {
            let fd = tokio::io::unix::AsyncFd::new(fd).unwrap();
            let _exit = fd.readable().await.unwrap();
        }
    }
    assert!(proc_tree::still_running(&tree).unwrap().is_empty());
}

// Given: launch A held before its final record with its processes stopped, the run ended
//        in between, and launch B of the same run held just before spawn
// When: A is let go and finishes
// Then: A's final record does not replace B's marker (`launching` with B's ID, byte for byte),
//       and it stays so when B is abandoned: an earlier launch never replaces a later marker
#[tokio::test(flavor = "multi_thread")]
async fn an_earlier_launch_that_finishes_after_a_later_one_marked_leaves_the_later_marker() {
    const RUN: &str = "stop-evidence-10";
    let rig = Rig::new().await;
    let mut history_a = Vec::new();
    let record_hold = hold_launch_records_for_tests(true).unwrap();
    let request_a = Rig::ask(RUN, &mut history_a, "from A");
    let mut a = rig.client.send(&rig.auth, &request_a);
    tokio::select! {
        () = record_hold.reached() => {}
        result = &mut a => panic!("A ended before the record hold: {result:?}"),
    }
    let a_marker = launch_json(RUN);
    assert_eq!(a_marker["state"], "launching");
    // A already captured its tree. Keep its final write pending, but stop the SDK writers
    // before B removes the same run directory. Retirement cannot start while A owns the
    // session, so observe process exit directly rather than waiting for a reap.
    stop_held_launch(&rig.ledger).await;
    release_run(RUN);

    let spawn_hold = hold_spawns_for_tests(true).unwrap();
    let mut history_b = Vec::new();
    let request_b = Rig::ask(RUN, &mut history_b, "from B");
    let mut b = rig.client.send(&rig.auth, &request_b);
    tokio::select! {
        () = spawn_hold.reached() => {}
        result = &mut b => panic!("B ended before the spawn hold: {result:?}"),
    }
    let b_marker = launch_bytes(RUN).expect("B's marker");
    let b_json: Value = serde_json::from_slice(&b_marker).unwrap();
    assert_eq!(b_json["state"], "launching");
    assert_ne!(b_json["launch"], a_marker["launch"], "B's own ID");

    record_hold.release();
    tokio::select! {
        () = record_hold.finished() => {}
        result = &mut a => panic!("A ended before the final write: {result:?}"),
    }
    assert_eq!(launch_bytes(RUN).as_deref(), Some(b_marker.as_slice()));
    assert_eq!(judged(RUN), Err(StopCause::LaunchUnconfirmed));
    // B's fresh launch removed A's working directories. Cancel both at their holds:
    // A's final write is complete, and no inference on that session is needed.
    drop(b);
    assert_eq!(launch_bytes(RUN).as_deref(), Some(b_marker.as_slice()));
    drop(a);
    hold_spawns_for_tests(false);
    hold_launch_records_for_tests(false);
    forget_run(RUN);
    wait_retired().await;
}
