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
#[path = "../../providers/tests/claude_agent_sdk_bridge/profile.rs"]
mod profile;

use claude_agent_sdk_support::continuity::{
    assert_next_turn_reuses_with, catalog, instruction_blocks,
};
use claude_agent_sdk_support::mock::{BYTES_PER_TOKEN, Recorded};
use claude_agent_sdk_support::*;
use event_bus::AgentRunPhase;
use std::sync::Arc;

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
        cli_system_entries: Vec::new(),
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

use claude_agent_sdk_support::continuity::*;
use serde_json::{Value, json};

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

/// The blocks the input sits among: the parts of the tool result for some models, the blocks of
/// the result's message (the result, then the input) for the 5.x models.
fn tool_result_parts(body: &mut Value) -> &mut Vec<Value> {
    let nested = body["messages"][2]["content"][0]["content"]
        .as_array()
        .is_some_and(|parts| parts.iter().any(|part| framed_user_input(part).is_some()));
    let content = &mut body["messages"][2]["content"];
    if nested {
        content[0]["content"].as_array_mut()
    } else {
        content.as_array_mut()
    }
    .expect("the blocks of the tool result's message")
}

fn framed_index(parts: &[Value]) -> usize {
    parts
        .iter()
        .position(|part| framed_user_input(part).is_some())
        .expect("the user-input frame is in or beside the tool result")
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
    // The CLI hands the input over in the message of the result: nested in the result for some
    // models, a block after it for the 5.x models.
    let blocks = host[2]["content"].as_array().unwrap();
    let result = &blocks[0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "toolu_mock1a");
    let nested = result["content"].as_array().unwrap();
    let (output, input) = match (nested.as_slice(), blocks.as_slice()) {
        ([output, input], [_]) => (output, input),
        ([output], [_, input]) => (output, input),
        _ => panic!("tool output, then the input: {blocks:?}"),
    };
    assert_eq!(
        output["text"].as_str().unwrap().trim_end(),
        "contents of a.txt"
    );
    assert!(
        output.get("surfaced_as").is_none(),
        "tool output is not user input"
    );
    assert_eq!(input["surfaced_as"], "user_input");
    // Content, order and the join of the two messages, byte for byte.
    assert_eq!(input["text"], format!("{FIRST_INPUT}\n\n{SECOND_INPUT}"));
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
        after[2], before[2],
        "the result and the input stay in place"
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

// Given: a signed-in managed profile (no `backend`, no `sdk_live`), served by the Agent SDK in the
//        product sandbox against the input-derived mock
// When: a chat asks two follow-ups, each a long input of its own
// Then: each follow-up reuses the whole previous turn's input within the tolerance (the mock's
//       cache is derived from the bytes it receives, not from a fixed fixture), the ordered tool
//       catalog is the same bytes every turn and the conversation only grows
#[tokio::test(flavor = "multi_thread")]
async fn a_followup_on_a_managed_profile_reuses_the_whole_previous_input() {
    use providers::provider::claude_agent_sdk::{self as sdk, LoopbackUpstream, ManagedProfile};
    sdk::open_bundles_outside_the_store_for_tests(false);
    sdk::set_managed_bundle_for_tests(Some(bundle_dir()));
    let root = profile::private_dir();
    let config_dir = tempfile::tempdir().unwrap();
    let signed_in = profile::Profile::create(root.path(), "max", false);
    ManagedProfile::locate(config_dir.path(), PROFILE)
        .commit(&signed_in.account(), &signed_in.dir)
        .unwrap();
    use_factory_options(routing::factory::FactoryOptions {
        claude_sdk_config_dir: Some(config_dir.path().to_path_buf()),
        ..Default::default()
    });
    let rig = Rig::start_configured(|config| {
        let entry = config.providers.get_mut(PROFILE).unwrap();
        entry.backend = None;
        entry.sdk_live = None;
    })
    .await
    .with_storage();
    signed_in.serve(&rig.mock);
    let ca = rig.dir.sockets().join("mock-ca.pem");
    sdk::redirect_live_launches_to(Some(LoopbackUpstream::new(rig.mock.addr, ca).unwrap()));

    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-cache-managed", &opening("managed-a", "first"));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    for follow_up in [
        opening("managed-b", "second"),
        opening("managed-c", "third"),
    ] {
        rig.runtime.send_message(run, follow_up).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    }
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 3);
    for pair in requests.windows(2) {
        assert_eq!(broken_continuation(&pair[0], &pair[1]), None);
        assert_eq!(host_continuity_broken(&pair[0], &pair[1]), None);
        assert_eq!(tools_of(&pair[0]), tools_of(&pair[1]));
        assert!(pair[1].message_count > pair[0].message_count);
    }
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

// ---- A run refused on its reasoning effort before anything was sent continues in place ----

fn effort_preference(effort: &str) -> runtime::ModelPreference {
    runtime::ModelPreference {
        profile: PROFILE.into(),
        model: Some(MODEL.into()),
        reasoning_effort: Some(effort.to_owned()),
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

fn saved_record(rig: &Rig, run: runtime::RunId) -> Option<Value> {
    let descriptor: Value =
        serde_json::from_str(&claude_agent_sdk_support::no_boundary::stored(rig, run).config_json)
            .unwrap();
    descriptor
        .get("sdk_unsent_first")
        .filter(|record| !record.is_null())
        .cloned()
}

// Given: a chat whose effort was refused three times before anything reached the SDK (the SDK
//        option cannot express `none`, nor `turbo`, and the launched session reports no effort
//        for its model), each refusal saving the record that lets the run continue
// When: the run is continued with an effort the session takes, and its message makes the model
//       call a host tool; then a follow-up message comes
// Then: it is the same run with every input kept; the SDK session is started once, with the effort
//       asked; the tool round (call, result with the same ID, final answer) and the follow-up
//       keep the host-owned input as an unchanged prefix, reuse the whole previous input within
//       the tolerance, and carry the same catalog; the record was used up by the admission
#[tokio::test(flavor = "multi_thread")]
async fn a_run_refused_on_its_effort_continues_in_place_and_reuses_the_prefix() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig
        .runtime
        .delegate_chat(
            "sdk-effort-continue",
            runtime::Role::Worker,
            "first question".to_owned(),
            runtime::RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                model_preference: Some(effort_preference("none")),
                ..Default::default()
            },
        )
        .expect("the chat starts");
    until_phase(&mut events, run, AgentRunPhase::Error).await;
    rig.settle().await;
    assert!(
        saved_record(&rig, run).is_some(),
        "the first refusal saved its record"
    );

    let continue_with = |text: &str, effort: &str| {
        rig.runtime
            .continue_goal_with_model_update(
                run,
                text.into(),
                runtime::RunConfig::default(),
                runtime::ModelPreferenceUpdate::explicit(effort_preference(effort)),
            )
            .expect("the record lets the run continue")
    };
    // The syntax refusal again, and the refusal by what the launched session reports.
    continue_with("second input", "turbo");
    until_phase(&mut events, run, AgentRunPhase::Error).await;
    rig.settle().await;
    assert!(
        saved_record(&rig, run).is_some(),
        "the second refusal saved its record again"
    );
    {
        let _no_effort = providers::provider::claude_agent_sdk::override_ready_efforts_for_tests(
            providers::provider::claude_agent_sdk::EffortOverrideTarget::Run(run.to_string()),
            vec![Some(json!([{"value": MODEL, "resolved": null,
                "effort": {"supports": false, "levels": null}}]))],
        );
        continue_with("third input", "high");
        until_phase(&mut events, run, AgentRunPhase::Error).await;
        rig.settle().await;
    }
    assert!(
        saved_record(&rig, run).is_some(),
        "the third refusal saved its record again"
    );
    assert!(rig.mock.requests().is_empty(), "nothing was ever sent");

    continue_with(
        &format!(r#"fourth input [call-tool:{READ}:{{"path":"a.txt"}}]"#),
        "high",
    );
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert!(
        saved_record(&rig, run).is_none(),
        "admission used the record up"
    );
    rig.runtime.send_message(run, "fifth input".into()).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;

    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 3, "call, step after the result, follow-up");
    assert_eq!(rig.executed.count(), 1, "the tool ran once");
    for request in &requests {
        assert_eq!(request.body["output_config"]["effort"], "high");
        assert_eq!(tools_of(request), tools_of(&requests[0]));
    }
    // Every input of the run is on the wire of the first request, in order.
    let wire = host_messages(&requests[0])
        .iter()
        .flat_map(|message| {
            let mut texts = Vec::new();
            collect_texts(message, &mut texts);
            texts
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut at = 0;
    for input in [
        "first question",
        "second input",
        "third input",
        "fourth input",
    ] {
        at += wire[at..]
            .find(input)
            .unwrap_or_else(|| panic!("{input} is on the wire in order: {wire}"));
    }
    // The tool round and the follow-up, as the host recorded them.
    assert_eq!(
        message_ids(&requests[2])
            .last()
            .map(|(kind, _)| kind.as_str()),
        Some("user:text")
    );
    let ids: Vec<_> = message_ids(&requests[2])
        .into_iter()
        .filter(|(kind, _)| kind != "user:text")
        .collect();
    assert_eq!(
        ids,
        [
            ("assistant:tool_use".to_owned(), "toolu_mock1a".to_owned()),
            ("user:tool_result".to_owned(), "toolu_mock1a".to_owned()),
            ("assistant:text".to_owned(), String::new()),
        ]
    );
    for pair in requests.windows(2) {
        assert_eq!(host_continuity_broken(&pair[0], &pair[1]), None);
        assert_eq!(broken_continuation(&pair[0], &pair[1]), None);
    }
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

/// Every text of a request message, in order (the nested ones of a tool result included).
fn collect_texts(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                out.push(text.to_owned());
            }
            for (key, inner) in map {
                if key != "text" {
                    collect_texts(inner, out);
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collect_texts(item, out)),
        _ => {}
    }
}

/// Waits until `run` ends a turn after the model was asked something `seen` recognizes. A root
/// also waits while its child runs, so a phase does not say that its turn is over.
async fn turn_end_after(
    events: &mut event_bus::EventReceiver,
    run: runtime::RunId,
    seen: impl Fn() -> bool,
) {
    use event_bus::{EventKind, LifecycleEvent};
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(LifecycleEvent::TurnCompleted { run_id, .. }) = &event.kind
            && run_id == &run.to_string()
            && seen()
        {
            return;
        }
    }
}

/// Every content block of the given type that `request` carries.
fn blocks_of<'a>(request: &'a Recorded, kind: &'a str) -> impl Iterator<Item = &'a Value> {
    request.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(move |block| block["type"] == kind)
}

// Given: a chat root whose child sends it a message that makes it ask the user
// When: the message is injected, the question is stored with what woke the root, and an ordinary
//       turn follows
// Then: the model reads the message once and the result `ask_user` has always had; the catalog
//       is unchanged, every call has one result and the follow-up reuses the previous input
#[tokio::test(flavor = "multi_thread")]
async fn a_question_that_stores_its_wake_source_keeps_the_wire_prefix() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat_as(
        runtime::Role::Orchestrator,
        "sdk-wake",
        "CACHE-WAKE opening",
    );
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    // The brackets are escaped so that only the delivered message, not the call, names them.
    let prompt = format!(
        r#"go [call-tool:send:{{"run_id":"{run}","message":"CHILD-NOTE \u005bask-one-question\u005d"}}]"#
    );
    let calls =
        json!([{"name": "delegate", "input": {"target": {"role": "worker"}, "prompt": prompt}}]);
    let of_root = || {
        let mut requests = rig.mock.requests();
        requests.retain(|r| {
            r.body["messages"]
                .to_string()
                .contains("CACHE-WAKE opening")
        });
        requests
    };
    rig.runtime
        .send_message(run, format!("delegate it [call-many:{calls}]"))
        .unwrap();
    let asked = |request: &Recorded| {
        request
            .tool_results
            .last()
            .is_some_and(|result| result.text.contains("group_id"))
    };
    turn_end_after(&mut events, run, || of_root().iter().any(asked)).await;
    let before = of_root().len();
    rig.runtime
        .send_message(run, "an ordinary turn".into())
        .unwrap();
    turn_end_after(&mut events, run, || of_root().len() > before).await;

    let requests = of_root();
    let (answered, next) = (&requests[before - 1], &requests[before]);
    assert_eq!(broken_continuation(answered, next), None);
    for pair in requests.windows(2) {
        assert_eq!(tools_of(&pair[0]), tools_of(&pair[1]));
    }
    let notes = blocks_of(next, "text")
        .filter_map(|block| block["text"].as_str())
        .map(|text| text.matches("CHILD-NOTE [ask-one-question]").count())
        .sum::<usize>();
    assert_eq!(notes, 1);
    let ids = |kind, key: &str| {
        let mut ids: Vec<String> = blocks_of(next, kind)
            .map(|block| block[key].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    };
    let calls = ids("tool_use", "id");
    assert_eq!(calls, ids("tool_result", "tool_use_id"));
    assert_eq!(calls.len(), 2, "one delegate and one ask_user: {calls:?}");

    let db = storage::Database::open(&storage::StorageConfig {
        db_path: rig.dir.path().join("sdk-e2e.db"),
        ..Default::default()
    })
    .unwrap();
    let questions = db.user_questions_for_run(&run.to_string()).unwrap();
    let [question] = questions.as_slice() else {
        panic!("one question: {questions:?}");
    };
    let result = answered.tool_results.last().expect("the call's result");
    assert_eq!(
        serde_json::from_str::<Value>(&result.text).unwrap(),
        json!({"group_id": question.group_id, "questions": [{
            "question_id": question.id, "status": "pending", "blocking": false,
            "delivery": "The user can answer at a turn boundary."
        }]})
    );
    let refs = db.question_group_refs(&question.group_id).unwrap();
    let [woke] = refs.refs.as_slice() else {
        panic!("one wake ref: {refs:?}");
    };
    assert_eq!(woke.origin, storage::question_refs::QuestionRefOrigin::Wake);
    assert!(matches!(
        woke.target,
        storage::question_refs::QuestionRefTarget::Run { .. }
    ));
    let summary = db.question_wake_summary(&question.group_id).unwrap();
    let summary = summary.value.expect("a wake summary");
    assert_eq!((summary.total, summary.incomplete), (1, false));

    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

/// The runtime's own prompt catalog for a configuration that is, or is not, an evaluation
/// candidate that replaces the Worker's prompt body.
fn catalog_of_configuration(replaced: Option<&str>) -> Arc<runtime::SystemPromptCatalog> {
    let mut config = config::Config::default();
    config.eval_candidate = replaced.map(|body| {
        let body = config::PromptBody::new(body.into(), config::PromptSource::Inline);
        Arc::new(config::EvalCandidate {
            prompts: config::PromptOverrides {
                roles: [("worker".into(), body)].into(),
                ..Default::default()
            },
        })
    });
    Arc::new(
        runtime::build_catalog(&runtime::CatalogBuildInput {
            config: &config,
            user_presets_dir: None,
            available_agents: &[],
            available_skills: &[],
        })
        .unwrap(),
    )
}

/// A chat over `prompts` that has answered its first turn, which calls a read-only tool.
async fn chat_with_a_tool_call(
    prompts: Arc<runtime::SystemPromptCatalog>,
) -> (Rig, event_bus::EventReceiver, runtime::RunId) {
    let rig = Rig::start_observing_mcp_wrapped(|model| model, prompts)
        .await
        .with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat(
        "sdk-candidate",
        &format!(r#"go [call-tool:{READ}:{{"path":"a.txt"}}]"#),
    );
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    (rig, events, run)
}

async fn stop(rig: Rig, mut events: event_bus::EventReceiver, run: runtime::RunId) {
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_prompt_body_reaches_the_host_instructions_and_keeps_the_prefix() {
    // The phrase the fixture's helpers know the host's instructions by, then the candidate's.
    const BODY: &str = "You are the worker of the SDK backend E2E. Evaluation candidate body.";
    let (plain, events, run) = chat_with_a_tool_call(catalog_of_configuration(None)).await;
    let plain_wire = catalog(&plain.mock.requests()[0]);
    let plain_mcp = mcp_lists(&plain.copy_of(run).unwrap());
    assert!(!plain.mock.requests()[0].body.to_string().contains(BODY));
    stop(plain, events, run).await;

    let (rig, mut events, run) = chat_with_a_tool_call(catalog_of_configuration(Some(BODY))).await;
    rig.runtime
        .send_message(run, "second question".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 3);

    // The host's own record holds the replaced body, and so does what the model is sent.
    let record = rig.runtime.run_context_view(run).unwrap().unwrap();
    let system = record
        .messages
        .iter()
        .find(|message| message.role == providers::Role::System)
        .expect("the run's instructions");
    assert!(
        system.content.iter().any(|block| matches!(
            block,
            providers::ContentBlock::Text { text } if text.contains(BODY)
        )),
        "{system:?}"
    );
    let instructions = instruction_blocks(&requests[0]);
    assert_eq!(instructions.len(), 1, "{instructions:?}");
    assert!(instructions[0].contains(BODY));

    // The catalog is the one the same run has without a candidate.
    assert_eq!(catalog(&requests[0]), plain_wire);
    assert_eq!(mcp_lists(&rig.copy_of(run).unwrap()), plain_mcp);

    // The call and its result are paired under one ID, and stay so on the next turn.
    let pairs = |request: &Recorded| {
        let messages = request.body["messages"].as_array().unwrap();
        let ids = |kind: &str, field: &str| {
            messages
                .iter()
                .flat_map(|message| message["content"].as_array().into_iter().flatten())
                .filter(|block| block["type"] == kind)
                .map(|block| block[field].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        (ids("tool_use", "id"), ids("tool_result", "tool_use_id"))
    };
    let (calls, results) = pairs(&requests[1]);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls, results);
    assert_eq!(pairs(&requests[2]), (calls, results));

    for pair in requests.windows(2) {
        assert_next_turn_reuses_with(&pair[0], &pair[1], &instructions);
    }
    stop(rig, events, run).await;
}
