#![cfg(target_os = "linux")]
//! `providers.<name>.max_concurrent_requests` on the resident `agent-sdk` backend, through the
//! real routing factory, runtime and agent loop with the pinned bundle and the offline loopback
//! mock (ADR 0048). A request that waits for its slot is one host step like any other: what the
//! SDK sends once the slot is free still carries the host's input, the same MCP catalog in the
//! same order, one tool result per call, and the whole previous input of its own session.
//!
//! Nothing here waits on a clock: the mock holds a request (`[hold]`) until released, the
//! registry announces a waiting run on the bus, and each step awaits an event.
mod claude_agent_sdk_support;

use std::collections::BTreeSet;

use claude_agent_sdk_support::continuity::*;
use claude_agent_sdk_support::mock::{BYTES_PER_TOKEN, Recorded};
use claude_agent_sdk_support::*;
use event_bus::AgentRunPhase;
use runtime::{RunId, WaitingObservation};

const TOLERANCE_TOKENS: usize = 32;

fn broken_continuation(previous: &Recorded, next: &Recorded) -> Option<String> {
    let allowed = TOLERANCE_TOKENS * BYTES_PER_TOKEN;
    (next.cached_bytes + allowed < previous.prompt_bytes).then(|| {
        format!(
            "the follow-up reused {} of the previous turn's {} input bytes (tolerance {allowed})",
            next.cached_bytes, previous.prompt_bytes
        )
    })
}

fn opening(identifier: &str, topic: &str) -> String {
    format!(
        "{identifier} {topic}. {}",
        "A harmless shared paragraph. ".repeat(100)
    )
}

fn owned_by<'a>(requests: &'a [Recorded], identifier: &str) -> Vec<&'a Recorded> {
    requests
        .iter()
        .filter(|request| request.body["messages"].to_string().contains(identifier))
        .collect()
}

/// Reads the bus until every run of `runs` has reached `Waiting` (in any order).
async fn all_waiting(events: &mut event_bus::EventReceiver, runs: &[RunId]) {
    use event_bus::{EventKind, LifecycleEvent};
    let mut pending: BTreeSet<String> = runs.iter().map(ToString::to_string).collect();
    while !pending.is_empty() {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            &event.kind
            && *to == AgentRunPhase::Waiting
        {
            pending.remove(run_id);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_waited_for_its_slot_keeps_its_input_catalog_and_prefix() {
    let rig = Rig::start_configured(|config| {
        config
            .providers
            .get_mut(PROFILE)
            .unwrap()
            .max_concurrent_requests = std::num::NonZeroU32::new(1);
    })
    .await
    .with_storage();
    let mut events = rig.bus.subscribe();

    let first = rig.chat("sdk-capacity-a", &opening("AAAA-1111", "alpha"));
    until_phase(&mut events, first, AgentRunPhase::Waiting).await;

    // The first session's next request is held at the mock and keeps the only slot.
    rig.runtime
        .send_message(first, "alpha again [hold]".into())
        .unwrap();
    rig.mock.wait_requests(2).await;

    // The second session's first request waits for that slot and is not sent.
    let second = rig.chat("sdk-capacity-b", &opening("BBBB-2222", "bravo"));
    loop {
        events.recv().await.expect("the bus stays open");
        let waiting = rig.runtime.list_agents().into_iter().any(|agent| {
            agent.run_id == second && agent.waiting == Some(WaitingObservation::ProviderCapacity)
        });
        if waiting {
            break;
        }
    }
    assert_eq!(
        rig.mock.requests().len(),
        2,
        "nothing of the waiting session reached the SDK's upstream"
    );

    rig.mock.release();
    all_waiting(&mut events, &[first, second]).await;
    assert!(
        rig.runtime
            .list_agents()
            .iter()
            .all(|agent| agent.waiting != Some(WaitingObservation::ProviderCapacity))
    );

    // After the wait: a follow-up, then a turn with a tool call.
    rig.runtime
        .send_message(second, "bravo again".into())
        .unwrap();
    until_phase(&mut events, second, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(
            second,
            format!(r#"go [call-tool:{READ}:{{"path":"b.txt"}}]"#),
        )
        .unwrap();
    until_phase(&mut events, second, AgentRunPhase::Waiting).await;

    let all = rig.mock.requests();
    let of_second = owned_by(&all, "BBBB-2222");
    assert_eq!(of_second.len(), 4, "one, one, and two for the tool call");
    // The host's input reached the SDK after the wait.
    assert!(
        of_second[0].last_user_text.contains("BBBB-2222"),
        "{}",
        of_second[0].last_user_text
    );
    // Every turn of every session carries the same host catalog, in the same order.
    let catalog = all[0].body["tools"].clone();
    assert!(
        all.iter().all(|request| request.body["tools"] == catalog),
        "the MCP catalog is the same bytes in the same order on every request"
    );
    // The whole previous input is reused, before and after the wait, and each request keeps
    // what the host owns of the one before it.
    for pair in of_second.windows(2) {
        assert_eq!(broken_continuation(pair[0], pair[1]), None);
        assert_eq!(host_continuity_broken(pair[0], pair[1]), None);
    }
    let of_first = owned_by(&all, "AAAA-1111");
    assert_eq!(of_first.len(), 2);
    assert_eq!(broken_continuation(of_first[0], of_first[1]), None);
    assert_eq!(host_continuity_broken(of_first[0], of_first[1]), None);
    // The host's own words of the session that waited arrive as the host wrote them, and none
    // of them sits in a reminder the comparison leaves out.
    assert_eq!(
        host_messages(of_second[0])[0]["content"][0]["text"],
        opening("BBBB-2222", "bravo")
    );
    for request in &of_second {
        let dropped = dropped_texts(request).join("\n");
        for host_text in ["BBBB-2222", "bravo again", "contents of b.txt"] {
            assert!(!dropped.contains(host_text), "{host_text} in {dropped}");
        }
    }
    // The tool call ran once; the call, its result in the next request and the result the
    // host received carry the ID the mock issued for it.
    assert_eq!(
        rig.executed.calls(),
        [(READ.to_owned(), serde_json::json!({"path":"b.txt"}))]
    );
    let position = all
        .iter()
        .position(|request| std::ptr::eq(request, of_second[2]))
        .expect("the request is one of those recorded");
    let issued = format!("toolu_mock{}a", position + 1);
    let ids = message_ids(of_second[3]);
    let id_of = |kind: &str| -> Vec<&String> {
        ids.iter()
            .filter(|(seen, _)| seen == kind)
            .map(|(_, id)| id)
            .collect()
    };
    assert_eq!(id_of("assistant:tool_use"), [&issued]);
    assert_eq!(id_of("user:tool_result"), [&issued]);
    let results = &of_second[3].tool_results;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, issued);
    assert!(!results[0].is_error);

    for run in [first, second] {
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    }
    rig.settle().await;
}

/// What the run's error phase said (the reason the lead and the user see).
fn error_reason(events: &[event_bus::Event]) -> String {
    events
        .iter()
        .find_map(|event| match &event.kind {
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                to: AgentRunPhase::Error,
                reason,
                ..
            }) => reason.clone(),
            _ => None,
        })
        .expect("the run ended in the error phase")
}

fn resident_limit(limit: u32) -> impl FnOnce(&mut config::Config) {
    move |config| {
        let Some(config::ProviderBackendConfig::AgentSdk {
            max_resident_sessions,
            ..
        }) = &mut config.providers.get_mut(PROFILE).unwrap().backend
        else {
            panic!("the profile is an agent-sdk profile");
        };
        *max_resident_sessions = std::num::NonZeroU32::new(limit);
    }
}

// Given: `max_resident_sessions = 2` and two chats whose sessions wait for input
// When: a third chat asks for a session, then one of the two is stopped and the third asks again
// Then: the third ends in the error phase with the numbers and how to go on, before anything of
//       it started (no process, nothing at the upstream); the two sessions are neither stopped
//       nor treated as idle and still answer their next input in the same sessions; once the
//       stopped run's tree is gone, the third starts
#[tokio::test(flavor = "multi_thread")]
async fn a_full_table_of_resident_sessions_refuses_only_a_new_one_and_gives_the_place_back() {
    use providers::provider::claude_agent_sdk::resident_trees;
    let rig = Rig::start_configured(resident_limit(2))
        .await
        .with_storage();
    let mut events = rig.bus.subscribe();
    let first = rig.chat("sdk-resident-a", &opening("AAAA-1111", "alpha"));
    let second = rig.chat("sdk-resident-b", &opening("BBBB-2222", "bravo"));
    all_waiting(&mut events, &[first, second]).await;
    assert_eq!(resident_trees(), 2, "both input waits are counted");
    let (requests, spawned) = (
        rig.mock.requests().len(),
        rig.ledger.child_stats().registered,
    );
    let members: Vec<u32> = rig.children().iter().map(|process| process.pid).collect();

    let third = rig.chat("sdk-resident-c", &opening("CCCC-3333", "charlie"));
    let mut reasons = rig.bus.subscribe();
    assert_eq!(rig.finish(third).await, AgentRunPhase::Error);
    let reason = error_reason(&reasons.drain_pending_snapshot());
    for needle in [
        "2 of 2 resident SDK sessions",
        "max_resident_sessions",
        "finish or cancel another SDK run",
    ] {
        assert!(reason.contains(needle), "{needle:?} not in {reason:?}");
    }
    assert_eq!(
        rig.mock.requests().len(),
        requests,
        "nothing reached the upstream"
    );
    assert_eq!(
        rig.ledger.child_stats().registered,
        spawned,
        "no process was started for the refused run"
    );
    assert_eq!(resident_trees(), 2);

    // The waiting sessions are still the runs' own: a follow-up needs no new process.
    for run in [first, second] {
        rig.runtime.send_message(run, "again".into()).unwrap();
    }
    all_waiting(&mut events, &[first, second]).await;
    assert_eq!(rig.ledger.child_stats().registered, spawned);
    let alive: Vec<u32> = rig.children().iter().map(|process| process.pid).collect();
    assert_eq!(alive, members, "no running session was stopped or replaced");

    rig.runtime
        .stop(first, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, first, AgentRunPhase::Stopped).await;
    providers::provider::claude_agent_sdk::wait_retired().await;
    assert_eq!(resident_trees(), 1, "the stopped run's place came back");
    let again = rig.chat("sdk-resident-d", &opening("DDDD-4444", "delta"));
    until_phase(&mut events, again, AgentRunPhase::Waiting).await;
    assert_eq!(resident_trees(), 2);

    for run in [second, again] {
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    }
    rig.settle().await;
    assert_eq!(
        resident_trees(),
        0,
        "nothing is counted once every session is gone"
    );
}

// Given: `max_resident_sessions = 2` and four chats that ask for a session at the same time
// When: they race for the places
// Then: exactly two get a session and wait for input, and exactly two end in the error phase
//       with the limit's reason; the count never exceeds two
#[tokio::test(flavor = "multi_thread")]
async fn chats_racing_for_resident_places_never_pass_the_limit() {
    use providers::provider::claude_agent_sdk::resident_trees;
    let rig = Rig::start_configured(resident_limit(2))
        .await
        .with_storage();
    let mut events = rig.bus.subscribe();
    let runs: Vec<RunId> = (0..4)
        .map(|n| {
            rig.chat(
                &format!("sdk-race-{n}"),
                &opening(&format!("RACE-{n}"), "race"),
            )
        })
        .collect();
    let mut settled = BTreeSet::new();
    let (mut waiting, mut refused) = (Vec::new(), Vec::new());
    while settled.len() < runs.len() {
        let event = events.recv().await.expect("the bus stays open");
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            reason,
            ..
        }) = &event.kind
            && let Some(run) = runs.iter().find(|run| &run.to_string() == run_id)
        {
            match to {
                AgentRunPhase::Waiting if settled.insert(run.to_string()) => waiting.push(*run),
                AgentRunPhase::Error if settled.insert(run.to_string()) => {
                    let reason = reason.clone().unwrap_or_default();
                    assert!(reason.contains("of 2 resident SDK sessions"), "{reason}");
                    refused.push(*run);
                }
                _ => {}
            }
        }
    }
    assert_eq!((waiting.len(), refused.len()), (2, 2));
    assert_eq!(resident_trees(), 2);
    for run in waiting {
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    }
    rig.settle().await;
    assert_eq!(resident_trees(), 0);
}

// Given: two agent-sdk profiles, A naming `max_resident_sessions = 2` and B leaving it out
// When: a chat on A and a chat on B hold the two places, and a third chat starts on B and
//       another on A
// Then: both are refused with the one limit of 2 (B does not fall back to the default of 10):
//       the sessions are counted over the whole core, whichever profile starts one
#[tokio::test(flavor = "multi_thread")]
async fn the_limit_one_profile_names_applies_to_a_profile_that_leaves_it_out() {
    use providers::provider::claude_agent_sdk::resident_trees;
    const OTHER: &str = "claude-b";
    let rig = Rig::start_configured(|config| {
        resident_limit(2)(config);
        let mut other = config.providers[PROFILE].clone();
        let Some(config::ProviderBackendConfig::AgentSdk {
            max_resident_sessions,
            ..
        }) = &mut other.backend
        else {
            panic!("the profile is an agent-sdk profile");
        };
        *max_resident_sessions = None;
        config.providers.insert(OTHER.into(), other);
    })
    .await
    .with_storage();
    let mut events = rig.bus.subscribe();
    let on = |profile: &str, name: &str, prompt: &str| {
        rig.runtime
            .delegate_chat(
                name,
                runtime::Role::Worker,
                prompt.to_owned(),
                runtime::RunConfig {
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    model_preference: Some(runtime::ModelPreference {
                        profile: profile.into(),
                        model: Some(MODEL.into()),
                        reasoning_effort: None,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    }),
                    ..Default::default()
                },
            )
            .expect("the chat starts")
    };
    let first = on(PROFILE, "sdk-profile-a", &opening("AAAA-1111", "alpha"));
    let second = on(OTHER, "sdk-profile-b", &opening("BBBB-2222", "bravo"));
    all_waiting(&mut events, &[first, second]).await;
    assert_eq!(resident_trees(), 2);

    for (profile, name) in [(OTHER, "sdk-profile-b2"), (PROFILE, "sdk-profile-a2")] {
        let mut reasons = rig.bus.subscribe();
        let refused = on(profile, name, &opening("CCCC-3333", "charlie"));
        assert_eq!(rig.finish(refused).await, AgentRunPhase::Error, "{profile}");
        let reason = error_reason(&reasons.drain_pending_snapshot());
        assert!(reason.contains("2 of 2 resident SDK sessions"), "{reason}");
    }
    assert_eq!(resident_trees(), 2);

    for run in [first, second] {
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    }
    rig.settle().await;
}

// Given: `max_resident_sessions = 2` and a chat that waited for input and whose core stopped for
//        a restart, so that its next input resumes it on a session started afresh
// When: before that input the configuration is reloaded with `max_resident_sessions = 1` (the
//       core's own application of a reloaded configuration), another run takes the one place,
//       and then the restored chat gets its input
// Then: the resume is refused under the limit in force now, "1 of 1", before any process starts:
//       it is not admitted under the 2 it was composed with; the holder's session is untouched
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_run_is_admitted_under_the_limit_in_force_when_it_asks() {
    use providers::provider::claude_agent_sdk::{max_resident_sessions, resident_trees};
    let rig = Rig::start_configured(resident_limit(2))
        .await
        .with_storage();
    let mut events = rig.bus.subscribe();
    let restored = rig.chat("sdk-restored", &opening("AAAA-1111", "alpha"));
    all_waiting(&mut events, &[restored]).await;
    assert_eq!(max_resident_sessions(), 2);

    providers::provider::claude_agent_sdk::suspend_all().await;
    rig.settle().await;
    assert_eq!(resident_trees(), 0, "the planned stop ended the session");
    assert!(
        rig.copy_of(restored).is_some(),
        "the run's copy stays for the resume"
    );

    let mut reloaded = config_with(sdk_profile_on(
        &rig.mock,
        rig.dir.sockets().join("mock-ca.pem"),
        rig.bundle.clone(),
    ));
    resident_limit(1)(&mut reloaded);
    runtime::apply_resident_session_limit(&reloaded);

    assert_eq!(max_resident_sessions(), 1, "the reload took effect");

    let holder = rig.chat("sdk-holder", &opening("BBBB-2222", "bravo"));
    all_waiting(&mut events, &[holder]).await;
    assert_eq!(resident_trees(), 1);
    let (requests, spawned) = (
        rig.mock.requests().len(),
        rig.ledger.child_stats().registered,
    );

    let mut reasons = rig.bus.subscribe();
    rig.runtime
        .send_message(restored, "after the restart".into())
        .unwrap();
    assert_eq!(rig.finish(restored).await, AgentRunPhase::Error);
    let reason = error_reason(&reasons.drain_pending_snapshot());
    assert!(reason.contains("1 of 1 resident SDK sessions"), "{reason}");
    assert_eq!(
        rig.ledger.child_stats().registered,
        spawned,
        "no SDK tree was started for the restored run"
    );
    assert_eq!(rig.mock.requests().len(), requests);
    assert_eq!(resident_trees(), 1, "the holder's session is untouched");

    rig.runtime
        .stop(holder, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, holder, AgentRunPhase::Stopped).await;
    rig.settle().await;
    assert_eq!(resident_trees(), 0);
}

// Given: a core whose limit on resident SDK sessions is 2
// When: a model and a registry are composed over another configuration that declares 5, as an
//       evaluation run inside the core does (the product composition, `compose_routed_model` and
//       `ProviderCapacity::from_config`)
// Then: the core's limit is still 2: reading a configuration for something else does not change
//       what the core admits
#[tokio::test(flavor = "multi_thread")]
async fn composing_over_another_configuration_does_not_change_the_cores_limit() {
    use providers::provider::claude_agent_sdk::max_resident_sessions;
    let rig = Rig::start_configured(resident_limit(2)).await;
    assert_eq!(max_resident_sessions(), 2);

    let mut evaluation = config_with(sdk_profile_on(
        &rig.mock,
        rig.dir.sockets().join("mock-ca.pem"),
        rig.bundle.clone(),
    ));
    resident_limit(5)(&mut evaluation);
    let _model = compose_model(&evaluation, &rig.bus).expect("the evaluation's model composes");
    let _capacity = runtime::ProviderCapacity::from_config(&evaluation);
    assert_eq!(
        max_resident_sessions(),
        2,
        "the core's limit is the one the core applied"
    );
}
