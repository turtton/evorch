//! 1B-b2 S1-P: a candidate session is staged for a summary boundary: started on its own
//! SDK session ID and private directory, holding the run's slot, with nothing sent to it. The
//! run's own copy and binding stay as they are, whatever happens to the candidate.
//!
//! Runs the product client, sandbox and bridge for real against the loopback TLS stand-in
//! for the upstream (no real account, no real Anthropic traffic; dummy credential only).
//! Needs bubblewrap with user namespaces and the pinned bundle:
//!
//! ```text
//! nix build .#claude-agent-sdk-bridge --out-link $TMPDIR/bridge
//! EVORCH_CLAUDE_AGENT_SDK_BUNDLE=$TMPDIR/bridge cargo nextest run -p providers \
//!     --test claude_agent_sdk_staging --run-ignored only --no-capture
//! ```
//!
//! The hub is process-wide state: run each test in its own process (nextest does).

#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
// Shared with the bridge tests (`#[path]`): this file uses only part of it.
#[allow(dead_code)]
#[path = "claude_agent_sdk_bridge/tree.rs"]
mod tree;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use mock::Mock;
use providers::{
    ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient, Role,
    ToolSpec,
    provider::claude_agent_sdk::{
        ClaudeAgentSdkClient, HostProc, OFFLINE_ACCOUNT_ID, ProcSource, ProcStat, SdkLaunch,
        SdkSettings, confirm_stopped, current_refusal, install_host_services, live_sessions,
        release_run, run_copy_dir, suspend_all, suspend_all_confirmed_for_tests, wait_retired,
    },
};
use sandbox::SpawnLedger;
use serde_json::json;

const MODEL: &str = "claude-sonnet-5-5";

struct Rig {
    mock: Mock,
    settings: SdkSettings,
    client: ClaudeAgentSdkClient,
    ledger: SpawnLedger,
    auth: ProviderAuth,
    base: PathBuf,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn new() -> Self {
        let mock = Mock::start().await;
        mock.separate_cli_system_entries();
        mock.user_strings_as_text_blocks();
        // Unix socket paths are short: keep the prefix small and the root shallow.
        let dir = tempfile::Builder::new()
            .prefix("sdk")
            .tempdir_in(crate::mock::SHORT_TMP)
            .unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        let base = dir.path().join("sdk");
        install_host_services(ledger.clone(), &base).unwrap();
        let bundle_dir = std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE")
            .map(PathBuf::from)
            .expect("EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the output of `nix build .#claude-agent-sdk-bridge`");
        let settings = SdkSettings {
            profile: "claude".into(),
            account_id: OFFLINE_ACCOUNT_ID.into(),
            models: vec![MODEL.into()],
            bundle_dir,
            launch: SdkLaunch::Offline {
                addr: mock.addr,
                ca,
            },
        };
        let client = ClaudeAgentSdkClient::new(settings.clone(), None);
        Self {
            mock,
            settings,
            client,
            ledger,
            auth: ProviderAuth::new(OFFLINE_ACCOUNT_ID),
            base,
            _dir: dir,
        }
    }

    fn request(run_id: &str, system: &str, user: &str) -> ChatRequest {
        let text = |role, text: &str| Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        };
        ChatRequest {
            sdk_boundary: None,
            responses_replay: None,
            model: MODEL.into(),
            messages: vec![text(Role::System, system), text(Role::User, user)],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "A host tool of the staging test".into(),
                description_overridden: false,
                codex_nullable_closed_v1: false,
                input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
            }],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            service_tier: None,
            access_program: None,
            output_schema: None,
            tool_choice: None,
            observation: Some(ObservationContext {
                run_id: run_id.into(),
                ..Default::default()
            }),
        }
    }

    /// Opens the run's own session with a tool batch the host has not answered: the SDK is
    /// blocked in a held MCP call, and the run's binding and copy are on disk.
    async fn open_with_held_call(&self, run_id: &str) -> providers::ChatResponse {
        let request = Self::request(
            run_id,
            "run system",
            r#"go [call-tool:read:{"path":"fixture"}]"#,
        );
        self.client.send(&self.auth, &request).await.unwrap()
    }

    fn run_dir(run_id: &str) -> PathBuf {
        run_copy_dir(run_id).unwrap()
    }

    /// Every live member of every tree the ledger has a leader for.
    fn live_members(&self) -> Vec<u32> {
        self.ledger
            .children()
            .iter()
            .filter_map(|child| child.leader)
            .flat_map(|leader| tree::tree(u32::try_from(leader).unwrap()))
            .map(|proc| proc.pid)
            .collect()
    }
}

fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                out.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn binding_session_id(run_dir: &Path) -> String {
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("binding.json")).unwrap()).unwrap();
    record["session_id"].as_str().unwrap().to_owned()
}

fn entries(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|read| {
            read.map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_candidate_starts_on_its_own_session_and_directory_and_nothing_is_sent_to_it() {
    let rig = Rig::new().await;
    rig.open_with_held_call("stage-a").await;
    let run_dir = Rig::run_dir("stage-a");
    let old_id = binding_session_id(&run_dir);
    let old_binding = std::fs::read(run_dir.join("binding.json")).unwrap();
    let old_members = rig.live_members();
    assert!(!old_members.is_empty(), "the run's own session is running");
    let sent = rig.mock.requests().len();
    assert_eq!(sent, 1, "only the run's first step reached the upstream");
    // What an earlier stage left behind, after a crash, belongs to no live candidate.
    let leftover = run_dir.join("stage").join("leftover");
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("file"), b"stale").unwrap();

    let request = Rig::request(
        "stage-a",
        "run system after the boundary",
        "a summary stands here",
    );
    let staged = rig.client.stage_candidate(&request).await.unwrap();

    // Its own session ID and private directory, apart from the run's.
    assert_ne!(staged.session_id(), old_id);
    uuid::Uuid::parse_str(staged.session_id()).expect("a new UUID");
    assert_eq!(
        staged.dir(),
        run_dir.join("stage").join(staged.session_id()),
        "the candidate lives under the run's directory, in a directory of its own"
    );
    assert!(staged.dir().join("config").is_dir());
    assert_eq!(
        entries(&run_dir.join("stage")),
        vec![staged.session_id().to_owned()],
        "the stale candidate was collected, only this one is there"
    );
    // The run's own binding is not touched, and its old session is gone before the
    // candidate exists: neither a result nor a synthetic error reached it.
    assert_eq!(
        std::fs::read(run_dir.join("binding.json")).unwrap(),
        old_binding
    );
    assert_eq!(binding_session_id(&run_dir), old_id);
    assert!(
        old_members.iter().all(|pid| !tree::alive(*pid)),
        "the old tree was confirmed gone first: {:?}",
        old_members
            .iter()
            .filter(|pid| tree::alive(**pid))
            .collect::<Vec<_>>()
    );
    // Ready, and nothing was sent: not a message, not a retry of the held call.
    assert_eq!(
        rig.mock.requests().len(),
        sent,
        "staging asks for no inference"
    );
    let candidate_members = rig.live_members();
    assert!(
        !candidate_members.is_empty(),
        "the candidate's own tree is running"
    );

    // The run's slot is held: no second candidate, no request of the run, and the
    // staged candidate is still the only one.
    for refused in [
        rig.client
            .stage_candidate(&request)
            .await
            .map(|_| ())
            .unwrap_err(),
        rig.client
            .send(&rig.auth, &request)
            .await
            .map(|_| ())
            .unwrap_err(),
    ] {
        assert!(
            refused
                .to_string()
                .contains("already has a request in flight"),
            "{refused}"
        );
    }
    assert_eq!(
        entries(&run_dir.join("stage")),
        vec![staged.session_id().to_owned()]
    );
    assert_eq!(rig.mock.requests().len(), sent);

    // A neighbouring run goes on while this one is staged.
    let neighbour = Rig::request("stage-neighbour", "neighbour system", "hello");
    rig.client.send(&rig.auth, &neighbour).await.unwrap();
    assert_eq!(rig.mock.requests().len(), sent + 1);

    // Not carried on: the candidate is collected, the run's copy and binding stay.
    let copy_before = snapshot(&run_dir.join("config"));
    drop(staged);
    wait_retired().await;
    assert!(
        entries(&run_dir.join("stage")).is_empty(),
        "the candidate's directory is removed after its tree is gone"
    );
    assert!(
        candidate_members.iter().all(|pid| !tree::alive(*pid)),
        "the candidate's tree is gone"
    );
    assert_eq!(snapshot(&run_dir.join("config")), copy_before);
    assert_eq!(
        std::fs::read(run_dir.join("binding.json")).unwrap(),
        old_binding
    );
    assert_eq!(rig.mock.requests().len(), sent + 1);
    assert_eq!(
        live_sessions(),
        1,
        "the neighbour's session is the only one left"
    );
    release_run("stage-a");
    release_run("stage-neighbour");
    wait_retired().await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_bundle_leaves_the_live_session_alone() {
    let rig = Rig::new().await;
    rig.open_with_held_call("stage-pin").await;
    let run_dir = Rig::run_dir("stage-pin");
    let binding = std::fs::read(run_dir.join("binding.json")).unwrap();
    let members = rig.live_members();

    // The same profile, a bundle the core does not trust: refused before anything is
    // stopped or created.
    let refusing = ClaudeAgentSdkClient::new(
        SdkSettings {
            bundle_dir: rig.base.join("no-such-bundle"),
            ..rig.settings.clone()
        },
        None,
    );
    let error = refusing
        .stage_candidate(&Rig::request("stage-pin", "run system", "x"))
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(
        error.to_string().contains("the bundle is refused"),
        "{error}"
    );

    assert!(
        members.iter().all(|pid| tree::alive(*pid)),
        "the run's session was not stopped for a launch that could not happen"
    );
    assert!(!run_dir.join("stage").exists(), "no candidate was created");
    assert_eq!(
        std::fs::read(run_dir.join("binding.json")).unwrap(),
        binding
    );
    assert_eq!(live_sessions(), 1, "the slot is the run's session again");
    release_run("stage-pin");
    wait_retired().await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_that_fails_after_the_old_session_stopped_keeps_its_binding_and_copy() {
    let rig = Rig::new().await;
    rig.open_with_held_call("stage-fail").await;
    let members = rig.live_members();
    assert!(!members.is_empty());
    rig.open_with_held_call("stage-other").await;
    let run_dir = Rig::run_dir("stage-fail");
    let binding = std::fs::read(run_dir.join("binding.json")).unwrap();
    let sent = rig.mock.requests().len();

    // No child can be started any more: the candidate's launch fails at the spawn, after
    // the old session was retired.
    rig.ledger.close_fence();
    let error = rig
        .client
        .stage_candidate(&Rig::request("stage-fail", "run system", "x"))
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(!error.to_string().is_empty());
    wait_retired().await;

    assert!(
        members.iter().all(|pid| !tree::alive(*pid)),
        "the run's old tree is gone"
    );
    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent anywhere");
    assert_eq!(
        std::fs::read(run_dir.join("binding.json")).unwrap(),
        binding,
        "the run's binding is as it was"
    );
    assert!(run_dir.join("config").is_dir(), "the run's copy is kept");
    assert!(
        entries(&run_dir.join("stage")).is_empty(),
        "nothing of the failed candidate is left"
    );
    // The failure belongs to the run: the slot is free again, and it is refused for what
    // it is, not as busy.
    let again = rig
        .client
        .stage_candidate(&Rig::request("stage-fail", "run system", "x"))
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(
        !again
            .to_string()
            .contains("already has a request in flight"),
        "{again}"
    );
    release_run("stage-fail");
    release_run("stage-other");
    wait_retired().await;
}

#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_a_run_collects_its_staged_candidate_with_the_run() {
    let rig = Rig::new().await;
    rig.open_with_held_call("stage-end").await;
    let run_dir = Rig::run_dir("stage-end");
    let staged = rig
        .client
        .stage_candidate(&Rig::request("stage-end", "run system", "x"))
        .await
        .unwrap();
    let members = rig.live_members();
    assert!(!members.is_empty());

    release_run("stage-end");
    drop(staged);
    wait_retired().await;

    let left: Vec<_> = std::fs::read_dir(&run_dir)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        left.iter().all(|name| name == "launch.json"),
        "nothing of the run and the candidate stays but the run's launch record: {left:?}"
    );
    assert!(
        members.iter().all(|pid| !tree::alive(*pid)),
        "the candidate's tree is gone"
    );
    assert_eq!(live_sessions(), 0);
}

// Given: a run whose session took it over at a summary boundary (its copy lives in
//        `stage/<home>`), and a binding that cannot be read
// When: a candidate is staged for the next boundary, and the host never commits it (the
//       candidate is dropped)
// Then: nothing the run's record may still name is removed: the adopted copy and the
//       unreadable binding are as they were, and only the candidate's own directory came and went
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn staging_with_an_unreadable_binding_never_removes_the_adopted_copy() {
    let rig = Rig::new().await;
    rig.open_with_held_call("stage-home").await;
    let run_dir = Rig::run_dir("stage-home");
    let request = Rig::request("stage-home", "run system", "a summary stands here");
    let first = rig.client.stage_candidate(&request).await.unwrap();
    let home = first.session_id().to_owned();
    first.adopt("boundary-1", "ckpt-1").unwrap();
    // The adopted SDK can still write its config. Stop it before taking the snapshot
    // and before breaking the binding, which suspension itself writes.
    suspend_all_confirmed_for_tests().await;
    confirm_stopped("stage-home").expect("the adopted tree is confirmed gone");
    assert!(rig.live_members().is_empty(), "the adopted tree is gone");
    let adopted = run_dir.join("stage").join(&home);
    assert!(adopted.join("config").is_dir());
    let broken = b"{ not json".to_vec();
    std::fs::write(run_dir.join("binding.json"), &broken).unwrap();
    let kept = snapshot(&adopted);

    let second = rig.client.stage_candidate(&request).await.unwrap();
    assert_ne!(second.session_id(), home);
    let mut staged = entries(&run_dir.join("stage"));
    staged.sort();
    let mut expected = vec![home.clone(), second.session_id().to_owned()];
    expected.sort();
    assert_eq!(
        staged, expected,
        "the adopted copy stays next to the candidate"
    );
    drop(second);
    wait_retired().await;

    assert_eq!(entries(&run_dir.join("stage")), vec![home.clone()]);
    assert_eq!(snapshot(&adopted), kept, "the adopted copy is as it was");
    assert_eq!(std::fs::read(run_dir.join("binding.json")).unwrap(), broken);
    release_run("stage-home");
    wait_retired().await;
}

// ---- S2-F1: a boundary that fails before the host commits ----

use providers::{
    SummaryBoundaryHost,
    sdk_boundary::{BoundaryFact, Finding, RestartFact, SdkBoundary, StopPoint},
};

fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

fn boundary_of(run_id: &str, id: &str, checkpoint: &str) -> SdkBoundary {
    SdkBoundary::new(
        id,
        run_id,
        vec![BoundaryFact::Compaction {
            checkpoint: checkpoint.into(),
        }],
    )
    .unwrap()
}

/// The request the run's next inference would be after the checkpoint: the checkpoint as the one
/// user input, then whatever the host confirmed since.
fn after_request(run_id: &str, checkpoint_text: &str, tail: &[&str]) -> ChatRequest {
    let mut request = Rig::request(run_id, "run system", checkpoint_text);
    request.messages.extend(tail.iter().map(|text| user(text)));
    request
}

/// What the wire of every request so far carried of `marker`, in total.
fn wire_count(rig: &Rig, marker: &str) -> usize {
    rig.mock
        .requests()
        .iter()
        .map(|request| {
            serde_json::to_string(&request.body["messages"])
                .unwrap()
                .matches(marker)
                .count()
        })
        .sum()
}

/// The start time of a running process, as a restarted core would have read it.
fn start_time(pid: u32) -> u64 {
    HostProc.stat(pid).unwrap().expect("the process runs").start
}

/// Makes the candidate's directory impossible to create, so that a stage fails at its launch,
/// after the old session was stopped; the returned path restores it.
fn break_stage_root(run_dir: &Path) -> PathBuf {
    let root = run_dir.join("stage");
    std::fs::write(&root, b"in the way").unwrap();
    root
}

fn intent_of(run_dir: &Path) -> Option<serde_json::Value> {
    std::fs::read(run_dir.join("intent.json"))
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).unwrap())
}

// Given: a run that finished a turn (its copy is a completed one), and a boundary whose
//        candidate cannot be started
// When: the boundary is staged, and the run's next request follows
// Then: the old session was stopped first and its tree is gone; the boundary left no record, the
//       binding and copy are as they were, and nothing was sent; the next request resumes the
//       same session under its own ID
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_start_over_a_completed_copy_drops_the_record_and_the_same_session_resumes() {
    let rig = Rig::new().await;
    let first = Rig::request("f1-done", "run system", "first question");
    let answered = rig.client.send(&rig.auth, &first).await.unwrap();
    let run_dir = Rig::run_dir("f1-done");
    let old_id = binding_session_id(&run_dir);
    let binding = std::fs::read(run_dir.join("binding.json")).unwrap();
    let members = rig.live_members();
    assert!(!members.is_empty());
    let sent = rig.mock.requests().len();

    let root = break_stage_root(&run_dir);
    let before = vec![user("first question"), answered.message.clone()];
    let error = rig
        .client
        .stage_summary_boundary(
            &after_request("f1-done", "a summary stands here", &[]),
            &before,
            &boundary_of("f1-done", "boundary-1", "ckpt-1"),
        )
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(!error.to_string().is_empty());
    wait_retired().await;

    assert!(
        members.iter().all(|pid| !tree::alive(*pid)),
        "the old tree was stopped first"
    );
    assert_eq!(
        intent_of(&run_dir),
        None,
        "a completed copy leaves no record"
    );
    assert_eq!(
        std::fs::read(run_dir.join("binding.json")).unwrap(),
        binding
    );
    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");

    // The next request of the run: the same session, resumed.
    std::fs::remove_file(root).unwrap();
    let mut next = Rig::request("f1-done", "run system", "first question");
    next.messages.push(answered.message.clone());
    next.messages.push(user("second question"));
    rig.client.send(&rig.auth, &next).await.unwrap();
    assert_eq!(binding_session_id(&run_dir), old_id);
    assert_eq!(rig.mock.requests().len(), sent + 1);
    assert_eq!(wire_count(&rig, "second question"), 1);
    release_run("f1-done");
    wait_retired().await;
}

/// A run that finished a turn: what the host holds of it.
async fn open_plain(rig: &Rig, run_id: &str) -> Vec<Message> {
    let answered = rig
        .client
        .send(&rig.auth, &Rig::request(run_id, "run system", "hello"))
        .await
        .unwrap();
    vec![user("hello"), answered.message]
}

/// The neighbour answers its next input while another run is held.
async fn neighbour_goes_on(rig: &Rig, before: &[Message]) {
    let mut next = Rig::request("f1-neighbour", "run system", "hello");
    next.messages.push(before[1].clone());
    next.messages.push(user("still here"));
    rig.client.send(&rig.auth, &next).await.unwrap();
}

const HELD_INPUT: &str = r#"go [call-tool:read:{"path":"fixture"}]"#;

/// What the host holds of a run whose session waits on a call: the input and the assistant step.
async fn open_held(rig: &Rig, run_id: &str) -> Vec<Message> {
    let answered = rig.open_with_held_call(run_id).await;
    vec![user(HELD_INPUT), answered.message]
}

/// Stages a boundary over the held run so that its candidate cannot start: the old session is
/// stopped and the stage fails. Returns the path that, once removed, lets the next stage start.
async fn stage_and_fail(rig: &Rig, run_id: &str, before: &[Message]) -> PathBuf {
    let root = break_stage_root(&Rig::run_dir(run_id));
    rig.client
        .stage_summary_boundary_over_open_batch(
            &after_request(run_id, "a summary stands here", &[]),
            before,
            &boundary_of(run_id, "boundary-1", "ckpt-1"),
        )
        .await
        .map(|_| ())
        .unwrap_err();
    wait_retired().await;
    root
}

// Given: a session that was stopped for a boundary while a tool call waited, and then the
//        candidate failed to start
// When: an ordinary request of the run follows, then the same boundary is staged again with
//       input confirmed in between, adopted, and its first request sent
// Then: the request is refused with nothing launched or sent (the record stays); a neighbouring
//       run goes on; the restage completes the one boundary (the same checkpoint, cut and
//       projection) on a new session, the record goes at adoption, and the interim input
//       reaches the new session once, in its first request; the held call is never answered
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_session_killed_with_a_call_waiting_is_held_until_the_same_boundary_completes() {
    let rig = Rig::new().await;
    let before = open_held(&rig, "f1-held").await;
    let neighbour_before = open_plain(&rig, "f1-neighbour").await;
    let run_dir = Rig::run_dir("f1-held");
    let old_id = binding_session_id(&run_dir);
    let binding = std::fs::read(run_dir.join("binding.json")).unwrap();
    let sent = rig.mock.requests().len();

    let root = stage_and_fail(&rig, "f1-held", &before).await;
    let record = intent_of(&run_dir).expect("the boundary is recorded");
    assert_eq!(record["resumable"], false);
    assert_eq!(record["old_session"], old_id);
    assert_eq!(record["key"]["checkpoint"], "ckpt-1");
    assert_eq!(
        record["tree"]["init"].is_object(),
        !cfg!(target_os = "macos"),
        "the namespace init (Linux; macOS has none) was recorded before the kill: {record}"
    );
    assert_eq!(
        std::fs::read(run_dir.join("binding.json")).unwrap(),
        binding
    );
    assert_eq!(rig.mock.requests().len(), sent);

    // An ordinary request of the run: refused, nothing launched, nothing sent, nothing
    // answered to the held call.
    let mut ordinary = Rig::request("f1-held", "run system", HELD_INPUT);
    ordinary.messages.push(before[1].clone());
    let members_before = rig.live_members();
    let refused = rig.client.send(&rig.auth, &ordinary).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("stopped while it waited on tool calls"),
        "{refused}"
    );
    assert_eq!(rig.live_members(), members_before, "nothing was launched");
    assert_eq!(rig.mock.requests().len(), sent);
    assert!(intent_of(&run_dir).is_some(), "the record stays");

    // A neighbour is not held by it.
    neighbour_goes_on(&rig, &neighbour_before).await;
    assert_eq!(rig.mock.requests().len(), sent + 1);

    // Another boundary does not complete it.
    std::fs::remove_file(root).unwrap();
    let other = rig
        .client
        .stage_summary_boundary_over_open_batch(
            &after_request("f1-held", "another summary", &[]),
            &before,
            &boundary_of("f1-held", "boundary-2", "ckpt-1"),
        )
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(
        other.to_string().contains("not the unfinished one"),
        "{other}"
    );
    assert_eq!(rig.live_members(), members_before);

    // The same boundary, with input confirmed in between, completes it.
    let mut before_later = before.clone();
    before_later.push(user("typed while the run was held"));
    let staged = rig
        .client
        .stage_summary_boundary_over_open_batch(
            &after_request(
                "f1-held",
                "a summary stands here",
                &["typed while the run was held"],
            ),
            &before_later,
            &boundary_of("f1-held", "boundary-3", "ckpt-1"),
        )
        .await
        .unwrap();
    let new_id = staged.session_id().to_owned();
    assert_ne!(new_id, old_id);
    assert_eq!(
        intent_of(&run_dir).unwrap()["boundary_id"],
        "boundary-3",
        "the record follows the request that completes it"
    );
    assert_eq!(
        rig.mock.requests().len(),
        sent + 1,
        "nothing was sent to it"
    );
    staged.adopt("boundary-3", "ckpt-1").unwrap();
    assert_eq!(intent_of(&run_dir), None, "the boundary is complete");
    let adopted: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("binding.json")).unwrap()).unwrap();
    assert_eq!(adopted["session_id"], new_id);
    assert_eq!(adopted["transition"]["replaced"], old_id);
    assert_eq!(adopted["transition"]["checkpoint"], "ckpt-1");

    // B: the first request of the new session carries the interim input once.
    rig.client
        .send(
            &rig.auth,
            &after_request(
                "f1-held",
                "a summary stands here",
                &["typed while the run was held"],
            ),
        )
        .await
        .unwrap();
    assert_eq!(rig.mock.requests().len(), sent + 2);
    assert_eq!(wire_count(&rig, "typed while the run was held"), 1);
    assert_eq!(
        wire_count(&rig, "tool_result"),
        0,
        "the held call was never answered"
    );
    release_run("f1-held");
    release_run("f1-neighbour");
    wait_retired().await;
}

// Given: a held boundary (the session was stopped with a call waiting) whose record names an old
//        tree, as a restarted core reads it
// When: the boundary is staged again with the record's tree edited: a process of it that still
//       runs, no pinned init, no bridge process, an unparsable record, and the same PID with
//       another start time
// Then: a running process refuses the launch; a missing init or root and a broken record refuse
//       this run alone, and a neighbour still answers; a reused PID is another process and the
//       launch goes on
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_after_a_restart_goes_on_only_when_the_recorded_tree_is_seen_gone() {
    let rig = Rig::new().await;
    let neighbour_before = open_plain(&rig, "f1-neighbour").await;
    let neighbour_pids = rig.live_members();
    let before = open_held(&rig, "f1-restart").await;
    let run_dir = Rig::run_dir("f1-restart");
    let root = stage_and_fail(&rig, "f1-restart", &before).await;
    std::fs::remove_file(root).unwrap();
    let sent = rig.mock.requests().len();
    let intent_path = run_dir.join("intent.json");
    let recorded = std::fs::read(&intent_path).unwrap();
    let survivor = neighbour_pids[0];
    let started = start_time(survivor);
    let restage = || async {
        rig.client
            .stage_summary_boundary_over_open_batch(
                &after_request("f1-restart", "a summary stands here", &[]),
                &before,
                &boundary_of("f1-restart", "boundary-9", "ckpt-1"),
            )
            .await
    };
    let edited = |change: &dyn Fn(&mut serde_json::Value)| {
        let mut record: serde_json::Value = serde_json::from_slice(&recorded).unwrap();
        change(&mut record);
        std::fs::write(&intent_path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    };

    // A recorded process that runs, at the start time it was recorded with.
    edited(&|record| {
        record["tree"]["members"] = serde_json::json!([{"pid": survivor, "start": started}]);
    });
    let error = restage().await.map(|_| ()).unwrap_err();
    assert!(error.to_string().contains("still run"), "{error}");

    // No namespace init (Linux only), or no bridge process, was recorded: nothing proves the end.
    let fields: &[&str] = if cfg!(target_os = "macos") {
        &["root"]
    } else {
        &["init", "root"]
    };
    for field in fields {
        edited(&|record| record["tree"][field] = serde_json::Value::Null);
        let error = restage().await.map(|_| ()).unwrap_err();
        assert!(
            error.to_string().contains("namespace init is missing"),
            "{field}: {error}"
        );
    }

    // A record that cannot be parsed refuses this run, with its own error.
    std::fs::write(&intent_path, b"{ not json").unwrap();
    let error = restage().await.map(|_| ()).unwrap_err();
    assert!(error.to_string().contains("cannot be parsed"), "{error}");
    neighbour_goes_on(&rig, &neighbour_before).await;
    assert_eq!(rig.mock.requests().len(), sent + 1);

    // The same PID with another start time is another process: the old tree is gone, and
    // the held boundary is completed.
    edited(&|record| {
        record["tree"]["members"] = serde_json::json!([{"pid": survivor, "start": started + 1}]);
    });
    let staged = restage().await.unwrap();
    staged.adopt("boundary-9", "ckpt-1").unwrap();
    assert_eq!(intent_of(&run_dir), None);
    assert!(
        tree::alive(survivor),
        "the neighbour's process was only looked at, never signalled"
    );
    release_run("f1-restart");
    release_run("f1-neighbour");
    wait_retired().await;
}

// Given: a session that waits on a tool call
// When: the completed-turn boundary of the product (not the open-batch one) is staged for it
// Then: it is refused before anything is stopped or recorded, and the session is in its slot
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn the_product_entry_still_refuses_a_session_that_waits_on_calls() {
    let rig = Rig::new().await;
    let before = open_held(&rig, "f1-product").await;
    let run_dir = Rig::run_dir("f1-product");
    let members = rig.live_members();
    let sent = rig.mock.requests().len();

    let error = rig
        .client
        .stage_summary_boundary(
            &after_request("f1-product", "a summary stands here", &[]),
            &before,
            &boundary_of("f1-product", "boundary-1", "ckpt-1"),
        )
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(
        error.to_string().contains("still waits for the results"),
        "{error}"
    );
    assert!(
        members.iter().all(|pid| tree::alive(*pid)),
        "nothing was stopped"
    );
    assert_eq!(intent_of(&run_dir), None, "nothing was recorded");
    assert_eq!(live_sessions(), 1, "the session is in its slot");
    assert_eq!(rig.mock.requests().len(), sent);
    release_run("f1-product");
    wait_retired().await;
}

/// The host's `/proc`, except for what a test makes fail.
#[derive(Default)]
struct Failing {
    mode: std::sync::atomic::AtomicU8,
}

impl Failing {
    const LISTING: u8 = 1;
    const ENTRIES: u8 = 2;

    fn set(&self, mode: u8) {
        self.mode.store(mode, std::sync::atomic::Ordering::SeqCst);
    }

    fn mode(&self) -> u8 {
        self.mode.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl ProcSource for Failing {
    fn pids(&self) -> Result<Vec<u32>, String> {
        if self.mode() == Self::LISTING {
            return Err("injected: the process table cannot be listed".into());
        }
        HostProc.pids()
    }

    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        if self.mode() == Self::ENTRIES {
            return Err(format!("injected: pid {pid} cannot be read"));
        }
        HostProc.stat(pid)
    }

    fn ns_pids(&self, pid: u32) -> Result<Option<Vec<u32>>, String> {
        HostProc.ns_pids(pid)
    }
}

// Given: a run that finished a turn, whose live session's tree cannot be taken whole before the
//        kill (the process table cannot be listed, or its entries cannot be read)
// When: a boundary is staged for it in each of those states, and then once more with `/proc`
//       readable again
// Then: each failed stage is refused as "cannot be observed" before anything is stopped or
//       written: the old tree still runs, there is no record, the binding is byte for byte as it
//       was, no candidate exists, the session is in its slot and nothing was sent; the stage
//       after it looks again, records the bridge's process and the init, and goes on
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_tree_that_cannot_be_taken_whole_stops_nothing_and_is_looked_at_again() {
    let rig = Rig::new().await;
    let answered = rig
        .client
        .send(&rig.auth, &Rig::request("f1-blind", "run system", "first"))
        .await
        .unwrap();
    let run_dir = Rig::run_dir("f1-blind");
    let old_id = binding_session_id(&run_dir);
    let binding = std::fs::read(run_dir.join("binding.json")).unwrap();
    let members = rig.live_members();
    assert!(!members.is_empty());
    let sent = rig.mock.requests().len();
    let before = vec![user("first"), answered.message.clone()];
    let source = Failing::default();
    let stage = || async {
        rig.client
            .stage_summary_boundary_observing(
                &after_request("f1-blind", "a summary stands here", &[]),
                &before,
                &boundary_of("f1-blind", "boundary-1", "ckpt-1"),
                &source,
            )
            .await
    };

    for mode in [Failing::LISTING, Failing::ENTRIES] {
        source.set(mode);
        let error = stage().await.map(|_| ()).unwrap_err();
        assert!(error.to_string().contains("cannot be observed"), "{error}");
        assert!(
            members.iter().all(|pid| tree::alive(*pid)),
            "mode {mode}: nothing was stopped for a record that could not be made"
        );
        assert_eq!(intent_of(&run_dir), None, "mode {mode}: no record");
        assert_eq!(
            std::fs::read(run_dir.join("binding.json")).unwrap(),
            binding
        );
        assert!(!run_dir.join("stage").exists(), "no candidate was created");
        assert_eq!(live_sessions(), 1, "the session is in its slot again");
        assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");
    }

    source.set(0);
    let staged = stage().await.unwrap();
    let record = intent_of(&run_dir).expect("the record was written before the kill");
    assert!(record["tree"]["root"]["pid"].as_u64().is_some());
    assert_eq!(
        record["tree"]["init"]["pid"].as_u64().is_some(),
        !cfg!(target_os = "macos")
    );
    assert!(
        members.iter().all(|pid| !tree::alive(*pid)),
        "the old tree was stopped by the stage that could record it"
    );
    drop(staged);
    wait_retired().await;
    assert_eq!(
        intent_of(&run_dir),
        None,
        "a completed copy leaves no record"
    );

    // The run goes on under its own ID.
    let mut next = Rig::request("f1-blind", "run system", "first");
    next.messages.push(answered.message.clone());
    next.messages.push(user("second"));
    rig.client.send(&rig.auth, &next).await.unwrap();
    assert_eq!(binding_session_id(&run_dir), old_id);
    assert_eq!(rig.mock.requests().len(), sent + 1);
    release_run("f1-blind");
    wait_retired().await;
}

// Given: a boundary that was adopted (the run's binding names it) whose record was left behind
//        (the removal was lost), and a process that runs, in the record's tree or not
// When: the run's next request settles the record: with the recorded tree naming a process that
//       runs, with no bridge process recorded, and with the same PID at another start time
// Then: the agreement of the binding spares no look: a running process and a missing root each
//       refuse the request with the record kept and nothing sent; only a tree seen gone lets the
//       record go
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn an_adopted_boundarys_record_is_removed_only_over_a_tree_seen_gone() {
    let rig = Rig::new().await;
    let before = open_plain(&rig, "f1-adopted").await;
    let run_dir = Rig::run_dir("f1-adopted");
    let staged = rig
        .client
        .stage_summary_boundary(
            &after_request("f1-adopted", "a summary stands here", &[]),
            &before,
            &boundary_of("f1-adopted", "boundary-1", "ckpt-1"),
        )
        .await
        .unwrap();
    let recorded = std::fs::read(run_dir.join("intent.json")).unwrap();
    staged.adopt("boundary-1", "ckpt-1").unwrap();
    assert_eq!(intent_of(&run_dir), None, "adoption removes the record");
    suspend_all().await;
    wait_retired().await;
    let sent = rig.mock.requests().len();

    // A process that is not the old tree's, but runs: the record is made to name it.
    let mut stranger = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .unwrap();
    let (pid, started) = (stranger.id(), start_time(stranger.id()));
    let intent_path = run_dir.join("intent.json");
    let write = |change: &dyn Fn(&mut serde_json::Value)| {
        let mut record: serde_json::Value = serde_json::from_slice(&recorded).unwrap();
        change(&mut record);
        std::fs::write(&intent_path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    };
    let request = || async {
        rig.client
            .send(&rig.auth, &Rig::request("f1-adopted", "run system", "next"))
            .await
    };

    write(&|record| {
        record["tree"]["members"] = json!([{"pid": pid, "start": started}]);
    });
    let error = request().await.map(|_| ()).unwrap_err();
    assert!(error.to_string().contains("still run"), "{error}");
    assert!(intent_path.exists(), "the record stays");

    write(&|record| record["tree"]["root"] = serde_json::Value::Null);
    let error = request().await.map(|_| ()).unwrap_err();
    assert!(
        error.to_string().contains("namespace init is missing"),
        "{error}"
    );
    assert!(intent_path.exists(), "the record stays");
    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");
    assert!(tree::alive(pid), "the process was only looked at");

    // Seen gone (the PID is another process by its start time): the record is removed by the
    // settling itself, whatever the request does next.
    write(&|record| {
        record["tree"]["members"] = json!([{"pid": pid, "start": started + 1}]);
    });
    let _ = request().await;
    assert!(!intent_path.exists(), "removed over a tree seen gone");
    stranger.kill().unwrap();
    stranger.wait().unwrap();
    release_run("f1-adopted");
    wait_retired().await;
}

// ---- S2-F2: a boundary whose session was not sent its first request ----

const OTHER_MODEL: &str = "claude-opus-5-5";

/// A client for the same upstream that lists both models.
fn client_with_both_models(rig: &Rig) -> ClaudeAgentSdkClient {
    ClaudeAgentSdkClient::new(
        SdkSettings {
            models: vec![MODEL.into(), OTHER_MODEL.into()],
            ..rig.settings.clone()
        },
        None,
    )
}

fn intent_unsent_flag(run_dir: &Path) -> Option<bool> {
    intent_of(run_dir).map(|record| record["unsent"].as_bool().unwrap())
}

// Given: a run whose boundary was adopted (its new session holds the run and was sent nothing),
//        and a neighbour run
// When: the run's next request is for another model
// Then: the session was reclaimed unsent (its tree gone, its directory removed) and a session of
//       the new model took the run over under the same boundary and checkpoint: the request
//       (B) reached it once, as the only first request; the record of the boundary is gone;
//       nothing was sent to the reclaimed session; the neighbour goes on; nothing is left
//       running after a release
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_request_for_another_model_moves_an_unsent_boundary_to_a_new_session() {
    let rig = Rig::new().await;
    let client = client_with_both_models(&rig);
    let before = open_plain(&rig, "f2-retarget").await;
    let neighbour = open_plain(&rig, "f2-neighbour").await;
    let run_dir = Rig::run_dir("f2-retarget");
    let old_id = binding_session_id(&run_dir);
    let staged = client
        .stage_summary_boundary(
            &after_request("f2-retarget", "a summary stands here", &[]),
            &before,
            &boundary_of("f2-retarget", "boundary-1", "ckpt-1"),
        )
        .await
        .unwrap();
    staged.adopt("boundary-1", "ckpt-1").unwrap();
    let adopted_id = binding_session_id(&run_dir);
    assert_ne!(adopted_id, old_id);
    assert_eq!(intent_of(&run_dir), None, "adoption removes the record");
    let sent = rig.mock.requests().len();

    let mut b = after_request(
        "f2-retarget",
        "a summary stands here",
        &["the latest input"],
    );
    b.model = OTHER_MODEL.into();
    client.send(&rig.auth, &b).await.unwrap();

    let requests = rig.mock.requests();
    assert_eq!(requests.len(), sent + 1, "B reached one session, once");
    let wire = &requests[sent];
    assert_eq!((wire.model.as_str(), wire.message_count), (OTHER_MODEL, 1));
    assert_eq!(
        wire_count(&rig, "a summary stands here"),
        1,
        "the checkpoint reached the model once"
    );
    let new_id = binding_session_id(&run_dir);
    assert_ne!(new_id, adopted_id, "another session holds the run");
    assert_ne!(new_id, old_id);
    let binding: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("binding.json")).unwrap()).unwrap();
    assert_eq!(binding["transition"]["boundary_id"], "boundary-1");
    assert_eq!(binding["transition"]["checkpoint"], "ckpt-1");
    assert_eq!(binding["model"], OTHER_MODEL);
    assert_eq!(
        intent_unsent_flag(&run_dir),
        None,
        "the boundary is complete"
    );
    let staged_dirs = entries(&run_dir.join("stage"));
    assert_eq!(
        staged_dirs,
        std::slice::from_ref(&new_id),
        "only the new session's directory is left"
    );
    neighbour_goes_on_as(&rig, "f2-neighbour", &neighbour).await;
    release_run("f2-retarget");
    release_run("f2-neighbour");
    wait_retired().await;
    assert!(rig.live_members().is_empty(), "{:?}", rig.live_members());
}

async fn neighbour_goes_on_as(rig: &Rig, run_id: &str, before: &[Message]) {
    let mut next = Rig::request(run_id, "run system", "hello");
    next.messages.push(before[1].clone());
    next.messages.push(user("still here"));
    rig.client.send(&rig.auth, &next).await.unwrap();
}

// Given: a run whose boundary was adopted (its new session holds the run and was sent nothing)
// When: the run's next request is for another model but its conversation no longer starts from
//       the checkpoint the session was started from
// Then: the request is refused and nothing was stopped or started: the same session still holds
//       the run (the binding is as it was, its processes run), no record was left, and nothing
//       was sent
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_does_not_start_from_the_checkpoint_never_moves_an_unsent_boundary() {
    let rig = Rig::new().await;
    let client = client_with_both_models(&rig);
    let before = open_plain(&rig, "f2-other-start").await;
    let run_dir = Rig::run_dir("f2-other-start");
    let staged = client
        .stage_summary_boundary(
            &after_request("f2-other-start", "a summary stands here", &[]),
            &before,
            &boundary_of("f2-other-start", "boundary-1", "ckpt-1"),
        )
        .await
        .unwrap();
    staged.adopt("boundary-1", "ckpt-1").unwrap();
    let adopted = std::fs::read(run_dir.join("binding.json")).unwrap();
    let members = rig.live_members();
    assert!(!members.is_empty());
    let sent = rig.mock.requests().len();

    let mut other = after_request("f2-other-start", "another summary altogether", &["input"]);
    other.model = OTHER_MODEL.into();
    let error = client
        .send(&rig.auth, &other)
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("no longer starts from the checkpoint"),
        "{error}"
    );
    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");
    assert_eq!(
        std::fs::read(run_dir.join("binding.json")).unwrap(),
        adopted,
        "the binding is as it was"
    );
    assert_eq!(intent_of(&run_dir), None);
    assert_eq!(
        rig.live_members(),
        members,
        "nothing was stopped or started"
    );

    // The request that does start from the checkpoint still moves it afterwards.
    let mut again = after_request("f2-other-start", "a summary stands here", &["input"]);
    again.model = OTHER_MODEL.into();
    client.send(&rig.auth, &again).await.unwrap();
    assert_eq!(rig.mock.requests().len(), sent + 1);
    release_run("f2-other-start");
    wait_retired().await;
}

// Given: a run whose session was stopped while a call waited and whose boundary was then staged
//        again and adopted (the new session holds the run and was sent nothing)
// When: the first request (B) is for another model and carries the boundary, and then the same
//       request is made as a retry (without the boundary)
// Then: the first is refused and nothing moved: the same session holds the run, nothing was
//       started or sent; the retry moves the session to the other model as for any boundary
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn the_first_request_of_a_restaged_boundary_never_moves_its_session() {
    let rig = Rig::new().await;
    let client = client_with_both_models(&rig);
    let run = "f3-restaged";
    let before = open_held(&rig, run).await;
    let run_dir = Rig::run_dir(run);
    let root = stage_and_fail(&rig, run, &before).await;
    std::fs::remove_file(root).unwrap();
    let staged = rig
        .client
        .stage_summary_boundary_over_open_batch(
            &after_request(run, "a summary stands here", &[]),
            &before,
            &boundary_of(run, "boundary-2", "ckpt-1"),
        )
        .await
        .unwrap();
    staged.adopt("boundary-2", "ckpt-1").unwrap();
    let adopted = binding_session_id(&run_dir);
    let sent = rig.mock.requests().len();
    let members = rig.live_members();

    let mut b = after_request(run, "a summary stands here", &["the latest input"]);
    b.model = OTHER_MODEL.into();
    b.observation = Some(ObservationContext {
        run_id: run.into(),
        purpose: Default::default(),
        turn: None,
        attempts: None,
        cache_observation: Some(
            providers::cache_observation::AgentCacheObservation::new(run, "boot").for_member("m"),
        ),
        reasoning_pin: None,
    });
    b.sdk_boundary = boundary_of(run, "boundary-2", "ckpt-1").offer(run, "m", true);
    assert!(b.sdk_boundary.is_some());
    let refused = client.send(&rig.auth, &b).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("goes only to the session restaged for it"),
        "{refused}"
    );
    assert_eq!(binding_session_id(&run_dir), adopted, "the session stayed");
    assert_eq!(
        rig.live_members(),
        members,
        "nothing was started or stopped"
    );
    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");

    b.sdk_boundary = None;
    client.send(&rig.auth, &b).await.unwrap();
    assert_ne!(binding_session_id(&run_dir), adopted, "a retry moves it");
    assert_eq!(rig.mock.requests().len(), sent + 1);
    release_run(run);
    wait_retired().await;
}

// Given: a session stopped with a tool call waiting (a planned stop of its core), a host history
//        that holds the call's result, and a boundary of a run no restart activated
// When: the run is asked about it and staged: under another catalog (with a stop record that
//       proves nothing, so that a stop judgement would keep a hold), with other calls, without the
//       batch, and as it is
// Then: the batch is found only for the saved catalog and the very calls; under another catalog
//       the stage is refused before the stop is judged, keeping no hold and starting nothing;
//       as it is, a candidate is staged and nothing is sent
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn an_unactivated_completed_batch_is_summarized_only_beside_the_saved_catalog() {
    const RUN: &str = "f1-unactivated";
    let rig = Rig::new().await;
    let mut before = open_held(&rig, RUN).await;
    suspend_all_confirmed_for_tests().await;
    let calls: Vec<String> = before[1]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 1);
    before.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: calls[0].clone(),
            content: vec![providers::ToolResultContent::Text {
                text: "read".into(),
            }],
            is_error: false,
        }],
    });
    let run_dir = Rig::run_dir(RUN);
    let binding = std::fs::read(run_dir.join("binding.json")).unwrap();
    let sent = rig.mock.requests().len();
    let same = after_request(RUN, "a summary stands here", &[]);
    let mut changed = same.clone();
    changed.tools[0].description = "Another description of the host tool".into();

    let batch = |calls: &[String]| BoundaryFact::CompletedBatch {
        calls: calls.to_vec(),
        stopped_at: StopPoint::ToolsApplied,
    };
    let unactivated = || BoundaryFact::Unactivated {
        restart: RestartFact::default(),
        evidence: None,
    };
    let boundary = |facts| SdkBoundary::new("boundary-u", RUN, facts).unwrap();
    let other_calls = vec!["toolu_other".to_owned()];
    for (request, facts, found, case) in [
        (
            &same,
            vec![unactivated(), batch(&calls)],
            Some(Finding::CompletedBatch),
            "the saved catalog and calls",
        ),
        (
            &changed,
            vec![unactivated(), batch(&calls)],
            None,
            "another catalog",
        ),
        (
            &same,
            vec![unactivated(), batch(&other_calls)],
            None,
            "other calls",
        ),
        (
            &same,
            vec![unactivated()],
            None,
            "the saved catalog alone is nothing to ask about",
        ),
    ] {
        let asked = rig
            .client
            .restart_summary_finding(request, &before, &boundary(facts))
            .await
            .unwrap();
        assert_eq!(asked, found, "{case}");
    }

    let summary = vec![
        unactivated(),
        batch(&calls),
        BoundaryFact::Compaction {
            checkpoint: "ckpt-u".into(),
        },
    ];
    let launch = std::fs::read(run_dir.join("launch.json")).unwrap();
    std::fs::write(run_dir.join("launch.json"), b"not a launch record").unwrap();
    let error = rig
        .client
        .stage_summary_boundary(&changed, &before, &boundary(summary.clone()))
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("only when the saved session was started with the tool catalog sent now"),
        "{error}"
    );
    assert_eq!(current_refusal(RUN), None, "no hold is kept");
    assert!(!run_dir.join("stage").exists(), "nothing was launched");
    std::fs::write(run_dir.join("launch.json"), launch).unwrap();

    let candidate = rig
        .client
        .stage_summary_boundary(&same, &before, &boundary(summary))
        .await
        .unwrap();
    assert!(run_dir.join("stage").exists());
    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");
    assert_eq!(
        std::fs::read(run_dir.join("binding.json")).unwrap(),
        binding
    );
    drop(candidate);
    release_run(RUN);
    wait_retired().await;
}
