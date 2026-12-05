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

#![cfg(target_os = "linux")]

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
        ClaudeAgentSdkClient, OFFLINE_ACCOUNT_ID, SdkSettings, install_host_services,
        live_sessions, release_run, run_copy_dir, wait_retired,
    },
};
use sandbox::SpawnLedger;
use serde_json::json;

const MODEL: &str = "claude-sonnet-4-6";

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
        // Unix socket paths are short: keep the prefix small and the root shallow.
        let dir = tempfile::Builder::new()
            .prefix("sdk")
            .tempdir_in("/tmp")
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
            upstream_addr: mock.addr,
            upstream_ca: ca,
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
    async fn open_with_held_call(&self, run_id: &str) {
        let request = Self::request(
            run_id,
            "run system",
            r#"go [call-tool:read:{"path":"fixture"}]"#,
        );
        self.client.send(&self.auth, &request).await.unwrap();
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

    assert!(
        !run_dir.exists(),
        "the run's directory and the candidate's are gone"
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
