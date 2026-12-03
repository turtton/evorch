//! Cache contract of the `agent-sdk` backend (ADR 0048 §3, PR 1B-a), through the real
//! routing factory, runtime and agent loop, the pinned bundle in the product sandbox,
//! and a loopback mock whose cache is derived from the bytes it receives.
//!
//! What the SDK owns (its preamble, billing header, wire encoding, `cache_control`
//! placement) is not compared byte for byte. What the host owns is: the instructions,
//! the ordered tool catalog, and the conversation, which only grows on a normal turn.
//! A follow-up must therefore hit the cache for the whole of the previous turn's input
//! within a counting tolerance; a hit on the shared preamble and catalog alone is not
//! enough. Every other backend keeps its full wire-prefix gate elsewhere.
#![cfg(target_os = "linux")]
mod claude_agent_sdk_support;

use claude_agent_sdk_support::mock::{BYTES_PER_TOKEN, Recorded};
use claude_agent_sdk_support::*;
use event_bus::AgentRunPhase;

/// The counting tolerance of ADR 0048: a follow-up may read this many tokens less than
/// the previous turn's whole input. The mock counts one token per `BYTES_PER_TOKEN`
/// bytes of input, so the tolerance is stated in the same unit.
const TOLERANCE_TOKENS: usize = 32;

/// Why `next` is not a cache-preserving continuation of `previous`, if it is not.
fn broken_continuation(previous: &Recorded, next: &Recorded) -> Option<String> {
    let allowed = TOLERANCE_TOKENS * BYTES_PER_TOKEN;
    if next.cached_bytes + allowed >= previous.prompt_bytes {
        return None;
    }
    Some(format!(
        "the follow-up reused {} of the previous turn's {} input bytes (tolerance {allowed})",
        next.cached_bytes, previous.prompt_bytes
    ))
}

/// A long text both sessions share after their own identifier, so that what a session
/// adds on top of the preamble is far over the tolerance.
fn opening(identifier: &str, topic: &str) -> String {
    format!(
        "{identifier} {topic}. {}",
        "A harmless shared paragraph. ".repeat(100)
    )
}

fn tools_of(request: &Recorded) -> serde_json::Value {
    request.body["tools"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_followup_in_a_chat_reuses_the_whole_previous_input() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-cache", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    for follow_up in ["second question", "third question"] {
        rig.runtime.send_message(run, follow_up.into()).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    }
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 3);
    for pair in requests.windows(2) {
        assert_eq!(broken_continuation(&pair[0], &pair[1]), None);
        // The host-owned catalog is the same bytes in the same order every turn.
        assert_eq!(tools_of(&pair[0]), tools_of(&pair[1]));
        assert!(pair[1].message_count > pair[0].message_count);
    }
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_step_after_a_tool_result_reuses_the_whole_previous_input() {
    let rig = Rig::start().await;
    let run = rig.spawn(&format!(r#"go [call-tool:{READ}:{{"path":"a.txt"}}]"#));
    assert_eq!(rig.finish(run).await, AgentRunPhase::Done);
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(broken_continuation(&requests[0], &requests[1]), None);
    assert_eq!(tools_of(&requests[0]), tools_of(&requests[1]));
    rig.settle().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_independent_sessions_each_reuse_their_own_previous_input() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    // Equal-length, distinct identifiers at the front of each session's first input.
    let first = rig.chat("sdk-cache-a", &opening("AAAA-1111", "alpha"));
    until_phase(&mut events, first, AgentRunPhase::Waiting).await;
    let second = rig.chat("sdk-cache-b", &opening("BBBB-2222", "bravo"));
    until_phase(&mut events, second, AgentRunPhase::Waiting).await;
    let opening = rig.mock.requests();
    assert_eq!(opening.len(), 2);

    for (run, text) in [(first, "alpha again"), (second, "bravo again")] {
        rig.runtime.send_message(run, text.into()).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    }
    let all = rig.mock.requests();
    assert_eq!(all.len(), 4);
    // A request belongs to the session whose first user text it carries.
    let owner = |request: &Recorded| {
        let text = request.body["messages"].to_string();
        if text.contains("AAAA-1111") { 'a' } else { 'b' }
    };
    let of = |who: char| all.iter().filter(|r| owner(r) == who).collect::<Vec<_>>();
    for who in ['a', 'b'] {
        let turns = of(who);
        assert_eq!(turns.len(), 2, "session {who}");
        assert_eq!(
            broken_continuation(turns[0], turns[1]),
            None,
            "session {who}"
        );
    }

    for run in [first, second] {
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    }
    rig.settle().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hit_on_the_shared_preamble_and_catalog_alone_does_not_pass() {
    // The oracle must not be satisfiable by what every session shares: the opening
    // request of one session is not a continuation of the opening request of another,
    // although both carry the same instructions, SDK preamble and tool catalog.
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let first = rig.chat("sdk-shared-a", &opening("AAAA-1111", "alpha"));
    until_phase(&mut events, first, AgentRunPhase::Waiting).await;
    let second = rig.chat("sdk-shared-b", &opening("BBBB-2222", "bravo"));
    until_phase(&mut events, second, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].cached_bytes > 0,
        "the second session did hit the shared preamble"
    );
    assert!(
        broken_continuation(&requests[0], &requests[1]).is_some(),
        "the shared part alone must not satisfy the follow-up contract"
    );
    for run in [first, second] {
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    }
    rig.settle().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cache_that_misses_the_previous_turn_fails_the_contract() {
    // A synthetic request pair at the tolerance boundary pins the arithmetic: one
    // token under the tolerance passes, one byte past it fails.
    let record = |prompt_bytes, cached_bytes| Recorded {
        tools: Vec::new(),
        model: String::new(),
        message_count: 0,
        tool_results: Vec::new(),
        last_is_tool_result: false,
        last_user_text: String::new(),
        body: serde_json::Value::Null,
        prompt_bytes,
        cached_bytes,
    };
    let allowed = TOLERANCE_TOKENS * BYTES_PER_TOKEN;
    let previous = record(10_000, 0);
    assert_eq!(
        broken_continuation(&previous, &record(10_500, 10_000 - allowed)),
        None
    );
    assert!(broken_continuation(&previous, &record(10_500, 10_000 - allowed - 1)).is_some());
    assert!(broken_continuation(&previous, &record(10_500, 0)).is_some());
}
