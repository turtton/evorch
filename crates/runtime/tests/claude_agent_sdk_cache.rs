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

const REMINDER_OPEN: &str = concat!("<", "system-reminder", ">");
const REMINDER_CLOSE: &str = concat!("</", "system-reminder", ">");
/// How Claude Code introduces a message the user sent while a turn was running, and how
/// it closes it (`--replay-user-messages` surfaces it next to the tool result).
const USER_INPUT_HEAD: &str = "The user sent a new message while you were working:\n";
const USER_INPUT_TAIL: &str = "\n\nThis is how Claude Code surfaces messages the user sends mid-turn — within the running turn, often alongside the next tool result, rather than as a separate conversation turn. Address the message above as you continue this turn.";

/// Texts the SDK (Claude Code) wraps around the host's own content.
fn sdk_owned(block: &Value) -> bool {
    block["type"] == "text"
        && block["text"]
            .as_str()
            .is_some_and(|text| text.trim_start().starts_with(REMINDER_OPEN))
}

/// The host's own input inside Claude Code's frame for a message the user sent while the
/// turn ran: only the frame is the SDK's, the text between its head and tail is the
/// host's, byte for byte.
fn framed_user_input(block: &Value) -> Option<String> {
    let text = block["text"].as_str()?.trim();
    let inner = text
        .strip_prefix(REMINDER_OPEN)?
        .strip_suffix(REMINDER_CLOSE)?
        .trim_matches('\n');
    Some(
        inner
            .strip_prefix(USER_INPUT_HEAD)?
            .strip_suffix(USER_INPUT_TAIL)?
            .to_owned(),
    )
}

/// What the host owns of one block: itself, the input inside the user-input frame (as a
/// block of its own kind, so it is told apart from tool output), or nothing.
fn host_block(block: &Value) -> Option<Value> {
    if !sdk_owned(block) {
        return Some(block.clone());
    }
    framed_user_input(block)
        .map(|input| json!({"type": "text", "text": input, "surfaced_as": "user_input"}))
}

/// The host-owned content of a message: its role and its blocks without the SDK's own
/// reminders and without `cache_control` placement.
fn host_blocks(message: &Value) -> Value {
    let blocks = match &message["content"] {
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        Value::Array(blocks) => blocks.clone(),
        _ => Vec::new(),
    };
    let mut blocks: Vec<Value> = blocks.iter().filter_map(host_block).collect();
    for block in &mut blocks {
        if let Some(Value::Array(inner)) = block.get_mut("content") {
            *inner = inner.iter().filter_map(host_block).collect();
        }
    }
    let mut value = Value::Array(blocks);
    strip_cache_control(&mut value);
    json!({"role": message["role"], "content": value})
}

/// Every text the SDK's reminders carry that is not the host's user-input frame.
fn dropped_texts(request: &Recorded) -> Vec<String> {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if sdk_owned(value) && framed_user_input(value).is_none() {
                    out.extend(map["text"].as_str().map(str::to_owned));
                }
                map.values().for_each(|inner| walk(inner, out));
            }
            Value::Array(items) => items.iter().for_each(|inner| walk(inner, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(&request.body["messages"], &mut out);
    out
}

/// Strings that only the host can have written into a conversation of these tests: none
/// of them may sit in a reminder the comparison leaves out.
const HOST_STRINGS: &[&str] = &[
    "first follow-up",
    "second follow-up",
    "third normal turn",
    "second question",
    "contents of a.txt",
    "call-tool",
];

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
    for request in [previous, next] {
        for text in dropped_texts(request) {
            if let Some(host) = HOST_STRINGS.iter().find(|host| text.contains(**host)) {
                return Some(format!(
                    "host content {host:?} sits in a reminder the comparison drops"
                ));
            }
        }
    }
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

// ---- Input that rides a tool result (the user asked for "deliver at the next turn") ----

/// The input the host queued, as the host sent it: two messages, the first with a line
/// break, a non-ASCII text and a `<`; the SDK carries them as one block of the two joined.
const FIRST_INPUT: &str = "first follow-up\nline <b> é日本 & `code`";
const SECOND_INPUT: &str = "second follow-up";

fn tool_result_parts(body: &mut Value) -> &mut Vec<Value> {
    body["messages"][2]["content"][0]["content"]
        .as_array_mut()
        .expect("the tool result's parts")
}

fn framed_index(parts: &[Value]) -> usize {
    parts
        .iter()
        .position(|part| framed_user_input(part).is_some())
        .expect("the user-input frame is in the tool result")
}

// Given: a chat whose tool call waits for approval, two follow-ups queued to be
// delivered at the next turn, then the approval, and later a normal question
// When: the three requests the Claude Code process really sent are inspected
// Then, independently of the SDK's own frame: the result's text and call ID are the
// host's, apart from the input; the input arrives exactly once, in the host's order and
// byte for byte, inside the SDK's user-input frame and not as tool output; the request
// after the question keeps that block, in the same place, as part of its unchanged prefix
// (the cache covers the previous input); a rewrite, a deletion, a duplicate and a move
// of the input are each caught, and so is host text in a reminder the comparison drops.
#[tokio::test(flavor = "multi_thread")]
async fn input_that_rides_a_tool_result_stays_in_the_prefix_of_the_next_normal_turn() {
    let mut registry = None;
    let rig = Rig::start_with(gate_on_read(&mut registry))
        .await
        .with_storage();
    let registry = registry.unwrap();
    let mut events = rig.bus.subscribe();
    let run = rig.chat(
        "sdk-mixed",
        &format!(r#"go [call-tool:{READ}:{{"path":"a.txt"}}]"#),
    );
    until_approval(&mut events).await;
    rig.runtime.send_message(run, FIRST_INPUT.into()).unwrap();
    rig.runtime.send_message(run, SECOND_INPUT.into()).unwrap();
    rig.runtime.deliver_follow_ups_next_turn(run).unwrap();
    let pending = registry.list_pending(None, 1).pop().unwrap();
    registry
        .resolve(
            &pending.id,
            pending.revision,
            sandbox::approval::ApprovalDecision::Approve,
            sandbox::approval::ApprovalProvenance::DESKTOP,
        )
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(run, "third normal turn".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 3, "call, result with the input, question");
    assert_eq!(rig.executed.count(), 1, "the tool ran once");

    // The result the model gets: the call ID and the tool's own text, then the input.
    let host = host_messages(&requests[1]);
    let result = &host[2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "toolu_mock1a");
    let parts = result["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "tool output, then the input: {parts:?}");
    assert_eq!(
        parts[0]["text"].as_str().unwrap().trim_end(),
        "contents of a.txt"
    );
    assert!(
        parts[0].get("surfaced_as").is_none(),
        "tool output is not user input"
    );
    assert_eq!(parts[1]["surfaced_as"], "user_input");
    // Content, order and the join of the two messages, byte for byte.
    assert_eq!(parts[1]["text"], format!("{FIRST_INPUT}\n\n{SECOND_INPUT}"));
    // Not a user message of its own: the user's turn in this request is the one question.
    assert_eq!(
        host.iter().filter(|m| m["role"] == "user").count(),
        2,
        "the opening and the result"
    );

    // Exactly once in every later request, and the question after it.
    for request in &requests[1..] {
        let text = serde_json::to_string(&host_messages(request)).unwrap();
        for input in [FIRST_INPUT, SECOND_INPUT] {
            let escaped = serde_json::to_string(input).unwrap();
            let escaped = &escaped[1..escaped.len() - 1];
            assert_eq!(text.matches(escaped).count(), 1, "{input:?} is not once");
        }
    }
    assert_eq!(
        requests[2].body["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|block| block["text"] == "third normal turn")
            .map(|_| ()),
        Some(()),
        "the question is the last message"
    );
    assert!(
        host_messages(&requests[0])
            .iter()
            .all(|m| { !serde_json::to_string(m).unwrap().contains("follow-up") }),
        "nothing was delivered before the result"
    );

    // The block sits in the same place with the same bytes in the next request, and the
    // cache covers everything the previous request carried.
    for pair in requests.windows(2) {
        assert_eq!(host_continuity_broken(&pair[0], &pair[1]), None);
        assert_eq!(broken_continuation(&pair[0], &pair[1]), None);
        assert_eq!(catalog(&pair[0]), catalog(&pair[1]));
    }
    let (previous, next) = (&requests[1], &requests[2]);
    let (before, after) = (host_messages(previous), host_messages(next));
    assert_eq!(after[..before.len()], before[..], "the same prefix");
    assert_eq!(
        after[2]["content"][0]["content"][1]["text"],
        before[2]["content"][0]["content"][1]["text"]
    );

    // Each way the input could be damaged between two requests is caught.
    let mutate = |change: &dyn Fn(&mut Value)| {
        let mut broken = next.clone();
        change(&mut broken.body);
        host_continuity_broken(previous, &broken)
    };
    assert!(
        mutate(&|body| {
            let parts = tool_result_parts(body);
            let at = framed_index(parts);
            let text = parts[at]["text"]
                .as_str()
                .unwrap()
                .replace("é日本", "e-nihon");
            parts[at]["text"] = json!(text);
        })
        .is_some(),
        "the input rewritten"
    );
    assert!(
        mutate(&|body| {
            let parts = tool_result_parts(body);
            let at = framed_index(parts);
            parts.remove(at);
        })
        .is_some(),
        "the input dropped"
    );
    assert!(
        mutate(&|body| {
            let parts = tool_result_parts(body);
            let at = framed_index(parts);
            let copy = parts[at].clone();
            parts.insert(at + 1, copy);
        })
        .is_some(),
        "the input duplicated"
    );
    assert!(
        mutate(&|body| {
            let parts = tool_result_parts(body);
            let at = framed_index(parts);
            let moved = parts.remove(at);
            parts.insert(0, moved);
        })
        .is_some(),
        "the input moved before the tool output"
    );
    assert!(
        mutate(&|body| {
            // Host text smuggled into a reminder the comparison leaves out.
            let parts = tool_result_parts(body);
            let text = format!("{REMINDER_OPEN}\nnote: first follow-up\n{REMINDER_CLOSE}");
            parts.push(json!({"type": "text", "text": text}));
        })
        .is_some(),
        "host text in a dropped reminder"
    );

    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}
