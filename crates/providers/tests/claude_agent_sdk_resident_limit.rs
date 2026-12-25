//! 2R: the number of resident SDK process trees is limited (ADR 0048, K18). Only a new session is
//! refused when the table is full, before anything of it is created; a session that exists (idle,
//! waiting on a tool call, staged) is never evicted or treated as idle, and the count follows
//! failed launches, ended runs and replaced sessions.
//!
//! Runs the product client, sandbox and bridge for real against the loopback TLS stand-in for the
//! upstream (no real account; dummy credential only). Needs bubblewrap with user namespaces and
//! the pinned bundle:
//!
//! ```text
//! nix build .#claude-agent-sdk-bridge --out-link $TMPDIR/bridge
//! EVORCH_CLAUDE_AGENT_SDK_BUNDLE=$TMPDIR/bridge cargo nextest run -p providers \
//!     --test claude_agent_sdk_resident_limit --run-ignored only --no-capture
//! ```
//!
//! The count is process-wide state: run each test in its own process (nextest does).

#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
// Shared with the bridge tests (`#[path]`): this file uses only part of it.
#[allow(dead_code)]
#[path = "claude_agent_sdk_bridge/tree.rs"]
mod tree;

use std::path::PathBuf;

use mock::Mock;
use providers::{
    ChatRequest, ContentBlock, LaunchAdmission, Message, ObservationContext, PreparedLaunch,
    ProviderAuth, ProviderClient, Role, ToolSpec,
    provider::claude_agent_sdk::{
        ClaudeAgentSdkClient, OFFLINE_ACCOUNT_ID, SdkLaunch, SdkSettings, fail_the_spawn_for_tests,
        install_host_services, live_sessions, release_run, resident_trees, resident_waiting,
        set_max_resident_sessions, suspend_all, wait_retired,
    },
};
use sandbox::SpawnLedger;
use serde_json::json;

const MODEL: &str = "claude-sonnet-5-5";
const HELD_INPUT: &str = r#"go [call-tool:read:{"path":"fixture"}]"#;

struct Rig {
    mock: Mock,
    client: ClaudeAgentSdkClient,
    ledger: SpawnLedger,
    auth: ProviderAuth,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn new(limit: u32) -> Self {
        set_max_resident_sessions(limit);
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
        install_host_services(ledger.clone(), &dir.path().join("sdk")).unwrap();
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
        Self {
            mock,
            client: ClaudeAgentSdkClient::new(settings, None),
            ledger,
            auth: ProviderAuth::new(OFFLINE_ACCOUNT_ID),
            _dir: dir,
        }
    }

    fn request(run_id: &str, user: &str) -> ChatRequest {
        let text = |role, text: &str| Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        };
        ChatRequest {
            sdk_boundary: None,
            responses_replay: None,
            model: MODEL.into(),
            messages: vec![text(Role::System, "run system"), text(Role::User, user)],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "A host tool of the resident-limit test".into(),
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

    /// The run answers one input and its session waits for the next (input wait).
    async fn open_idle(&self, run_id: &str) -> Message {
        self.client
            .send(&self.auth, &Self::request(run_id, "hello"))
            .await
            .unwrap()
            .message
    }

    /// The run's session waits in a held tool call that the host has not answered.
    async fn open_held(&self, run_id: &str) {
        self.client
            .send(&self.auth, &Self::request(run_id, HELD_INPUT))
            .await
            .unwrap();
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

fn refusal_text(error: &providers::ProviderError) -> String {
    error.to_string()
}

// Given: a limit of 2, one run whose session waits on a tool call and one that waits for input
// When: a third run asks for a session, and then one of the two ends
// Then: the third is refused before anything starts, with the numbers and how to go on; neither
//       waiting session is stopped, evicted or treated as idle, and the one that waits for input
//       still answers; once the ended run's tree is gone, the third starts
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_full_table_refuses_only_a_new_session_and_keeps_every_waiting_one() {
    let rig = Rig::new(2).await;
    rig.open_held("limit-tools").await;
    let answered = rig.open_idle("limit-input").await;
    assert_eq!(
        resident_trees(),
        2,
        "a tool wait and an input wait both count"
    );
    let members = rig.live_members();
    let sent = rig.mock.requests().len();
    let spawned = rig.ledger.child_stats().registered;

    let refused = rig
        .client
        .send(&rig.auth, &Rig::request("limit-new", "hello"))
        .await
        .unwrap_err();
    let text = refusal_text(&refused);
    assert!(text.contains("2 of 2 resident SDK sessions"), "{text}");
    assert!(text.contains("max_resident_sessions"), "{text}");
    assert!(text.contains("finish or cancel another SDK run"), "{text}");
    assert_eq!(
        rig.mock.requests().len(),
        sent,
        "nothing reached the upstream"
    );
    assert_eq!(
        rig.ledger.child_stats().registered,
        spawned,
        "no process was spawned for the refused run"
    );
    assert!(
        members.iter().all(|pid| tree::alive(*pid)),
        "no running session was stopped"
    );
    assert_eq!(resident_trees(), 2);

    // The session that waits for input is still that run's session.
    let mut next = Rig::request("limit-input", "hello");
    next.messages.push(answered);
    next.messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: "still here".into(),
        }],
    });
    rig.client.send(&rig.auth, &next).await.unwrap();
    assert_eq!(
        rig.ledger.child_stats().registered,
        spawned,
        "the follow-up used the resident session"
    );

    release_run("limit-tools");
    wait_retired().await;
    assert_eq!(resident_trees(), 1, "the ended run's place came back");
    rig.client
        .send(&rig.auth, &Rig::request("limit-new", "hello"))
        .await
        .unwrap();
    assert_eq!(resident_trees(), 2);

    suspend_all().await;
    release_run("limit-new");
    release_run("limit-input");
    wait_retired().await;
    assert_eq!(
        resident_trees(),
        0,
        "nothing is counted once every session is gone"
    );
}

// Given: a limit of 1 and a launch that fails after it was admitted (the spawn fails)
// When: the launch fails, and later the same run asks again
// Then: the failed launch returned its place, so the next request is admitted and starts
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_that_fails_returns_its_place() {
    let rig = Rig::new(1).await;
    fail_the_spawn_for_tests(true);
    let error = rig
        .client
        .send(&rig.auth, &Rig::request("limit-fail", "hello"))
        .await
        .unwrap_err();
    assert!(
        !refusal_text(&error).contains("resident SDK sessions"),
        "{error}"
    );
    assert_eq!(
        resident_trees(),
        0,
        "a launch that did not start holds no place"
    );
    fail_the_spawn_for_tests(false);

    rig.open_idle("limit-fail").await;
    assert_eq!(resident_trees(), 1);
    assert_eq!(live_sessions(), 1);
    release_run("limit-fail");
    wait_retired().await;
    assert_eq!(resident_trees(), 0);
}

// Given: a limit of 2 and four runs that ask for a session at the same time
// When: they race
// Then: exactly two are admitted and two are refused; the count never passes the limit
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn racing_launches_never_pass_the_limit() {
    let rig = std::sync::Arc::new(Rig::new(2).await);
    let tasks: Vec<_> = (0..4)
        .map(|n| {
            let rig = std::sync::Arc::clone(&rig);
            tokio::spawn(async move {
                rig.client
                    .send(
                        &rig.auth,
                        &Rig::request(&format!("limit-race-{n}"), "hello"),
                    )
                    .await
                    .map(|_| ())
            })
        })
        .collect();
    let mut admitted = 0;
    let mut refused = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(()) => admitted += 1,
            Err(error) => {
                assert!(
                    refusal_text(&error).contains("of 2 resident SDK sessions"),
                    "{error}"
                );
                refused += 1;
            }
        }
    }
    assert_eq!((admitted, refused), (2, 2));
    assert_eq!(resident_trees(), 2);
    for n in 0..4 {
        release_run(&format!("limit-race-{n}"));
    }
    wait_retired().await;
    assert_eq!(resident_trees(), 0);
}

// Given: a limit of 1 and the only place held by a run whose session waits on a tool call
// When: that run's session is replaced by a staged candidate (a summary boundary), and then
//       another run asks for a session
// Then: the run keeps its place through the replacement (the candidate is not refused and the
//       count stays 1), the other run is refused, and the place is returned when the candidate
//       is dropped
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_session_hands_its_place_to_the_candidate() {
    let rig = Rig::new(1).await;
    rig.open_held("limit-replace").await;
    assert_eq!(resident_trees(), 1);

    let request = Rig::request("limit-replace", "a summary stands here");
    let staged = rig.client.stage_candidate(&request).await.unwrap();
    assert_eq!(
        resident_trees(),
        1,
        "the candidate took the old tree's place"
    );

    let refused = rig
        .client
        .send(&rig.auth, &Rig::request("limit-other", "hello"))
        .await
        .unwrap_err();
    assert!(
        refusal_text(&refused).contains("1 of 1 resident SDK sessions"),
        "{refused}"
    );

    drop(staged);
    wait_retired().await;
    assert_eq!(
        resident_trees(),
        0,
        "the dropped candidate returned the place"
    );
    release_run("limit-replace");
    wait_retired().await;
}

// Given: a limit of 2, one run whose session waits for input, a second run prepared and granted
//        the other place, and a third run that finds the table full and queues
// When: the second run launches with `stream_placed` on the place it was granted
// Then: it starts although the third waits (one more process, the count stays 2, nothing counted
//       twice) and the third is still in line; when the first run ends, the third is granted
//       its place
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_placed_launch_starts_on_its_granted_place_while_a_third_run_waits() {
    use futures_util::StreamExt;
    let rig = Rig::new(2).await;
    rig.open_idle("limit-a").await;
    let host = rig
        .client
        .resident_launch_host()
        .expect("the SDK client queues launches");
    let guard = host
        .prepare_launch("limit-b")
        .expect("a run with no session is prepared");
    let LaunchAdmission::Admitted(place) = host.admit_or_queue("limit-b") else {
        panic!("a free place is granted at once");
    };
    assert_eq!(
        resident_trees(),
        2,
        "the granted place counts before the launch"
    );
    let LaunchAdmission::Queued(mut ticket) = host.admit_or_queue("limit-c") else {
        panic!("the table is full: the third run queues");
    };
    assert!(resident_waiting("limit-c"));
    let spawned = rig.ledger.child_stats().registered;

    let mut stream = host
        .stream_placed(
            &rig.auth,
            &Rig::request("limit-b", "hello"),
            PreparedLaunch { guard, place },
        )
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    drop(stream);
    assert!(
        rig.ledger.child_stats().registered > spawned,
        "the placed launch started a session"
    );
    assert_eq!(
        resident_trees(),
        2,
        "the granted place was used, not counted again"
    );
    assert!(
        resident_waiting("limit-c"),
        "the third run is still in line"
    );

    release_run("limit-a");
    wait_retired().await;
    let granted = ticket
        .wait()
        .await
        .expect("the freed place goes to the third run");
    assert_eq!(resident_trees(), 2, "the third run's place is counted");
    drop(granted);
    release_run("limit-b");
    wait_retired().await;
    assert_eq!(resident_trees(), 0);
}

// Given: a limit of 1, the only place held by a run whose session waits on a tool call, and a
//        second run queued for a place
// When: a summary boundary stages a candidate for the holder, a staging is asked for a run that
//       has no session, and then the candidate is dropped
// Then: the holder's candidate keeps its place (the count stays 1) and the queued run is not
//       granted; the staging for the other run is a single try: refused at once, not queued; the
//       dropped candidate returns the place and the queued run is granted it, once
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_staging_is_a_single_try_that_keeps_the_place_of_its_run_and_the_line() {
    let rig = Rig::new(1).await;
    rig.open_held("limit-replace").await;
    let host = rig
        .client
        .resident_launch_host()
        .expect("the SDK client queues launches");
    let LaunchAdmission::Queued(mut ticket) = host.admit_or_queue("limit-waiter") else {
        panic!("the table is full: the run queues");
    };
    assert!(resident_waiting("limit-waiter"));

    let staged = rig
        .client
        .stage_candidate(&Rig::request("limit-replace", "a summary stands here"))
        .await
        .unwrap();
    assert_eq!(
        resident_trees(),
        1,
        "the candidate took the old tree's place"
    );
    assert!(
        resident_waiting("limit-waiter"),
        "the handed-over place was not granted to the queue"
    );

    let Err(refused) = rig
        .client
        .stage_candidate(&Rig::request("limit-stranger", "hello"))
        .await
    else {
        panic!("a staging for a run with no session needs a place and the table is full");
    };
    assert!(
        refusal_text(&refused).contains("1 of 1 resident SDK sessions"),
        "{refused}"
    );
    assert!(
        !resident_waiting("limit-stranger"),
        "a staging never queues"
    );
    assert!(resident_waiting("limit-waiter"));
    assert_eq!(resident_trees(), 1);

    drop(staged);
    wait_retired().await;
    let granted = ticket
        .wait()
        .await
        .expect("the returned place goes to the queued run");
    assert_eq!(resident_trees(), 1);
    drop(granted);
    release_run("limit-replace");
    wait_retired().await;
    assert_eq!(resident_trees(), 0);
}

fn compaction_boundary(run: &str) -> providers::sdk_boundary::SdkBoundary {
    providers::sdk_boundary::SdkBoundary::new(
        "boundary-1",
        run,
        vec![providers::sdk_boundary::BoundaryFact::Compaction {
            checkpoint: "ckpt-1".into(),
        }],
    )
    .unwrap()
}

fn cold_restart_boundary(run: &str) -> providers::sdk_boundary::SdkBoundary {
    providers::sdk_boundary::SdkBoundary::new(
        "boundary-1",
        run,
        vec![
            providers::sdk_boundary::BoundaryFact::Cold(
                providers::sdk_boundary::RestartFact::default(),
            ),
            providers::sdk_boundary::BoundaryFact::Compaction {
                checkpoint: "ckpt-1".into(),
            },
        ],
    )
    .unwrap()
}

// Given: a limit of 1 and a run that waited for the one place for its restart summary
// When: its staging on the granted place is asked for with a boundary that carries no restart
//       fact (a host compaction), and then with the preparation of another run
// Then: each is refused before anything is started, naming the reason; the place is returned
//       (the count is back to 0, and a waiting run is granted it) and the run's preparation
//       marker is gone, so the run can be prepared again
#[ignore = "bwrap と固定済み SDK bundle (EVORCH_CLAUDE_AGENT_SDK_BUNDLE) が必要"]
#[tokio::test(flavor = "multi_thread")]
async fn a_granted_place_is_taken_only_by_the_restart_summary_of_the_run_it_was_prepared_for() {
    let rig = Rig::new(1).await;
    let host = rig
        .client
        .resident_launch_host()
        .expect("the SDK client queues launches");
    let spawned = rig.ledger.child_stats().registered;

    let guard = host
        .prepare_launch("limit-restart")
        .expect("a run with no session is prepared");
    let LaunchAdmission::Admitted(place) = host.admit_or_queue_unbounded("limit-restart") else {
        panic!("a free place is granted at once");
    };
    assert_eq!(resident_trees(), 1);
    let LaunchAdmission::Queued(mut ticket) = host.admit_or_queue("limit-waiter") else {
        panic!("the table is full: the next run queues");
    };
    let Err(refused) = host
        .stage_summary_placed(
            &Rig::request("limit-restart", "a summary stands here"),
            &[],
            &compaction_boundary("limit-restart"),
            PreparedLaunch { guard, place },
        )
        .await
    else {
        panic!("a place is for a restart summary only");
    };
    assert!(refusal_text(&refused).contains("restart"), "{refused}");
    assert!(
        resident_trees() == 1 && !resident_waiting("limit-waiter"),
        "the returned place went to the run that waited"
    );
    drop(ticket.wait().await.expect("the returned place is granted"));
    assert_eq!(resident_trees(), 0);
    assert!(
        host.prepare_launch("limit-restart").is_some(),
        "the refused launch left no marker"
    );

    let other = host
        .prepare_launch("limit-other")
        .expect("another run is prepared");
    let LaunchAdmission::Admitted(place) = host.admit_or_queue_unbounded("limit-other") else {
        panic!("a free place is granted at once");
    };
    let Err(refused) = host
        .stage_summary_placed(
            &Rig::request("limit-restart", "a summary stands here"),
            &[],
            &cold_restart_boundary("limit-restart"),
            PreparedLaunch {
                guard: other,
                place,
            },
        )
        .await
    else {
        panic!("a launch prepared for another run is refused");
    };
    assert!(refusal_text(&refused).contains("another run"), "{refused}");
    assert_eq!(resident_trees(), 0, "its place was returned");
    assert!(
        host.prepare_launch("limit-other").is_some(),
        "the refused launch left no marker"
    );
    assert_eq!(
        rig.ledger.child_stats().registered,
        spawned,
        "nothing was started"
    );
}
