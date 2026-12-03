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

// ---- What the host owns, asserted independently of the SDK's own wire encoding ----

use serde_json::{Value, json};

/// The instructions the host gave the run (the test catalog's baseline and family text).
const HOST_INSTRUCTIONS: &str =
    "You are the worker of the SDK backend E2E.\n\nUse tools and preserve context";

/// Texts the SDK (Claude Code) wraps around the host's own content.
fn sdk_owned(block: &Value) -> bool {
    block["type"] == "text"
        && block["text"]
            .as_str()
            .is_some_and(|text| text.trim_start().starts_with("<system-reminder>"))
}

/// The host-owned content of a message: its role and its blocks without the SDK's own
/// reminders and without `cache_control` placement.
fn host_blocks(message: &Value) -> Value {
    let mut blocks = match &message["content"] {
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        Value::Array(blocks) => blocks.clone(),
        _ => Vec::new(),
    };
    blocks.retain(|block| !sdk_owned(block));
    for block in &mut blocks {
        if let Some(inner) = block.get_mut("content").and_then(Value::as_array_mut) {
            inner.retain(|part| !sdk_owned(part));
        }
    }
    let mut value = Value::Array(blocks);
    strip_cache_control(&mut value);
    json!({"role": message["role"], "content": value})
}

fn strip_cache_control(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("cache_control");
            map.values_mut().for_each(strip_cache_control);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_cache_control),
        _ => {}
    }
}

fn host_messages(request: &Recorded) -> Vec<Value> {
    request.body["messages"]
        .as_array()
        .map(|messages| messages.iter().map(host_blocks).collect())
        .unwrap_or_default()
}

fn instruction_blocks(request: &Recorded) -> Vec<String> {
    request.body["system"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .filter(|text| text.contains("You are the worker of the SDK backend E2E."))
        .map(str::to_owned)
        .collect()
}

fn catalog(request: &Recorded) -> Vec<Value> {
    request.body["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Why `next` does not keep what the host owns of `previous`, if it does not: the
/// instructions, the ordered tool catalog with its schemas, and every earlier message
/// (user text, assistant calls, tool results with call IDs) as a prefix.
fn host_continuity_broken(previous: &Recorded, next: &Recorded) -> Option<String> {
    if instruction_blocks(previous) != [HOST_INSTRUCTIONS]
        || instruction_blocks(next) != [HOST_INSTRUCTIONS]
    {
        return Some("the host's instructions are not carried exactly once, unchanged".into());
    }
    if catalog(previous) != catalog(next) {
        return Some("the tool catalog (schemas, descriptions or order) changed".into());
    }
    let (before, after) = (host_messages(previous), host_messages(next));
    if after.len() <= before.len() || after[..before.len()] != before[..] {
        return Some("an earlier message is not the same prefix of the next request".into());
    }
    None
}

fn message_ids(request: &Recorded) -> Vec<(String, String)> {
    host_messages(request)
        .iter()
        .flat_map(|message| {
            let role = message["role"].as_str().unwrap().to_owned();
            message["content"]
                .as_array()
                .unwrap()
                .iter()
                .map(|block| {
                    let id = block["tool_use_id"]
                        .as_str()
                        .or_else(|| block["id"].as_str())
                        .unwrap_or_default()
                        .to_owned();
                    (format!("{role}:{}", block["type"].as_str().unwrap()), id)
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

// Given: a chat whose first turn calls a host tool and which then gets a normal
// follow-up
// When: the three requests the Claude Code process really sent are inspected
// Then, independently of the SDK's own encoding: the host's instructions are carried
// unchanged; the catalog is the host's tools in the same order with the host's schema
// and description; roles, texts, the call and its result (same ID) are as the host
// recorded them; and the request after the tool result keeps every earlier message,
// the past result included, as an unchanged prefix.
#[tokio::test(flavor = "multi_thread")]
async fn the_host_owned_input_survives_a_tool_result_and_the_normal_turn_after_it() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat(
        "sdk-host-owned",
        &format!(r#"go [call-tool:{READ}:{{"path":"a.txt"}}]"#),
    );
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(run, "second question".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(
        requests.len(),
        3,
        "call, step after the result, normal turn"
    );
    assert_eq!(rig.executed.count(), 1);

    // The catalog: only the host's tools, sorted as the host orders them, the same in
    // every request, and the host's own schema and description for its tools.
    let names = |request: &Recorded| request.tools.clone();
    assert!(
        names(&requests[0])
            .iter()
            .all(|n| n.starts_with("mcp__evorch__"))
    );
    let mut sorted = names(&requests[0]);
    sorted.sort();
    assert_eq!(names(&requests[0]), sorted, "the host's order");
    for request in &requests {
        assert_eq!(names(request), names(&requests[0]));
        for name in [READ, SHOT, BIG, FAIL] {
            let tool = catalog(request)
                .into_iter()
                .find(|tool| tool["name"] == format!("mcp__evorch__{name}"))
                .unwrap_or_else(|| panic!("{name} is in the catalog"));
            assert_eq!(tool["description"], HOST_TOOL_DESCRIPTION);
            assert_eq!(tool["input_schema"], host_tool_schema());
        }
    }

    // The conversation as the host recorded it.
    let ids = message_ids(&requests[2]);
    let expected = [
        ("user:text", ""),
        ("assistant:tool_use", "toolu_mock1a"),
        ("user:tool_result", "toolu_mock1a"),
        ("assistant:text", ""),
        ("user:text", ""),
    ];
    assert_eq!(
        ids,
        expected.map(|(kind, id)| (kind.to_owned(), id.to_owned()))
    );
    let messages = host_messages(&requests[2]);
    assert_eq!(
        messages[0]["content"][0]["text"],
        r#"go [call-tool:read:{"path":"a.txt"}]"#
    );
    assert_eq!(messages[1]["content"][0]["name"], "mcp__evorch__read");
    assert_eq!(messages[1]["content"][0]["input"], json!({"path": "a.txt"}));
    assert!(
        !messages[2]["content"][0]["is_error"]
            .as_bool()
            .unwrap_or(false)
    );
    assert_eq!(
        messages[2]["content"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .trim_end(),
        "contents of a.txt"
    );
    assert_eq!(
        messages[3]["content"][0]["text"],
        "Mock done after tool results"
    );
    assert_eq!(messages[4]["content"][0]["text"], "second question");

    // The continuation contract: each request keeps what the host owns of the one
    // before it, and the cache covers the previous input.
    for pair in requests.windows(2) {
        assert_eq!(host_continuity_broken(&pair[0], &pair[1]), None);
        assert_eq!(broken_continuation(&pair[0], &pair[1]), None);
    }

    // The oracle is not vacuous: each way a host could break its own prefix is caught on
    // these real requests.
    let (previous, next) = (&requests[1], &requests[2]);
    let mutate = |change: &dyn Fn(&mut Value)| {
        let mut broken = next.clone();
        change(&mut broken.body);
        host_continuity_broken(previous, &broken)
    };
    assert!(
        mutate(
            &|body| body["messages"][2]["content"][0]["content"][0]["text"] = json!("rewritten")
        )
        .is_some(),
        "a past tool result rewritten"
    );
    assert!(
        mutate(&|body| body["tools"].as_array_mut().unwrap().reverse()).is_some(),
        "the catalog reordered"
    );
    assert!(
        mutate(&|body| body["tools"][0]["input_schema"] = json!({"type": "object"})).is_some(),
        "a schema changed"
    );
    assert!(
        mutate(&|body| body["system"][2]["text"] = json!("other instructions")).is_some(),
        "the instructions changed"
    );
    assert!(
        mutate(&|body| body["messages"][0]["role"] = json!("assistant")).is_some(),
        "a past role changed"
    );
    assert!(
        mutate(&|body| body["messages"][1]["content"][0]["id"] = json!("toolu_other")).is_some(),
        "a past call ID changed"
    );
    assert!(
        mutate(&|body| {
            // Flattening the history into one message, as a re-seed would.
            let all = body["messages"].to_string();
            body["messages"] = json!([{"role": "user", "content": all}]);
        })
        .is_some(),
        "the history flattened"
    );

    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}
