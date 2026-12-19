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

/// The call the mock issued in answer to `asked` is the one the next request `answered` carries
/// as the assistant's `tool_use` and as the user's `tool_result`, and the result the mock received
/// from the host names that ID, once and without an error (`all` is every request it recorded).
fn assert_call_and_result_paired(all: &[Recorded], asked: &Recorded, answered: &Recorded) {
    let position = all
        .iter()
        .position(|request| std::ptr::eq(request, asked))
        .expect("the request is one of those recorded");
    let issued = format!("toolu_mock{}a", position + 1);
    let ids = message_ids(answered);
    let id_of = |kind: &str| -> Vec<&String> {
        ids.iter()
            .filter(|(seen, _)| seen == kind)
            .map(|(_, id)| id)
            .collect()
    };
    assert_eq!(id_of("assistant:tool_use"), [&issued]);
    assert_eq!(id_of("user:tool_result"), [&issued]);
    let results = &answered.tool_results;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, issued);
    assert!(!results[0].is_error);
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
    assert_call_and_result_paired(&all, of_second[2], of_second[3]);

    for run in [first, second] {
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    }
    rig.settle().await;
}

/// Reads the bus until `run` waits on the profile's request limit.
async fn until_waiting_on_capacity(events: &mut event_bus::EventReceiver, rig: &Rig, run: RunId) {
    loop {
        events.recv().await.expect("the bus stays open");
        let waiting = rig.runtime.list_agents().into_iter().any(|agent| {
            agent.run_id == run && agent.waiting == Some(WaitingObservation::ProviderCapacity)
        });
        if waiting {
            return;
        }
    }
}

// Given: an SDK profile (SDK-capable by its configuration) with a limit of one slot, which run A
// holds (its request is held at the SDK's upstream); run B has a follow-up waiting for it and run
// C then starts and waits too.
// When: the held request is released and the slot is returned.
// Then: nothing of B or C was sent while they waited, then the requests reach the provider in the
// order they began to wait, B's follow-up and then C's first request, and both runs finish their
// turn, whichever of the two reports first.
#[tokio::test(flavor = "multi_thread")]
async fn requests_waiting_on_an_sdk_capable_profile_reach_the_provider_in_arrival_order() {
    use event_bus::{EventKind, LifecycleEvent};
    let one_slot = |config: &mut config::Config| {
        config
            .providers
            .get_mut(PROFILE)
            .unwrap()
            .max_concurrent_requests = std::num::NonZeroU32::new(1);
    };
    let rig = Rig::start_configured(one_slot).await.with_storage();
    let mut events = rig.bus.subscribe();

    let run_b = rig.chat("sdk-fifo-b", &opening("BBBB-2222", "bravo"));
    until_phase(&mut events, run_b, AgentRunPhase::Waiting).await;

    // Run A's next request is held at the mock and keeps the only slot.
    let run_a = rig.chat("sdk-fifo-a", &opening("AAAA-1111", "alpha"));
    until_phase(&mut events, run_a, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(run_a, "alpha again [hold]".into())
        .unwrap();
    rig.mock.wait_requests(3).await;
    let before = rig.mock.requests().len();

    rig.runtime
        .send_message(run_b, "B-AFTER-WAIT".into())
        .unwrap();
    until_waiting_on_capacity(&mut events, &rig, run_b).await;
    let run_c = rig.chat("sdk-fifo-c", &opening("CCCC-3333", "charlie"));
    until_waiting_on_capacity(&mut events, &rig, run_c).await;
    assert_eq!(
        rig.mock.requests().len(),
        before,
        "nothing is sent while the profile is full"
    );

    rig.mock.release();
    let ids = [run_a, run_b, run_c].map(|run| run.to_string());
    let mut done = [false; 3];
    while !done.iter().all(|done| *done) {
        let event = events.recv().await.expect("the bus stays open");
        let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            &event.kind
        else {
            continue;
        };
        let Some(index) = ids.iter().position(|id| id == &run_id.to_string()) else {
            continue;
        };
        match to {
            AgentRunPhase::Waiting => done[index] = true,
            AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped => {
                panic!("run {run_id} ended instead of finishing its turn: {event:?}")
            }
            _ => {}
        }
    }

    let requests = rig.mock.requests();
    assert_eq!(requests.len(), before + 2);
    let first_of = |needle: &str| {
        requests
            .iter()
            .position(|request| request.body["messages"].to_string().contains(needle))
            .unwrap_or_else(|| panic!("no request carries {needle}"))
    };
    let b_follow_up = requests
        .iter()
        .position(|request| request.last_user_text.contains("B-AFTER-WAIT"))
        .expect("B's follow-up reached the provider");
    assert!(
        b_follow_up < first_of("CCCC-3333"),
        "the first request after the slot returned is B's follow-up, then C's first request"
    );
    assert!(b_follow_up >= before);

    for run in [run_a, run_b, run_c] {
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

/// Reads the bus until `ready` holds for the run's entry in `list_agents`.
async fn until_agent(
    rig: &Rig,
    events: &mut event_bus::EventReceiver,
    run: RunId,
    ready: impl Fn(&runtime::AgentSummary) -> bool,
) {
    loop {
        if rig
            .runtime
            .list_agents()
            .iter()
            .any(|agent| agent.run_id == run && ready(agent))
        {
            return;
        }
        events.recv().await.expect("the bus stays open");
    }
}

/// Reads the bus until `run` is shown queued for a resident place (`Running` + `ResidentSession`).
async fn until_queued(rig: &Rig, events: &mut event_bus::EventReceiver, run: RunId) {
    until_agent(rig, events, run, |agent| {
        agent.phase == AgentRunPhase::Running
            && agent.waiting == Some(WaitingObservation::ResidentSession)
    })
    .await;
}

/// Reads the bus until `run` waits for input with its session started.
async fn until_idle(rig: &Rig, events: &mut event_bus::EventReceiver, run: RunId) {
    until_agent(rig, events, run, |agent| {
        agent.phase == AgentRunPhase::Waiting
    })
    .await;
}

/// The runs of `runs` that wait for input now, and those queued for a place.
fn split(rig: &Rig, runs: &[RunId]) -> (Vec<RunId>, Vec<RunId>) {
    let agents = rig.runtime.list_agents();
    let of = |wanted: &dyn Fn(&runtime::AgentSummary) -> bool| -> Vec<RunId> {
        runs.iter()
            .copied()
            .filter(|run| {
                agents
                    .iter()
                    .any(|agent| agent.run_id == *run && wanted(agent))
            })
            .collect()
    };
    (
        of(&|agent| agent.phase == AgentRunPhase::Waiting),
        of(&|agent| agent.waiting == Some(WaitingObservation::ResidentSession)),
    )
}

// Given: `max_resident_sessions = 2` and two chats whose sessions wait for input
// When: a third chat asks for a session, then one of the two is stopped
// Then: the third waits in line, shown as `Running` queued for a resident place, before anything
//       of it started (no process, nothing at the upstream); the two sessions are neither stopped
//       nor treated as idle and still answer their next input in the same sessions; once the
//       stopped run's tree is gone, the third starts and waits for input, and the count never
//       passes two
#[tokio::test(flavor = "multi_thread")]
async fn a_full_table_of_resident_sessions_queues_a_new_one_and_gives_it_the_freed_place() {
    use providers::provider::claude_agent_sdk::{resident_trees, resident_waiting};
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
    until_queued(&rig, &mut events, third).await;
    assert!(resident_waiting(&third.to_string()));
    assert_eq!(
        rig.mock.requests().len(),
        requests,
        "nothing reached the upstream"
    );
    assert_eq!(
        rig.ledger.child_stats().registered,
        spawned,
        "no process was started for the waiting run"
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
    assert!(resident_waiting(&third.to_string()), "still waiting");

    rig.runtime
        .stop(first, runtime::StopScope::SelfOnly)
        .unwrap();
    until_idle(&rig, &mut events, third).await;
    assert!(!resident_waiting(&third.to_string()));
    assert!(resident_trees() <= 2);
    assert_eq!(owned_by(&rig.mock.requests(), "CCCC-3333").len(), 1);

    for run in [second, third] {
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
// When: they race for the places, and then the two that hold places are stopped
// Then: exactly two get a session and wait for input and two wait in line, none ends in the
//       error phase, and the count never exceeds two; the two in line then get their sessions
#[tokio::test(flavor = "multi_thread")]
async fn chats_racing_for_resident_places_queue_and_never_pass_the_limit() {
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
    let (holders, queued) = loop {
        assert!(resident_trees() <= 2);
        let (idle, queued) = split(&rig, &runs);
        if idle.len() == 2 && queued.len() == 2 {
            break (idle, queued);
        }
        events.recv().await.expect("the bus stays open");
    };
    assert_eq!(resident_trees(), 2);
    assert!(
        rig.runtime
            .list_agents()
            .iter()
            .all(|agent| agent.phase != AgentRunPhase::Error),
        "nobody was refused"
    );

    for run in &holders {
        rig.runtime
            .stop(*run, runtime::StopScope::SelfOnly)
            .unwrap();
    }
    for run in &queued {
        until_idle(&rig, &mut events, *run).await;
        assert!(resident_trees() <= 2);
    }
    for run in queued {
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    }
    rig.settle().await;
    assert_eq!(resident_trees(), 0);
}

// Given: two agent-sdk profiles, A naming `max_resident_sessions = 2` and B leaving it out
// When: a chat on A and a chat on B hold the two places, and a third chat starts on B and
//       another on A
// Then: both wait in one line under the one limit of 2 (B does not fall back to the default of
//       10): the sessions are counted over the whole core, whichever profile starts one, and
//       the waiting chats start in the order they asked once places are free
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

    let third = on(OTHER, "sdk-profile-b2", &opening("CCCC-3333", "charlie"));
    until_queued(&rig, &mut events, third).await;
    let fourth = on(PROFILE, "sdk-profile-a2", &opening("DDDD-4444", "delta"));
    until_queued(&rig, &mut events, fourth).await;
    assert_eq!(resident_trees(), 2);

    // One place is freed: the chat that asked first gets it, the other still waits.
    rig.runtime
        .stop(first, runtime::StopScope::SelfOnly)
        .unwrap();
    until_idle(&rig, &mut events, third).await;
    assert!(
        rig.runtime
            .list_agents()
            .iter()
            .any(|agent| agent.run_id == fourth
                && agent.waiting == Some(WaitingObservation::ResidentSession)),
        "the later chat is still in line"
    );
    rig.runtime
        .stop(second, runtime::StopScope::SelfOnly)
        .unwrap();
    until_idle(&rig, &mut events, fourth).await;
    assert!(resident_trees() <= 2);

    for run in [third, fourth] {
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    }
    rig.settle().await;
}

// Given: `max_resident_sessions = 2` and a chat that waited for input and whose core stopped for
//        a restart, so that its next input resumes it on a session started afresh
// When: before that input the configuration is reloaded with `max_resident_sessions = 1` (the
//       core's own application of a reloaded configuration), another run takes the one place,
//       and then the restored chat gets its input; the stall is then triggered
// Then: the resume waits in line under the limit in force now, before any process starts, and
//       while it waits and when it stalls, what the run stored (its input, binding and copy) is
//       what it was; it then ends in the error phase with the stall's headline, and the holder's
//       session is untouched
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_run_waits_under_the_limit_in_force_when_it_asks_and_a_stall_changes_nothing() {
    use providers::provider::claude_agent_sdk::{
        expire_resident_waits_for_tests, max_resident_sessions, resident_trees,
    };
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
    let copy = rig
        .copy_of(restored)
        .expect("the run's copy stays for the resume");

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
    let stored = |intents: &[runtime::quiesce::ResumeIntent]| {
        intents
            .iter()
            .find(|intent| intent.run_id == restored)
            .and_then(|intent| intent.provider_input.clone())
    };
    let before = stored(&rig.runtime.resume_intents().unwrap())
        .expect("the restored run stored the input it last sent");
    assert!(!before.request.messages.is_empty());
    let copy_files = || std::fs::read_dir(&copy).map(|dir| dir.count()).ok();
    let copy_before = copy_files();

    let mut reasons = rig.bus.subscribe();
    rig.runtime
        .send_message(restored, "after the restart".into())
        .unwrap();
    until_queued(&rig, &mut events, restored).await;
    assert_eq!(
        rig.ledger.child_stats().registered,
        spawned,
        "no SDK tree was started for the waiting run"
    );
    assert_eq!(rig.mock.requests().len(), requests);
    assert_eq!(resident_trees(), 1, "the holder's session is untouched");
    assert_eq!(
        stored(&rig.runtime.resume_intents().unwrap()),
        Some(before.clone()),
        "while it waits, the stored input is what it was"
    );
    assert_eq!(copy_files(), copy_before, "and so is the copy");

    expire_resident_waits_for_tests();
    assert_eq!(rig.finish(restored).await, AgentRunPhase::Error);
    let reason = error_reason(&reasons.drain_pending_snapshot());
    for needle in [
        "SDK session table full 30 min (1/1, 1 waiting)",
        "max_resident_sessions",
    ] {
        assert!(reason.contains(needle), "{needle:?} not in {reason:?}");
    }
    assert_eq!(rig.mock.requests().len(), requests, "nothing was sent");
    assert_eq!(rig.ledger.child_stats().registered, spawned);
    // The run ended in the error phase: what it stored is the input it last sent, without the
    // messages, which the terminal snapshot keeps.
    let mut expected = before;
    expected.request.messages.clear();
    let after = stored(&rig.runtime.resume_intents().unwrap())
        .expect("the stored input survives the stall");
    assert_eq!(after, expected, "the stall changed nothing the run stored");
    assert_eq!(resident_trees(), 1);

    rig.runtime
        .stop(holder, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, holder, AgentRunPhase::Stopped).await;
    rig.settle().await;
    assert_eq!(resident_trees(), 0);
}

// Given: `max_resident_sessions = 1` with a chat holding the place and another waiting in line
// When: the waiting request stalls (the test makes it look at its deadline after it was seen
//       waiting)
// Then: it ends in the error phase with the stall's headline, the numbers and the remedy, as a
//       plain refusal of the request: no failed-request event, no spawned process and nothing at
//       the upstream; the holder keeps its place
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_waits_too_long_ends_with_the_stall_and_sends_nothing() {
    use providers::provider::claude_agent_sdk::{expire_resident_waits_for_tests, resident_trees};
    let rig = Rig::start_configured(resident_limit(1))
        .await
        .with_storage();
    let mut events = rig.bus.subscribe();
    let holder = rig.chat("sdk-holder", &opening("AAAA-1111", "alpha"));
    all_waiting(&mut events, &[holder]).await;
    let (requests, spawned) = (
        rig.mock.requests().len(),
        rig.ledger.child_stats().registered,
    );

    let waiter = rig.chat("sdk-waiter", &opening("BBBB-2222", "bravo"));
    until_queued(&rig, &mut events, waiter).await;
    let mut seen = rig.bus.subscribe();
    expire_resident_waits_for_tests();
    assert_eq!(rig.finish(waiter).await, AgentRunPhase::Error);
    let drained = seen.drain_pending_snapshot();
    let reason = error_reason(&drained);
    for needle in [
        "SDK session table full 30 min (1/1, 1 waiting)",
        "raise max_resident_sessions or end a run",
        "No SDK session was started for this request",
    ] {
        assert!(reason.contains(needle), "{needle:?} not in {reason:?}");
    }
    assert!(
        !drained.iter().any(|event| matches!(
            &event.kind,
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestFailed { .. })
        )),
        "a stall is not a failed provider request"
    );
    assert_eq!(rig.mock.requests().len(), requests);
    assert_eq!(rig.ledger.child_stats().registered, spawned);
    assert_eq!(resident_trees(), 1, "the holder keeps its place");

    rig.runtime
        .stop(holder, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, holder, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

// Given: `max_resident_sessions = 1` and three chats waiting in line behind a holder
// When: the configuration is reloaded with a limit of 3, and then with a limit of 1 again
// Then: raising the limit grants the first two in order (the third still waits); lowering it
//       cancels nothing: the granted sessions stay and the third keeps waiting
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_that_raises_the_limit_grants_the_queue_in_order_and_lowering_cancels_nothing() {
    use providers::provider::claude_agent_sdk::{resident_trees, resident_waiting};
    let rig = Rig::start_configured(resident_limit(1))
        .await
        .with_storage();
    let mut events = rig.bus.subscribe();
    let holder = rig.chat("sdk-holder", &opening("AAAA-1111", "alpha"));
    all_waiting(&mut events, &[holder]).await;
    // Each is started only once the one before it is in line: spawned tasks do not register in
    // the order they were started, and the order of the line is what the test judges.
    let mut queued: Vec<RunId> = Vec::new();
    for (n, identifier) in ["BBBB-2222", "CCCC-3333", "DDDD-4444"].iter().enumerate() {
        let run = rig.chat(&format!("sdk-queued-{n}"), &opening(identifier, "queued"));
        until_queued(&rig, &mut events, run).await;
        queued.push(run);
    }
    let with_limit = |limit: u32| {
        let mut reloaded = config_with(sdk_profile_on(
            &rig.mock,
            rig.dir.sockets().join("mock-ca.pem"),
            rig.bundle.clone(),
        ));
        resident_limit(limit)(&mut reloaded);
        reloaded
    };

    runtime::apply_resident_session_limit(&with_limit(3));
    until_idle(&rig, &mut events, queued[0]).await;
    until_idle(&rig, &mut events, queued[1]).await;
    assert!(
        resident_waiting(&queued[2].to_string()),
        "the third still waits"
    );
    assert_eq!(resident_trees(), 3);

    runtime::apply_resident_session_limit(&with_limit(1));
    assert!(
        resident_waiting(&queued[2].to_string()),
        "nothing was cancelled"
    );
    assert_eq!(resident_trees(), 3, "the granted sessions stay");

    for run in [holder, queued[0], queued[1]] {
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    }
    until_idle(&rig, &mut events, queued[2]).await;
    rig.runtime
        .stop(queued[2], runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, queued[2], AgentRunPhase::Stopped).await;
    rig.settle().await;
    assert_eq!(resident_trees(), 0);
}

// Given: `max_concurrent_requests = 1` and `max_resident_sessions = 1`, a chat holding the
//        resident place whose follow-up is held at the mock (it holds the request slot), and a
//        second chat that needs a session
// When: the second chat queues, the held request is released, and then the first chat is stopped
// Then: the second chat waits for the resident place without taking the request slot, so the
//       held request finishes (no deadlock); once its place is free it takes its request slot
//       and is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_in_line_for_a_resident_place_holds_no_request_slot() {
    let rig = Rig::start_configured(|config| {
        resident_limit(1)(config);
        config
            .providers
            .get_mut(PROFILE)
            .unwrap()
            .max_concurrent_requests = std::num::NonZeroU32::new(1);
    })
    .await
    .with_storage();
    let mut events = rig.bus.subscribe();
    let first = rig.chat("sdk-slot-a", &opening("AAAA-1111", "alpha"));
    until_phase(&mut events, first, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(first, "alpha again [hold]".into())
        .unwrap();
    rig.mock.wait_requests(2).await;

    let second = rig.chat("sdk-slot-b", &opening("BBBB-2222", "bravo"));
    until_queued(&rig, &mut events, second).await;
    assert_eq!(
        rig.mock.requests().len(),
        2,
        "nothing of the waiting chat was sent"
    );

    rig.mock.release();
    until_idle(&rig, &mut events, first).await;
    assert!(
        rig.runtime
            .list_agents()
            .iter()
            .any(|agent| agent.run_id == second
                && agent.waiting == Some(WaitingObservation::ResidentSession)),
        "the second chat still waits for its place, and the first one finished"
    );

    rig.runtime
        .stop(first, runtime::StopScope::SelfOnly)
        .unwrap();
    until_idle(&rig, &mut events, second).await;
    assert_eq!(owned_by(&rig.mock.requests(), "BBBB-2222").len(), 1);

    rig.runtime
        .stop(second, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, second, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

// Given: `max_resident_sessions = 1`, a holder, and a chat that waits in line before its first
//        request
// When: the holder stops and the chat's request is sent, and a follow-up and a turn with a tool
//       call come after
// Then: what the SDK sent after the wait is the host's input and the same MCP catalog in the
//       same order as the holder's, one tool result per call, and each request keeps the whole
//       previous input of its own session (the prefix is reused by the next turn)
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_waited_for_a_resident_place_keeps_its_input_catalog_and_prefix() {
    let rig = Rig::start_configured(resident_limit(1))
        .await
        .with_storage();
    let mut events = rig.bus.subscribe();
    let holder = rig.chat("sdk-holder", &opening("AAAA-1111", "alpha"));
    until_phase(&mut events, holder, AgentRunPhase::Waiting).await;

    let waiter = rig.chat("sdk-waiter", &opening("BBBB-2222", "bravo"));
    until_queued(&rig, &mut events, waiter).await;
    rig.runtime
        .stop(holder, runtime::StopScope::SelfOnly)
        .unwrap();
    until_idle(&rig, &mut events, waiter).await;

    rig.runtime
        .send_message(waiter, "bravo again".into())
        .unwrap();
    until_phase(&mut events, waiter, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(
            waiter,
            format!(r#"go [call-tool:{READ}:{{"path":"b.txt"}}]"#),
        )
        .unwrap();
    until_phase(&mut events, waiter, AgentRunPhase::Waiting).await;

    let all = rig.mock.requests();
    let of_waiter = owned_by(&all, "BBBB-2222");
    assert_eq!(of_waiter.len(), 4, "one, one, and two for the tool call");
    assert!(
        of_waiter[0].last_user_text.contains("BBBB-2222"),
        "{}",
        of_waiter[0].last_user_text
    );
    let catalog = all[0].body["tools"].clone();
    assert!(
        all.iter().all(|request| request.body["tools"] == catalog),
        "the MCP catalog is the same bytes in the same order on every request"
    );
    for pair in of_waiter.windows(2) {
        assert_eq!(broken_continuation(pair[0], pair[1]), None);
        assert_eq!(host_continuity_broken(pair[0], pair[1]), None);
    }
    assert_eq!(
        host_messages(of_waiter[0])[0]["content"][0]["text"],
        opening("BBBB-2222", "bravo")
    );
    assert_call_and_result_paired(&all, of_waiter[2], of_waiter[3]);
    assert_eq!(
        rig.executed.calls(),
        [(READ.to_owned(), serde_json::json!({"path":"b.txt"}))]
    );

    rig.runtime
        .stop(waiter, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, waiter, AgentRunPhase::Stopped).await;
    rig.settle().await;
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

// Given: `max_resident_sessions = 1`, a holder, and a chat that was resumed after its session
//        stopped (its copy is kept) and now waits in line with its next input
// When: a restart quiesce begins, an input is added while the chat is parked and delivered at the
//       next turn, and the quiesce is cancelled
// Then: the chat leaves the line and acknowledges, queues again when the quiesce is cancelled,
//       and once the holder stops its one request carries the earlier prefix, the input that
//       resumed it and the one added while it was parked; the host's continuity holds and the
//       following turn reuses that request's input
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_left_the_line_for_a_restart_keeps_the_prefix_and_the_input_added_meanwhile()
{
    use providers::provider::claude_agent_sdk::{resident_trees, resident_waiting};
    let rig = Rig::start_configured(resident_limit(1))
        .await
        .with_storage();
    let mut events = rig.bus.subscribe();
    let resumed = rig.chat("sdk-resumed", &opening("AAAA-1111", "alpha"));
    all_waiting(&mut events, &[resumed]).await;
    providers::provider::claude_agent_sdk::suspend_all().await;
    rig.settle().await;
    assert!(
        rig.copy_of(resumed).is_some(),
        "the copy stays for the resume"
    );

    let holder = rig.chat("sdk-holder", &opening("BBBB-2222", "bravo"));
    all_waiting(&mut events, &[holder]).await;
    rig.runtime
        .send_message(resumed, "after the stop".into())
        .unwrap();
    until_queued(&rig, &mut events, resumed).await;

    let attempt = rig.runtime.begin_restart_quiesce().unwrap();
    rig.runtime
        .wait_quiesced()
        .await
        .expect("the waiting run acknowledges");
    assert!(
        !resident_waiting(&resumed.to_string()),
        "it left the line for the safe point"
    );
    rig.runtime
        .send_message(resumed, "appended while parked".into())
        .unwrap();
    rig.runtime.deliver_follow_ups_next_turn(resumed).unwrap();
    rig.runtime.cancel_restart_quiesce(&attempt).unwrap();
    until_queued(&rig, &mut events, resumed).await;
    assert_eq!(resident_trees(), 1);
    assert_eq!(
        owned_by(&rig.mock.requests(), "AAAA-1111").len(),
        1,
        "nothing of the resumed chat was sent while it waited"
    );

    rig.runtime
        .stop(holder, runtime::StopScope::SelfOnly)
        .unwrap();
    until_idle(&rig, &mut events, resumed).await;
    let all = rig.mock.requests();
    let of_resumed = owned_by(&all, "AAAA-1111");
    assert_eq!(of_resumed.len(), 2, "its first turn and the resumed one");
    let resumed_text = of_resumed[1].body["messages"].to_string();
    for text in ["after the stop", "appended while parked"] {
        assert!(resumed_text.contains(text), "{text} not sent");
    }
    assert_eq!(host_continuity_broken(of_resumed[0], of_resumed[1]), None);

    rig.runtime
        .send_message(resumed, "one more".into())
        .unwrap();
    until_phase(&mut events, resumed, AgentRunPhase::Waiting).await;
    let all = rig.mock.requests();
    let of_resumed = owned_by(&all, "AAAA-1111");
    assert_eq!(of_resumed.len(), 3);
    assert_eq!(broken_continuation(of_resumed[1], of_resumed[2]), None);
    assert_eq!(host_continuity_broken(of_resumed[1], of_resumed[2]), None);

    rig.runtime
        .stop(resumed, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, resumed, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

// Given: `max_resident_sessions = 1`, a holder, and a chat waiting in line; a restart quiesce
//        begins and the chat leaves the line
// When: while it is parked another request (a ticket the test places in the real table) joins
//       the line, and then the quiesce is cancelled
// Then: the chat asks again behind that request; when the holder stops the earlier request is
//       granted first, and only after it gives its place back is the chat granted; exactly one
//       request of the chat reaches the upstream
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_left_the_line_asks_again_behind_the_one_that_joined_meanwhile() {
    use providers::provider::claude_agent_sdk::{Admission, admit_or_queue, resident_waiting};
    let rig = Rig::start_configured(resident_limit(1))
        .await
        .with_storage();
    let mut events = rig.bus.subscribe();
    let holder = rig.chat("sdk-holder", &opening("AAAA-1111", "alpha"));
    all_waiting(&mut events, &[holder]).await;
    let waiter = rig.chat("sdk-waiter", &opening("BBBB-2222", "bravo"));
    until_queued(&rig, &mut events, waiter).await;

    let attempt = rig.runtime.begin_restart_quiesce().unwrap();
    rig.runtime.wait_quiesced().await.expect("acknowledged");
    assert!(!resident_waiting(&waiter.to_string()), "it left the line");
    let Admission::Queued(mut joined) = admit_or_queue("test-ticket-d") else {
        panic!("the table is full");
    };
    assert!(resident_waiting("test-ticket-d"));
    rig.runtime.cancel_restart_quiesce(&attempt).unwrap();
    until_queued(&rig, &mut events, waiter).await;

    rig.runtime
        .stop(holder, runtime::StopScope::SelfOnly)
        .unwrap();
    let place = joined
        .wait()
        .await
        .expect("the earlier request is granted first");
    assert!(
        resident_waiting(&waiter.to_string()),
        "the chat still waits behind it"
    );
    assert!(owned_by(&rig.mock.requests(), "BBBB-2222").is_empty());
    drop(place);
    until_idle(&rig, &mut events, waiter).await;
    assert_eq!(owned_by(&rig.mock.requests(), "BBBB-2222").len(), 1);

    rig.runtime
        .stop(waiter, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, waiter, AgentRunPhase::Stopped).await;
    rig.settle().await;
}
