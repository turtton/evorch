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
