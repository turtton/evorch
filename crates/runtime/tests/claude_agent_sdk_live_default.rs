#![cfg(target_os = "linux")]
//! PR3 (ADR 0048): a subscription profile with no `backend` and a dedicated `sdk_live` profile
//! runs on the SDK, through the real routing factory, runtime and agent loop, the pinned bundle in
//! the product sandbox and a loopback stand-in of the official hosts; and what its failures leave
//! for the lead and the user (the run's end, every event of the bus, the stored history) holds the
//! reason and none of the identifying text the service or the child printed.
//!
//! The stand-in answers for a synthetic profile; nothing here reaches a real service.
mod claude_agent_sdk_support;
#[path = "../../providers/tests/claude_agent_sdk_bridge/diag.rs"]
mod diag;
#[path = "../../providers/tests/claude_agent_sdk_bridge/profile.rs"]
mod profile;

use claude_agent_sdk_support::*;
use config::types::AgentSdkLive;
use event_bus::{AgentRunPhase, Event, EventKind};
use profile::Profile;
use providers::provider::claude_agent_sdk::{self as sdk, LoopbackUpstream};

struct Live {
    /// The values that identify the signed-in account (its email, organization and UUIDs).
    identifiers: Vec<String>,
    rig: Rig,
    _root: tempfile::TempDir,
}

/// A rig whose profile names no backend but a dedicated `sdk_live` profile.
async fn live() -> Live {
    live_on(bundle_dir()).await
}

/// [`live`] on the bundle at `bundle` (a stand-in that puts an identifying value on a stderr).
async fn live_on(bundle: std::path::PathBuf) -> Live {
    sdk::open_bundles_outside_the_store_for_tests(bundle != bundle_dir());
    let root = profile::private_dir();
    let profile = Profile::create(root.path(), "max", false);
    let store = profile.dir.clone();
    let expected_account = profile.account().as_str().to_owned();
    let identifiers = vec![
        profile.email.clone(),
        profile.organization.clone(),
        profile.account_uuid.clone(),
        profile.organization_uuid.clone(),
    ];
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
    Live {
        identifiers,
        rig,
        _root: root,
    }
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
// Then: the composition still succeeds and the run is refused before it starts, with a reason that
//       says the profile is not set up for the SDK backend and does not offer the native client;
//       nothing started or reached any service
#[tokio::test(flavor = "multi_thread")]
async fn a_profile_that_is_not_set_up_for_the_sdk_refuses_the_new_run_before_it_starts() {
    let rig = Rig::start_configured(|config| {
        let entry = config.providers.get_mut(PROFILE).unwrap();
        entry.backend = None;
        entry.sdk_live = None;
    })
    .await;
    let mut events = rig.bus.subscribe();
    let run = rig.spawn("hello there");
    let expected =
        event_bus::setup_required::run_refusal(&event_bus::setup_required::sdk_not_set_up(PROFILE));
    // The admission refuses the run: it is never registered, so it has no error phase; the refusal
    // is what the run ends with and what the user is shown.
    let error = rig.runtime.wait(run).await.unwrap_err();
    assert!(
        matches!(&error, runtime::RuntimeError::SetupRequired { profile, .. } if profile == PROFILE),
        "{error:?}"
    );
    assert_eq!(error.to_string(), expected);
    assert!(!expected.contains("native"));
    let shown: Vec<String> = events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(d)
                if d.code == event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE =>
            {
                Some(d.detail)
            }
            _ => None,
        })
        .collect();
    assert_eq!(shown, [expected]);
    assert!(rig.mock.requests().is_empty());
    assert!(rig.mock.seen_requests().is_empty());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

/// What the lead and the user are shown or the host keeps of a run, read back: every event the bus
/// carried, and the whole saved record of the run (its history, checkpoints and the rest) as the
/// store returns it.
fn shown_and_saved(live: &Live, run: runtime::RunId, events: &[Event]) -> (String, String) {
    let saved = claude_agent_sdk_support::no_boundary::stored(&live.rig, run);
    (format!("{events:?}"), format!("{saved:?}"))
}

/// Waits until `run` is waiting or has ended, whichever comes first: a failed turn of a chat ends
/// the run or leaves it to be continued, and both are what a user can see.
async fn settled(events: &mut event_bus::EventReceiver, run: runtime::RunId) -> AgentRunPhase {
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            ..
        }) = &event.kind
            && run_id == &run.to_string()
            && matches!(
                to,
                AgentRunPhase::Waiting | AgentRunPhase::Error | AgentRunPhase::Stopped
            )
        {
            return *to;
        }
    }
}

// Given: a chat of the default (SDK) backend whose first turn was served, and then a service that
//        refuses the credential with a body that carries an identifying value (P)
// When: the next turn fails
// Then: the run ends with a reason a user can read; the saved record (read back from the store)
//       holds the conversation (the control) and every event and the record hold no part of the
//       service's text
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_credential_leaves_a_reason_and_no_service_text_in_events_or_the_saved_record() {
    let live = live().await;
    let mut watch = live.rig.bus.subscribe();
    let mut events = live.rig.bus.subscribe();
    let run = live
        .rig
        .chat("sdk-diag-p", "first question about the design");
    assert_eq!(settled(&mut events, run).await, AgentRunPhase::Waiting);
    live.rig.mock.oauth_revoke_messages();
    live.rig
        .runtime
        .send_message(run, "second question".into())
        .unwrap();
    assert_eq!(settled(&mut events, run).await, AgentRunPhase::Error);
    live.rig.settle().await;
    let seen = watch.drain_pending_snapshot();
    let reason = error_reason(&seen);
    assert!(!reason.trim().is_empty(), "a reason is shown");
    let (shown, saved) = shown_and_saved(&live, run, &seen);
    assert!(
        saved.contains("first question about the design"),
        "the control: the read-back record holds the conversation"
    );
    for (place, text) in [("events", &shown), ("saved record", &saved)] {
        assert!(
            !text.contains(claude_agent_sdk_support::mock::REVOKED_MARKER),
            "{place} holds the service's text"
        );
    }
}

// Given: a stand-in Claude Code that writes an identifying value (N) to its real stderr, a chat
//        whose first turn was served, and the Claude Code then ended from outside
// When: the chat takes its next turn
// Then: whatever the run does, no event and no part of the saved record holds the value, and the
//       stand-in did run (it recorded its start)
#[tokio::test(flavor = "multi_thread")]
async fn a_cli_stderr_value_is_in_no_event_and_no_part_of_the_saved_record() {
    let value = diag::marker("cli-stderr");
    let stub = profile::private_dir();
    let _ = diag::stand_in_bundle(stub.path(), diag::Entry::Tee, diag::Cli::Stderr(&value));
    let live = live_on(stub.path().to_path_buf()).await;
    let mut watch = live.rig.bus.subscribe();
    let mut events = live.rig.bus.subscribe();
    let run = live
        .rig
        .chat("sdk-diag-n", "first question about the design");
    assert_eq!(settled(&mut events, run).await, AgentRunPhase::Waiting);
    let copy = live.rig.copy_of(run).expect("the run has a copy");
    assert!(
        !diag::cli_starts(&copy.join("config")).is_empty(),
        "the control: the stand-in Claude Code started and wrote its value"
    );
    diag::kill_claude_of_ledger(&live.rig.ledger);
    live.rig
        .runtime
        .send_message(run, "second question".into())
        .unwrap();
    let phase = settled(&mut events, run).await;
    live.rig.settle().await;
    let seen = watch.drain_pending_snapshot();
    if phase == AgentRunPhase::Error {
        assert!(!error_reason(&seen).trim().is_empty(), "a reason is shown");
    }
    let (shown, saved) = shown_and_saved(&live, run, &seen);
    assert!(saved.contains("first question about the design"));
    assert!(!shown.contains(&value) && !saved.contains(&value));
}

// Given: a bridge stand-in that writes an identifying value (R) to its own stderr and closes
// When: a chat starts
// Then: the run ends in error with a reason a user can read, and no event and no part of the
//       saved record holds the value
#[tokio::test(flavor = "multi_thread")]
async fn a_bridge_stderr_value_is_in_no_event_and_no_part_of_the_saved_record() {
    let value = diag::marker("bridge-stderr");
    let stub = profile::private_dir();
    let _ = diag::stand_in_bundle(
        stub.path(),
        diag::Entry::NoisyAndGone(&value),
        diag::Cli::PassThrough,
    );
    let live = live_on(stub.path().to_path_buf()).await;
    let mut watch = live.rig.bus.subscribe();
    let mut events = live.rig.bus.subscribe();
    let run = live
        .rig
        .chat("sdk-diag-r", "first question about the design");
    assert_eq!(settled(&mut events, run).await, AgentRunPhase::Error);
    live.rig.settle().await;
    let seen = watch.drain_pending_snapshot();
    assert!(!error_reason(&seen).trim().is_empty(), "a reason is shown");
    let (shown, saved) = shown_and_saved(&live, run, &seen);
    assert!(!shown.contains(&value) && !saved.contains(&value));
}

// Given: a profile with no `backend` and no `sdk_live`, signed in as a managed profile below the
//        configuration directory (the credential is committed the way a sign-in makes it)
// When: a new run asks for one turn, and then the managed profile loses its record
// Then: the SDK serves the turn on the managed profile's store (the service saw the profile check
//       and one Messages request), and the next new run is refused before it starts with the
//       reason, without reaching any service
#[tokio::test(flavor = "multi_thread")]
async fn a_signed_in_managed_profile_runs_on_the_sdk_and_a_lost_record_refuses_the_next_run() {
    managed_profile_runs_on_the_sdk(None).await;
}

// Given: the same signed-in managed profile, whose `backend` is written only to set
//        `max_resident_sessions` (no `live`, no `offline_mock`)
// When: a new run asks for one turn, and then the managed profile loses its record
// Then: it behaves exactly as the profile without a `backend`: the managed sign-in serves the turn
//       and a lost record refuses the next run before it starts
#[tokio::test(flavor = "multi_thread")]
async fn a_backend_that_only_sets_the_resident_limit_still_uses_the_managed_sign_in() {
    managed_profile_runs_on_the_sdk(Some(config::ProviderBackendConfig::AgentSdk {
        offline_mock: None,
        live: None,
        max_resident_sessions: std::num::NonZeroU32::new(4),
    }))
    .await;
}

async fn managed_profile_runs_on_the_sdk(backend: Option<config::ProviderBackendConfig>) {
    sdk::open_bundles_outside_the_store_for_tests(false);
    sdk::set_managed_bundle_for_tests(Some(bundle_dir()));
    let root = profile::private_dir();
    let config_dir = tempfile::tempdir().unwrap();
    let profile = Profile::create(root.path(), "max", false);
    let managed = sdk::ManagedProfile::locate(config_dir.path(), PROFILE);
    managed.commit(&profile.account(), &profile.dir).unwrap();
    use_factory_options(routing::factory::FactoryOptions {
        claude_sdk_config_dir: Some(config_dir.path().to_path_buf()),
        ..Default::default()
    });
    let rig = Rig::start_configured(|config| {
        let entry = config.providers.get_mut(PROFILE).unwrap();
        entry.backend = backend;
        entry.sdk_live = None;
    })
    .await;
    profile.serve(&rig.mock);
    let ca = rig.dir.sockets().join("mock-ca.pem");
    sdk::redirect_live_launches_to(Some(LoopbackUpstream::new(rig.mock.addr, ca).unwrap()));

    let run = rig.spawn("hello there");
    assert_eq!(rig.finish(run).await, AgentRunPhase::Done);
    assert_eq!(rig.mock.requests().len(), 1);
    assert!(
        rig.mock
            .seen_requests()
            .iter()
            .any(|(_, line)| line.starts_with("GET /api/oauth/profile")),
        "{:?}",
        rig.mock.seen_requests()
    );
    rig.settle().await;

    std::fs::remove_file(managed.dir().join("account")).unwrap();
    let sent = rig.mock.seen_requests().len();
    let refused = rig.spawn("hello again");
    let error = rig.runtime.wait(refused).await.unwrap_err();
    assert!(
        matches!(&error, runtime::RuntimeError::SetupRequired { profile, .. } if profile == PROFILE),
        "{error:?}"
    );
    assert_eq!(
        rig.mock.seen_requests().len(),
        sent,
        "the refusal reached no service"
    );
}

// Given: a profile on the production sign-in path (the host's redaction is on), whose first
//        request makes the model call a tool the session does not have, again after each release
// When: the third such batch in a row arrives
// Then: the first two are held and released, the third ends the run with the fixed text, the
//       reason code and the name; the diagnostics carry the name, and no identifier of the profile
//       (email, organization, account UUIDs) is in a diagnostic, the reason or the stored history
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_outside_the_catalog_names_its_reason_and_tool_and_nothing_of_the_profile() {
    use claude_agent_sdk_support::outside_catalog::{
        assert_reason_shape, details, outside_diagnostics,
    };
    let live = live().await;
    let mut watch = live.rig.bus.subscribe();
    let mut events = live.rig.bus.subscribe();
    let mut diagnostics = live.rig.bus.subscribe();
    let run = live.rig.chat("sdk-outside-live", "first question");
    assert_eq!(settled(&mut events, run).await, AgentRunPhase::Waiting);
    live.rig
        .runtime
        .send_message(
            run,
            r#"go [after-rejection:!GetTask] [call-tool:!GetTask:{"id":"1"}]"#.into(),
        )
        .unwrap();
    assert_eq!(settled(&mut events, run).await, AgentRunPhase::Error);
    live.rig.settle().await;
    let seen = watch.drain_pending_snapshot();
    let reason = error_reason(&seen);
    assert_reason_shape(&reason, "consecutive_limit", "GetTask", false);
    let diagnostics = outside_diagnostics(&mut diagnostics, run);
    let details = details(&diagnostics);
    assert_eq!(details.len(), 3, "{details:?}");
    assert!(details[0].starts_with("outcome=held "), "{details:?}");
    assert!(details[1].starts_with("outcome=held "), "{details:?}");
    assert!(
        details[2].starts_with("outcome=refused reason=consecutive_limit "),
        "{details:?}"
    );
    assert!(
        details.iter().all(|detail| detail.contains("bare:GetTask")),
        "{details:?}"
    );
    let (shown, saved) = shown_and_saved(&live, run, &seen);
    for identifier in &live.identifiers {
        for (place, text) in [
            ("events", &shown),
            ("saved record", &saved),
            ("diagnostics", &details.join("\n")),
            ("reason", &reason),
        ] {
            assert!(!text.contains(identifier), "{place} holds {identifier}");
        }
    }
}
