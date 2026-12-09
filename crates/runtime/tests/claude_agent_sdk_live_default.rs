#![cfg(target_os = "linux")]
//! PR3 (ADR 0048): a subscription profile with no `backend` and a dedicated `sdk_live` profile
//! runs on the SDK, through the real routing factory, runtime and agent loop, the pinned bundle in
//! the product sandbox and a loopback stand-in of the official hosts; and what its failures leave
//! for the lead and the user (the run's end, every event of the bus, the stored history) holds the
//! reason and none of the identifying text the service or the child printed.
//!
//! The stand-in answers for a synthetic profile; nothing here reaches a real service.
mod claude_agent_sdk_support;
#[path = "../../providers/tests/claude_agent_sdk_bridge/profile.rs"]
mod profile;

use claude_agent_sdk_support::*;
use config::types::AgentSdkLive;
use event_bus::{AgentRunPhase, Event, EventKind};
use profile::Profile;
use providers::provider::claude_agent_sdk::{self as sdk, LoopbackUpstream};

struct Live {
    rig: Rig,
    _root: tempfile::TempDir,
}

/// A rig whose profile names no backend but a dedicated `sdk_live` profile.
async fn live() -> Live {
    let root = profile::private_dir();
    let profile = Profile::create(root.path(), "max", false);
    let store = profile.dir.clone();
    let expected_account = profile.account().as_str().to_owned();
    let bundle = bundle_dir();
    let rig = Rig::start_configured(|config| {
        let entry = config.providers.get_mut(PROFILE).unwrap();
        entry.backend = None;
        entry.sdk_live = Some(AgentSdkLive {
            bundle,
            store,
            expected_account,
        });
    })
    .await
    .with_storage();
    profile.serve(&rig.mock);
    let ca = rig.dir.sockets().join("mock-ca.pem");
    sdk::redirect_live_launches_to(Some(LoopbackUpstream::new(rig.mock.addr, ca).unwrap()));
    Live { rig, _root: root }
}

fn error_reason(events: &[Event]) -> String {
    events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                to: AgentRunPhase::Error,
                reason,
                ..
            }) => reason.clone(),
            _ => None,
        })
        .expect("the run ended in the error phase")
}

/// Everything the lead and the user are shown or the host keeps of a run: every event of the bus,
/// and the raw bytes of the store (the saved history included).
fn shown_and_kept(rig: &Rig, events: &[Event]) -> String {
    let mut all = format!("{events:?}");
    let mut stack = vec![rig.dir.path().to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_none_or(|e| e != "sock")
                && let Ok(bytes) = std::fs::read(&path)
                && path.to_string_lossy().contains("sdk-e2e.db")
            {
                all.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
    }
    all
}

// Given: a profile with no `backend` and a dedicated profile
// When: a new run asks for one turn
// Then: the SDK serves it (the service saw the profile check and one Messages request) and the
//       run ends normally
#[tokio::test(flavor = "multi_thread")]
async fn a_profile_without_a_backend_runs_on_the_sdk_with_its_dedicated_profile() {
    let live = live().await;
    let run = live.rig.spawn("hello there");
    assert_eq!(live.rig.finish(run).await, AgentRunPhase::Done);
    assert_eq!(live.rig.mock.requests().len(), 1);
    assert!(
        live.rig
            .mock
            .seen_requests()
            .iter()
            .any(|(_, line)| line.starts_with("GET /api/oauth/profile")),
        "{:?}",
        live.rig.mock.seen_requests()
    );
    live.rig.settle().await;
}

// Given: a service that refuses the credential with a body that carries an identifying value
// When: a run's turn fails
// Then: the run ends in error with a reason the lead and the user can read, and the value is in
//       no event and nowhere in the stored history
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_credential_shows_a_reason_and_the_services_text_nowhere() {
    let live = live().await;
    let mut events = live.rig.bus.subscribe();
    live.rig.mock.oauth_revoke_messages();
    let run = live.rig.spawn("hello there");
    assert_eq!(live.rig.finish(run).await, AgentRunPhase::Error);
    live.rig.settle().await;
    let seen = events.drain_pending_snapshot();
    let reason = error_reason(&seen);
    assert!(!reason.trim().is_empty(), "a reason is shown");
    let everything = shown_and_kept(&live.rig, &seen);
    assert!(!everything.contains(claude_agent_sdk_support::mock::REVOKED_MARKER));
    assert!(
        everything.contains(&reason),
        "the reason is what is kept too"
    );
    let kept = shown_and_kept(&live.rig, &[]);
    assert!(
        kept.contains("hello there"),
        "the control: the scan of the store sees what the run kept"
    );
}

// Given: a service that reports paid overflow as in use
// When: a run's turn is served
// Then: the run ends in error with the stop's reason and how to check the account, and nothing
//       more reaches the service for it
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_of_paid_overflow_stops_the_run_with_its_reason_shown() {
    let live = live().await;
    let mut events = live.rig.bus.subscribe();
    live.rig.mock.answer_with_headers(&[
        "anthropic-ratelimit-unified-status: allowed",
        "anthropic-ratelimit-unified-overage-status: allowed",
        "anthropic-ratelimit-unified-overage-in-use: true",
    ]);
    let run = live.rig.spawn("hello there");
    assert_eq!(live.rig.finish(run).await, AgentRunPhase::Error);
    live.rig.settle().await;
    let seen = events.drain_pending_snapshot();
    let reason = error_reason(&seen);
    assert!(
        reason.contains("Extra Usage") && reason.contains("native"),
        "{reason}"
    );
    assert_eq!(live.rig.mock.requests().len(), 1);
}

// Given: a profile with no `backend` and no `sdk_live` (an old profile that only has its keychain
//        reference)
// When: the core composes it and a new run asks for a turn
// Then: the composition still succeeds, the run ends in error with a reason that names `sdk_live`
//       and the explicit native backend, and nothing started or reached any service
#[tokio::test(flavor = "multi_thread")]
async fn a_profile_that_is_not_set_up_for_the_sdk_ends_only_the_new_run_with_what_to_do() {
    let rig = Rig::start_configured(|config| {
        let entry = config.providers.get_mut(PROFILE).unwrap();
        entry.backend = None;
        entry.sdk_live = None;
    })
    .await;
    let mut events = rig.bus.subscribe();
    let run = rig.spawn("hello there");
    assert_eq!(rig.finish(run).await, AgentRunPhase::Error);
    let reason = error_reason(&events.drain_pending_snapshot());
    assert!(
        reason.contains("sdk_live") && reason.contains("native"),
        "{reason}"
    );
    assert!(rig.mock.requests().is_empty());
    assert!(rig.mock.seen_requests().is_empty());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}
