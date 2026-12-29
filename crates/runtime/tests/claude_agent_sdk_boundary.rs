//! Offline observations for ADR 0048 1B-b2 G1. These describe the pinned SDK,
//! not new product support for the boundary (PRs 1a/1b/2/6/7).
#![cfg(target_os = "linux")]
#[path = "claude_agent_sdk_support/boundary.rs"]
mod boundary;
#[path = "claude_agent_sdk_support/boundary_candidate.rs"]
mod boundary_candidate;
#[path = "claude_agent_sdk_support/boundary_host.rs"]
mod boundary_host;
#[path = "claude_agent_sdk_support/boundary_member.rs"]
mod boundary_member;
#[path = "claude_agent_sdk_support/boundary_member_summary.rs"]
mod boundary_member_summary;
#[path = "claude_agent_sdk_support/boundary_slash.rs"]
mod boundary_slash;
#[path = "claude_agent_sdk_support/boundary_swap.rs"]
mod boundary_swap;
mod claude_agent_sdk_support;
use claude_agent_sdk_support::*;

#[tokio::test(flavor = "multi_thread")]
async fn host_ingress_delivers_small_user_images_in_order_beside_a_tool_image() {
    boundary_host::product_user_images().await;
}

// A normal turn of a session with a confirmed position is recorded before it is sent (#1907).
#[tokio::test(flavor = "multi_thread")]
async fn host_ingress_sends_nothing_when_the_record_of_a_normal_turn_cannot_be_made() {
    boundary_host::product_turn_record_failure_sends_nothing().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_ingress_never_sends_a_normal_turn_that_was_recorded_and_not_written() {
    boundary_host::product_turn_stopped_after_its_record_is_never_sent().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_ingress_never_sends_a_normal_turn_again_whose_answer_was_outstanding_at_a_stop() {
    boundary_host::product_turn_stopped_with_its_answer_outstanding_is_never_sent_again().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_ingress_large_user_png_reaches_the_bridge_unchanged_and_the_replay_matches_the_wire()
{
    boundary_host::product_large_user_png().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_ingress_delivers_queued_user_images_at_once_in_the_host_order() {
    boundary_host::product_queued_user_images().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_ingress_queued_large_png_reaches_the_bridge_unchanged_and_the_replay_matches_the_wire()
 {
    boundary_host::product_queued_large_png().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_provider_refuses_an_invalid_queued_image_before_releasing_the_result() {
    boundary_host::product_queued_invalid_image_refusal().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_manual_compaction_replaces_the_session_and_opens_the_new_one_with_b() {
    boundary_host::product_manual_compaction().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_slash_runtime_inputs_and_notice_open_no_host_boundary() {
    boundary_host::product_slash_as_user_data().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_slash_command_sent_during_a_tool_opens_no_host_boundary() {
    boundary_host::product_slash_sent_during_a_tool().await;
}

/// I-2: the product bridge disables the CLI's automatic compaction; the positive control below
/// (`auto_compact_context_pressure_triggers_only_the_positive_controls_hook`) stays as the raw
/// observation that the same pressure makes an enabled CLI ask.
#[tokio::test(flavor = "multi_thread")]
async fn host_cli_automatic_compaction_stays_off_under_context_pressure() {
    boundary_host::product_cli_auto_compaction_stays_off_under_pressure().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_slash_commands_reach_the_model_quoted_in_every_delivery() {
    boundary_host::product_slash_commands_reach_the_model_quoted().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_slash_look_alikes_and_block_order_are_not_rewritten() {
    boundary_host::product_slash_look_alikes_are_not_rewritten().await;
}

/// 7b: a real 429 on a member's ordinary request moves the run to the next member on a host
/// summary and a new session; see `boundary_member_summary`.
#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_transition_after_a_429_continues_on_a_host_summary_for_the_next_member() {
    boundary_member_summary::product_member_summary_after_429(
        boundary_member_summary::FirstRequest,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_transition_after_a_429_on_the_results_step_continues_on_a_host_summary() {
    boundary_member_summary::product_member_summary_after_429(boundary_member_summary::ResultsStep)
        .await;
}

/// #1937: a 429 on the first request of a fresh session still moves to the next member.
#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_falls_back_after_a_429_on_the_first_request_of_a_fresh_session() {
    boundary_member_summary::product_member_fallback_after_429_on_the_first_request_of_a_fresh_session()
        .await;
}

/// 7a: a real route/member transition between completed turns resumes the run's confirmed
/// copy on the same SDK session under the new member (P1); see `boundary_member`.
#[tokio::test(flavor = "multi_thread")]
async fn host_ingress_moves_a_run_to_the_next_member_between_completed_turns() {
    boundary_member::product_member_switch().await;
}

// I-2: the checks the boundary-0 tests stand on refuse what they claim to refuse.
// Given: a run's record without an intent or an awaited request, and the same with either
// When: the record is checked as that of a run outside a boundary
// Then: the first passes and each of the others is refused
#[test]
fn a_record_with_an_intent_or_an_awaited_request_is_not_a_run_outside_a_boundary() {
    let check = |setup: &dyn Fn(&std::path::Path)| {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("binding.json"), r#"{"session_id":"s"}"#).unwrap();
        setup(dir.path());
        std::panic::catch_unwind(|| {
            no_boundary::assert_no_open_boundary(dir.path(), "record");
        })
        .is_ok()
    };
    assert!(check(&|_| {}), "the clean record passes");
    assert!(
        !check(&|dir| std::fs::write(dir.join("intent.json"), "{}").unwrap()),
        "an intent alone is refused"
    );
    assert!(
        !check(&|dir| std::fs::write(
            dir.join("binding.json"),
            r#"{"session_id":"s","awaiting":{"sent":false}}"#
        )
        .unwrap()),
        "an awaited first request alone is refused"
    );
}

// Given: a request body whose markers of a CLI command are in one place of it
// When: the body is checked as a whole
// Then: the clean body passes and a marker in the instructions, the tool catalog, the nested
//       tool result or the messages is refused wherever it is
#[test]
fn the_cli_command_check_looks_at_the_whole_body() {
    let clean = || {
        json!({
            "system": [{"type": "text", "text": "the host's instructions"}],
            "tools": [{"name": "read", "description": "reads", "input_schema": {}}],
            "messages": [{"role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "t",
                "content": [{"type": "text", "text": "ok"}],
            }]}],
        })
    };
    let check = |body: Value| {
        std::panic::catch_unwind(|| {
            boundary_host::assert_no_cli_command(&[no_boundary::recorded_body(body)]);
        })
        .is_ok()
    };
    assert!(check(clean()), "the clean body passes");
    for marker in [
        "CRITICAL: Respond with TEXT ONLY",
        "<command-name>",
        "<local-command-stdout>",
        "This session is being continued",
    ] {
        for (place, pointer) in [
            ("the instructions", "/system/0/text"),
            ("the tool catalog", "/tools/0/description"),
            (
                "the nested tool result",
                "/messages/0/content/0/content/0/text",
            ),
        ] {
            let mut body = clean();
            *body.pointer_mut(pointer).unwrap() = json!(format!("before {marker} after"));
            assert!(!check(body), "{marker} in {place}");
        }
    }
}

use base64::{Engine, engine::general_purpose::STANDARD};
use boundary::{Observation, observe};
use mock::Recorded;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn events<'a>(observation: &'a Observation, kind: &str) -> Vec<&'a Value> {
    observation
        .trace
        .iter()
        .filter(|e| e["type"] == kind)
        .collect()
}

fn event<'a>(observation: &'a Observation, kind: &str, stage: &str) -> &'a Value {
    let matching: Vec<_> = events(observation, kind)
        .into_iter()
        .filter(|e| e["stage"] == stage)
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "expected one {kind} for {stage}: {matching:?}"
    );
    matching[0]
}

/// The blocks of the last message of `request`, a user's; a content that is a plain string (what
/// the CLI writes for the newest message of some models) is its one text block.
fn last_user(request: &Recorded) -> Vec<Value> {
    let last = request.body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    match &last["content"] {
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        content => content.as_array().unwrap().clone(),
    }
}

fn wire_text(request: &Recorded) -> String {
    let text = |m: &Value| {
        if let Some(text) = m["content"].as_str() {
            text.to_owned()
        } else {
            m["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        }
    };
    request.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn input_image(data: &[u8], mime: &str) -> Value {
    json!({"type": "image", "media_type": mime, "bytes": data.len(), "sha256": format!("{:x}", Sha256::digest(data))})
}

fn assert_wire_image(block: &Value, data: &str) {
    assert_eq!(block["type"], "image");
    assert_eq!(
        block["source"],
        json!({"type":"base64", "media_type":"image/png", "data":data})
    );
}

fn assert_prompt(request: &Recorded, expected: &str) {
    let host: Vec<_> = request.body["system"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .filter(|t| t.starts_with("G1 host base."))
        .collect();
    assert_eq!(host, [expected]);
}

fn assert_interrupted_callbacks(observation: &Observation) {
    let callbacks = events(observation, "callback");
    assert_eq!(
        callbacks.len(),
        2,
        "unexpected interrupted-resume callback sequence: {callbacks:?}"
    );
    for (callback, (label, id)) in callbacks
        .into_iter()
        .zip([("original", "toolu_mock2a"), ("resumed", "toolu_mock3a")])
    {
        assert_eq!(callback["label"], label);
        assert_eq!(callback["toolUseId"], id);
        assert_eq!(callback["name"], "read");
        assert_eq!(callback["args"], json!({"path":"fixture"}));
    }
}

#[tokio::test(flavor = "multi_thread")]
#[should_panic(expected = "unexpected interrupted-resume callback sequence")]
async fn interrupted_resume_callback_guard_detects_old_id_after_new_id() {
    let o = observe("interrupted-callback-mutation", 0).await;
    assert!(o.wire.is_empty());
    assert_eq!(
        events(&o, "callback").last().copied(),
        Some(&json!({
            "type": "callback", "label": "resumed", "toolUseId": "toolu_mock2a",
            "name": "read", "args": {"path": "fixture"}
        })),
        "the rejected old ID must still be recorded"
    );
    assert_interrupted_callbacks(&o);
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupted_resume_drops_the_old_call_and_requests_a_new_one_before_authorization() {
    let o = observe("interrupted", 3).await;
    assert_eq!(o.wire.len(), 3);
    assert_mcp_catalog(&o);
    assert!(
        events(&o, "mcp-catalog")
            .iter()
            .any(|event| event["label"] == "resumed")
    );
    let catalog = wire_catalog();
    for wire in &o.wire[..2] {
        assert_eq!(wire.body["tools"], catalog);
    }
    let tools = &o.wire[2].body["tools"];
    // This pin may send its automatic resume before the MCP catalog is installed.
    // That race, and the lost old tool-use ID below, rule out P2 in the product.
    let observed = resumed_catalog_state(tools, &catalog)
        .unwrap_or_else(|| panic!("unexpected resumed wire catalog: {tools}"));
    eprintln!("interrupted resume wire catalog: {observed}");
    let checkpoint = |label: &str| {
        let hits: Vec<_> = o
            .checkpoints
            .iter()
            .filter(|(name, _)| name == label)
            .collect();
        assert_eq!(hits.len(), 1, "{label}: {:?}", o.checkpoints);
        hits[0].1
    };
    assert_eq!(checkpoint("held-copy"), 2);
    // initialize is a control round trip, not a fence against spontaneous inference.
    assert!((2..=3).contains(&checkpoint("resume-initialized")));
    assert!((2..=3).contains(&checkpoint("resume-catalog-ready")));
    assert_eq!(checkpoint("before-host-result"), 3);
    let env = events(&o, "resume-environment");
    assert_eq!(env.len(), 1);
    assert_eq!(env[0]["reason"], "checkpoint_restore");
    assert_interrupted_callbacks(&o);
    let copy = events(&o, "pending-copy");
    assert_eq!(copy.len(), 1);
    assert_eq!(
        copy[0]["tail"],
        json!([{
            "type":"tool_use", "id":"toolu_mock2a", "name":"mcp__evorch__read", "input":{"path":"fixture"}
        }])
    );
    assert_eq!(
        copy[0]["session_id"],
        event(&o, "init", "pending")["session_id"]
    );
    assert_eq!(copy[0]["session_id"], event(&o, "init", "R")["session_id"]);
    let refusals = events(&o, "refused-pending-resume");
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0]["expected"]["toolUseId"], "toolu_mock2a");
    assert_eq!(refusals[0]["actual"]["toolUseId"], "toolu_mock3a");
    // A callback is not a host dispatch. The probe must not answer the changed ID
    // or send a normal input after failing to deliver the saved original result.
    assert!(events(&o, "host-dispatch").is_empty());
    assert!(events(&o, "saved-result-reply").is_empty());
    assert_eq!(events(&o, "input").len(), 2);
    assert_eq!(event(&o, "message_start", "R")["id"], "msg_mock_3");
    let before = &o.wire[1];
    let resumed = &o.wire[2];
    assert!(wire_text(before).contains("INT-pending-"));
    assert!(!wire_text(before).contains("Continue from where you left off."));
    assert_eq!(
        resumed.body["messages"]
            .to_string()
            .matches("toolu_mock2a")
            .count(),
        0
    );
    assert!(resumed.tool_results.is_empty());
    let expected = continuity::host_messages(before);
    let last = expected.last().unwrap()["content"].as_array().unwrap();
    let pending_text = format!(
        "INT-pending-{} [call-tool:read:{{\"path\":\"fixture\"}}]",
        "pending call session content. ".repeat(100)
    );
    assert_eq!(
        last.as_slice(),
        [json!({"type":"text","text":pending_text})]
    );
    // The resumed turn carries the host's pending input as it was: the CLI of the 5.x models adds
    // no "Continue from where you left off." to it.
    assert!(!wire_text(resumed).contains("Continue from where you left off."));
    assert_eq!(continuity::host_messages(resumed), expected);
    assert_prompt(resumed, boundary::OLD_PROMPT);
}

#[tokio::test(flavor = "multi_thread")]
async fn model_switch_with_snapshot_opt_out_uses_new_prompt_and_preserves_completed_history() {
    for (mode, has_command) in [
        ("switch-snapshot-resume", false),
        ("switch-snapshot-control", true),
        ("switch-snapshot-start", false),
    ] {
        let o = observe(mode, 5).await;
        assert_eq!(o.wire.len(), 5, "{mode}");
        assert_catalog(&o);
        assert_paired_tool(&o, 2); // The sole dispatch is before the switch.
        let old = &o.wire[1];
        let session = &event(&o, "init", "O")["session_id"];
        assert_eq!(old.model, MODEL);
        assert_prompt(old, boundary::OLD_PROMPT);
        let old_history = continuity::host_messages(old);
        assert_eq!(
            old_history[0],
            json!({"role":"user","content":[{
                "type":"text","text":format!("SNAP-opening-{} [call-tool:read:{{\"path\":\"fixture\"}}]",
                    "old member session content. ".repeat(100))
            }]})
        );
        for (i, stage) in ["B", "F", "N"].into_iter().enumerate() {
            let request = &o.wire[2 + i];
            let start = event(&o, "message_start", stage);
            assert_eq!(start["model"], boundary::OPUS);
            assert_eq!(start["id"], format!("msg_mock_{}", i + 3));
            assert_eq!(event(&o, "init", stage)["session_id"], *session);
            assert_eq!(request.model, boundary::OPUS);
            assert_prompt(request, boundary::NEW_PROMPT);
            let current = continuity::host_messages(request);
            assert!(
                current.starts_with(&old_history),
                "{mode}/{stage}: old history"
            );
            assert_eq!(
                current[old_history.len()],
                json!({"role":"assistant","content":[{
                    "type":"text","text":"Mock done after tool results"
                }]})
            );
            let last = current.last().unwrap();
            assert_eq!(last["role"], "user");
            let blocks = last["content"].as_array().unwrap();
            assert_eq!(
                blocks.len(),
                if stage == "B" && has_command { 4 } else { 1 }
            );
            assert_eq!(
                blocks.last().unwrap(),
                &json!({"type":"text","text":format!("SNAP-{stage}-{}", "new member session content. ".repeat(100))})
            );
            assert_eq!(
                wire_text(request).contains("<command-name>/model</command-name>"),
                has_command
            );
        }
        assert_eq!(events(&o, "setModel").len(), usize::from(has_command));
        assert_eq!(events(&o, "host-dispatch").len(), 1);
        // B -> F records cache usage, but the SDK may change history representation here.
        assert_host_prefix(&o.wire[2], &o.wire[3]);
        assert_normal_prefix(&o.wire[3], &o.wire[4]);
    }
}

fn wire_catalog() -> Value {
    json!([{"name":"mcp__evorch__read", "description":HOST_TOOL_DESCRIPTION, "input_schema":host_tool_schema()}])
}

fn resumed_catalog_state(tools: &Value, catalog: &Value) -> Option<&'static str> {
    match tools {
        Value::Array(tools) if tools.is_empty() => Some("empty"),
        tools if tools == catalog => Some("exact match"),
        _ => None,
    }
}

#[test]
fn interrupted_resume_accepts_only_empty_or_exact_wire_catalog() {
    let catalog = wire_catalog();
    assert_eq!(resumed_catalog_state(&json!([]), &catalog), Some("empty"));
    assert_eq!(
        resumed_catalog_state(&catalog, &catalog),
        Some("exact match")
    );
    let mut different_schema = catalog.clone();
    different_schema[0]["input_schema"] = json!({"type": "object"});
    let mut different_tool = catalog.clone();
    different_tool[0]["name"] = json!("mcp__evorch__other");
    let extra_tool = json!([catalog[0], different_tool[0]]);
    for invalid in [Value::Null, different_schema, different_tool, extra_tool] {
        assert_eq!(resumed_catalog_state(&invalid, &catalog), None, "{invalid}");
    }
}

fn assert_mcp_catalog(observation: &Observation) {
    let catalog = json!([{"name":"read", "description":HOST_TOOL_DESCRIPTION, "inputSchema":host_tool_schema()}]);
    let actual = events(observation, "mcp-catalog");
    assert!(!actual.is_empty());
    for event in actual {
        assert_eq!(event["tools"], catalog);
    }
}

fn assert_catalog(observation: &Observation) {
    assert_mcp_catalog(observation);
    let catalog = wire_catalog();
    for wire in &observation.wire {
        assert_eq!(wire.body["tools"], catalog);
    }
}

fn assert_host_prefix(previous: &Recorded, next: &Recorded) {
    let expected = continuity::host_messages(previous);
    let actual = continuity::host_messages(next);
    assert!(
        actual.starts_with(&expected),
        "history must be an ordered prefix"
    );
    assert_eq!(previous.body["tools"], next.body["tools"]);
}

fn assert_normal_prefix(previous: &Recorded, next: &Recorded) {
    assert_host_prefix(previous, next);
    assert!(
        next.cached_bytes + 32 * mock::BYTES_PER_TOKEN >= previous.prompt_bytes,
        "only {} of {} input bytes reused",
        next.cached_bytes,
        previous.prompt_bytes
    );
}

fn assert_paired_tool(observation: &Observation, ordinal: usize) -> Value {
    let callback = events(observation, "callback");
    assert_eq!(callback.len(), 1);
    let id = callback[0]["toolUseId"].as_str().unwrap();
    assert_eq!(callback[0]["name"], "read");
    assert_eq!(callback[0]["args"], json!({"path":"fixture"}));
    let messages = observation.wire[ordinal - 1].body["messages"]
        .as_array()
        .unwrap();
    let call = &messages[messages.len() - 2];
    assert_eq!(call["role"], "assistant");
    let uses: Vec<_> = call["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .collect();
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0]["id"], id);
    assert_eq!(uses[0]["name"], "mcp__evorch__read");
    assert_eq!(uses[0]["input"], json!({"path":"fixture"}));
    let result = last_user(&observation.wire[ordinal - 1])[0].clone();
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], id);
    assert_ne!(result["is_error"], true);
    assert_eq!(
        result["content"][0]["text"].as_str().unwrap().trim_end(),
        "tool-output:fixture"
    );
    result
}

// The raw SDK control; the host ingress is `host_ingress_delivers_small_user_images_in_order_beside_a_tool_image`.
#[tokio::test(flavor = "multi_thread")]
async fn ordinary_user_images_preserve_small_png_and_order() {
    let o = observe("ordinary-image", 2).await;
    assert_eq!(o.wire.len(), 2);
    assert_catalog(&o);
    let png = input_image(&STANDARD.decode(PNG).unwrap(), "image/png");
    for (i, stage) in ["image-only", "ordered"].into_iter().enumerate() {
        let input = event(&o, "input", stage);
        let echo = event(&o, "user-event", stage);
        assert_eq!(echo["replay"], true);
        assert_eq!(echo["uuid"], input["uuid"]);
        assert_eq!(echo["blocks"], input["blocks"]);
        let blocks = last_user(&o.wire[i]);
        let images: Vec<_> = blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| b["type"] == "image")
            .collect();
        assert_eq!(images.len(), 1);
        let (j, image) = images[0];
        assert_wire_image(image, PNG);
        if stage == "image-only" {
            assert_eq!(input["blocks"], json!([png]));
        } else {
            assert_eq!(input["blocks"][1], png);
            assert_eq!(blocks[j - 1]["text"], "ORD-left");
            assert_eq!(
                blocks[j + 1]["text"].as_str().unwrap().trim_end(),
                "ORD-right"
            );
        }
    }
    assert_normal_prefix(&o.wire[0], &o.wire[1]);
}

// The raw SDK control; the host ingress is
// `host_ingress_delivers_queued_user_images_at_once_in_the_host_order`.
#[tokio::test(flavor = "multi_thread")]
async fn next_queue_echo_does_not_prove_image_order_on_wire() {
    let o = observe("queue-image", 2).await;
    assert_eq!(o.wire.len(), 2);
    assert_catalog(&o);
    let input = event(&o, "input", "queue");
    assert_eq!(input["priority"], "next");
    assert_eq!(
        input["blocks"],
        json!([
            {"type":"text", "text":"QUEUE-left", "bytes":10},
            input_image(&STANDARD.decode(PNG).unwrap(), "image/png"),
            {"type":"text", "text":"QUEUE-right", "bytes":11}
        ])
    );
    let echoes: Vec<_> = events(&o, "user-event")
        .into_iter()
        .filter(|e| e["queued"] == true)
        .collect();
    assert_eq!(echoes.len(), 1);
    assert_eq!(echoes[0]["replay"], true);
    assert_eq!(echoes[0]["uuid"], input["uuid"]);
    assert_eq!(echoes[0]["blocks"], input["blocks"]);
    let result = assert_paired_tool(&o, 2);
    assert_eq!(
        result["content"].as_array().unwrap().len(),
        1,
        "not a tool image"
    );
    let blocks = last_user(&o.wire[1]);
    assert_eq!(
        continuity::framed_user_input(&blocks[1]).as_deref(),
        Some("QUEUE-left\nQUEUE-right")
    );
    assert_wire_image(&blocks[2], PNG); // After both texts, NOT between them.
    assert!(!wire_text(&o.wire[0]).contains("QUEUE-"));
}

// The raw SDK control; the host ingress puts a user image and a tool image in one conversation
// (`host_ingress_delivers_small_user_images_in_order_beside_a_tool_image`).
#[tokio::test(flavor = "multi_thread")]
async fn tool_image_comparison_is_nested_in_the_matching_result() {
    let o = observe("tool-image", 2).await;
    assert_eq!(o.wire.len(), 2);
    assert_catalog(&o);
    let result = assert_paired_tool(&o, 2);
    assert_wire_image(&result["content"][1], PNG);
    assert!(!last_user(&o.wire[1]).iter().any(|b| b["type"] == "image"));
}

// The raw SDK control; the host ingress is
// `host_ingress_large_user_png_reaches_the_bridge_unchanged_and_the_replay_matches_the_wire`.
#[tokio::test(flavor = "multi_thread")]
async fn large_user_png_is_reencoded_at_the_cli() {
    let o = observe("large-image", 1).await;
    assert_eq!(o.wire.len(), 1);
    let input = event(&o, "input", "large");
    let echo = event(&o, "user-event", "large");
    assert_eq!(echo["uuid"], input["uuid"]);
    assert_eq!(echo["replay"], true);
    let png = huge_png();
    assert_eq!(input["blocks"][1], input_image(&png, "image/png"));
    let b = last_user(&o.wire[0]);
    let i = b.iter().position(|b| b["type"] == "image").unwrap();
    assert_eq!(b[i - 1]["text"], "LARGE-left");
    assert_eq!(b[i + 1]["text"].as_str().unwrap().trim_end(), "LARGE-right");
    let source = &b[i]["source"];
    let wire_bytes = STANDARD.decode(source["data"].as_str().unwrap()).unwrap();
    assert_eq!(source["media_type"], "image/jpeg");
    assert_eq!(echo["blocks"][1], input_image(&wire_bytes, "image/jpeg"));
    assert_ne!(wire_bytes, png);
}

// TODO(b2-replan): Assign the compaction PR that tests host cut/tail separately from this SDK cut.
#[tokio::test(flavor = "multi_thread")]
async fn compact_as_a_cli_command_replaces_history_using_the_sdk_cut() {
    let o = observe("compact-control", 7).await;
    assert_eq!(o.wire.len(), 7);
    assert_catalog(&o);
    assert_paired_tool(&o, 3);
    let boundaries = events(&o, "compact_boundary");
    assert_eq!(boundaries.len(), 1);
    let boundary = boundaries[0];
    assert_eq!(boundary["stage"], "candidate");
    assert_eq!(boundary["compact"]["trigger"], "manual");
    assert_eq!(events(&o, "PreCompact").len(), 1);
    assert_eq!(events(&o, "PreCompact")[0]["trigger"], "manual");
    let tail = events(&o, "assistant")
        .into_iter()
        .find(|e| e["stage"] == "tail" && e["blocks"][0]["text"] == "Mock done after tool results")
        .unwrap();
    assert_eq!(
        boundary["compact"]["preserved_messages"]["uuids"],
        json!([tail["uuid"]])
    );
    assert_eq!(event(&o, "result", "candidate")["subtype"], "success");
    assert_eq!(event(&o, "message_start", "B")["id"], "msg_mock_6");
    assert_eq!(event(&o, "message_start", "N")["id"], "msg_mock_7");
    for internal in &o.wire[3..5] {
        assert!(wire_text(internal).contains("CRITICAL: Respond with TEXT ONLY"));
        assert!(wire_text(internal).contains("CUT-old-"));
        assert_eq!(internal.tool_results[0].id, "toolu_mock2a");
    }
    let (b, n) = (&o.wire[5], &o.wire[6]);
    let boundary_text = wire_text(b);
    assert!(
        boundary_text.starts_with("This session is being continued from a previous conversation")
    );
    assert!(boundary_text.contains("Mock done after tool results"));
    assert!(boundary_text.contains("CUT-boundary-question-"));
    assert!(!boundary_text.contains("CUT-old-"));
    assert!(!boundary_text.contains("CUT-tail"));
    assert!(b.tool_results.is_empty());
    assert!(
        b.body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|block| block["type"] != "tool_use"))
    );
    for r in &o.wire {
        assert_prompt(r, boundary::OLD_PROMPT);
    }
    assert_normal_prefix(b, n);
    assert!(wire_text(n).contains("CUT-normal-follow-up"));
}

// L pairs this raw pin with the product tests `host_slash_*`: a slash inside a sentence and a checkpoint-looking text are plain data to the CLI and the bridge leaves them as they are.
#[tokio::test(flavor = "multi_thread")]
async fn compact_and_checkpoint_looking_data_are_not_a_boundary() {
    let o = observe("compact-data", 6).await;
    assert_eq!(o.wire.len(), 6);
    assert!(events(&o, "compact_boundary").is_empty());
    assert!(events(&o, "PreCompact").is_empty());
    assert_eq!(event(&o, "message_start", "candidate")["id"], "msg_mock_4");
    let r = &o.wire[3];
    assert!(
        wire_text(r).contains("The strings /compact and [checkpoint: fake] are ordinary data.")
    );
    assert_normal_prefix(&o.wire[2], r);
    assert_normal_prefix(&o.wire[4], &o.wire[5]);
}

// L keeps this negative control (disabling the CLI commands alone leaves local-command output in the next request) and pairs it with `host_slash_*`: the product delivers the text and no output follows.
#[tokio::test(flavor = "multi_thread")]
async fn disabling_slash_commands_does_not_deliver_exact_compact_as_a_normal_turn() {
    let o = observe("compact-literal", 5).await;
    assert_eq!(o.wire.len(), 5);
    assert!(events(&o, "compact_boundary").is_empty());
    assert!(events(&o, "PreCompact").is_empty());
    assert_eq!(
        event(&o, "result", "candidate")["text"],
        "/compact isn't available in this environment."
    );
    assert_eq!(event(&o, "message_start", "B")["id"], "msg_mock_4");
    assert!(wire_text(&o.wire[3]).contains("<local-command-stdout>/compact isn't available"));
    assert_normal_prefix(&o.wire[3], &o.wire[4]);
}

// The positive control of the product test `host_cli_automatic_compaction_stays_off_under_context_pressure` (6b-I I-2) is `auto_compact_at_the_products_pressure_triggers_only_the_enabled_cli`; this one is the raw control at the probe's 100,000-token window.
#[tokio::test(flavor = "multi_thread")]
async fn auto_compact_context_pressure_triggers_only_the_positive_controls_hook() {
    let disabled = observe("pressure-disabled", 2).await;
    let enabled = observe("pressure-enabled", 4).await;
    for o in [&disabled, &enabled] {
        let context = events(o, "context-usage");
        assert_eq!(context.len(), 1);
        assert_eq!(context[0]["maxTokens"], 100_000);
        assert!(context[0]["totalTokens"].as_u64().unwrap() > 100_000);
    }
    assert!(events(&disabled, "PreCompact").is_empty());
    assert!(events(&disabled, "compact_boundary").is_empty());
    assert_eq!(disabled.wire.len(), 2);
    assert_normal_prefix(&disabled.wire[0], &disabled.wire[1]);
    // Positive control attempts auto compaction; it need not commit a checkpoint
    // (the first large user turn has no safely replaceable history).
    let attempts = events(&enabled, "PreCompact");
    assert!(!attempts.is_empty());
    assert!(attempts.iter().all(|e| e["trigger"] == "auto"));
}

// I-2: the product's own pressure (`boundary_host::PRESSURE_REPEATS`, then two small inputs) on the
// raw probe. The CLI the product runs (automatic compaction disabled, as its bridge sets it)
// never attempts one; the same CLI with the setting removed does, and only automatically. This is
// the positive control the product test `host_cli_automatic_compaction_stays_off_under_context_pressure`
// stands on: removing the bridge's `DISABLE_AUTO_COMPACT` is this probe's enabled mode.
#[tokio::test(flavor = "multi_thread")]
async fn auto_compact_at_the_products_pressure_triggers_only_the_enabled_cli() {
    let extra = json!({"repeats": boundary_host::PRESSURE_REPEATS, "padding": boundary_host::PROBE_PADDING_REPEATS});
    let inputs = boundary_host::PRESSURE_REPEATS.len() + 2;
    let disabled = boundary::observe_with("pressure-product-disabled", inputs, extra.clone()).await;
    let enabled = boundary::observe_with("pressure-product-enabled", inputs + 4, extra).await;
    assert!(events(&disabled, "PreCompact").is_empty());
    assert!(events(&disabled, "compact_boundary").is_empty());
    assert_eq!(
        disabled.wire.len(),
        inputs,
        "one request for each input, no summary"
    );
    for pair in disabled.wire.windows(2) {
        assert_normal_prefix(&pair[0], &pair[1]);
    }
    let pressure =
        boundary_host::pressure_tokens(&disabled.wire[boundary_host::PRESSURE_REPEATS.len() - 1]);
    assert!(
        pressure > boundary_host::PRESSURE_FLOOR_TOKENS,
        "the probe reaches {pressure} tokens"
    );
    let attempts = events(&enabled, "PreCompact");
    assert!(!attempts.is_empty());
    assert!(attempts.iter().all(|e| e["trigger"] == "auto"));
}

// The raw SDK control: `setModel` keeps the history but not the member's prompt, and the default
// snapshot resume keeps the old prompt. The product (P1: same ID, the new member's model and
// frozen instructions from the session's start, no `/model`) is
// `host_ingress_moves_a_run_to_the_next_member_between_completed_turns`.
#[tokio::test(flavor = "multi_thread")]
async fn model_control_keeps_history_but_not_the_required_member_prompt() {
    let o = observe("switch", 7).await;
    assert_eq!(o.wire.len(), 7);
    assert_catalog(&o);
    assert_paired_tool(&o, 2);
    let set = events(&o, "setModel");
    assert_eq!(set.len(), 1);
    let session = &set[0]["session_id"];
    for (stage, ordinal, model) in [
        ("B", 3, boundary::OPUS),
        ("F", 4, boundary::OPUS),
        ("N", 5, boundary::OPUS),
    ] {
        let start = event(&o, "message_start", stage);
        assert_eq!(start["id"], format!("msg_mock_{ordinal}"));
        assert_eq!(start["model"], model);
        assert_eq!(event(&o, "init", stage)["session_id"], *session);
        let wire = &o.wire[ordinal - 1];
        assert!(wire_text(wire).contains(&format!("SWITCH-{stage}-")));
        assert_prompt(wire, boundary::OLD_PROMPT);
        assert_eq!(wire.tool_results.len(), 1);
        assert_eq!(wire.tool_results[0].id, "toolu_mock1a");
        let result = continuity::host_messages(wire)
            .into_iter()
            .flat_map(|message| message["content"].as_array().unwrap().clone())
            .find(|b| b["type"] == "tool_result")
            .unwrap();
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
        assert_eq!(
            result["content"][0]["text"].as_str().unwrap().trim_end(),
            "tool-output:fixture"
        );
    }
    let old = &o.wire[1];
    let new = &o.wire[2];
    assert_eq!(old.model, MODEL);
    assert_eq!(new.model, boundary::OPUS);
    assert!(wire_text(new).contains("SWITCH-opening-old member"));
    assert!(wire_text(new).contains("Mock done after tool results"));
    assert_prompt(old, boundary::OLD_PROMPT);
    assert_normal_prefix(&o.wire[3], &o.wire[4]);
    assert_eq!(event(&o, "init", "resume")["session_id"], *session);
    assert_prompt(&o.wire[5], boundary::OLD_PROMPT);
    assert!(!o.wire[5].tool_results.is_empty());
    assert_ne!(event(&o, "init", "fresh")["session_id"], *session);
    assert_prompt(&o.wire[6], boundary::NEW_PROMPT);
    assert!(!wire_text(&o.wire[6]).contains("SWITCH-opening-"));
    assert!(o.wire[6].tool_results.is_empty());
}

/// 0d: the boundary the product will need, observed with the real pin and no product code.
/// A pending call's whole session is killed and reclaimed, a new ID becomes Ready, and the
/// host's own text B (goal, summary, the result the call never delivered) and then N are sent.
#[tokio::test(flavor = "multi_thread")]
async fn killed_pending_session_is_reclaimed_before_a_new_id_serves_b_and_n() {
    let swap = boundary_swap::observe_swap().await;
    let held = swap.old.checkpoint("held");
    let old_call = held.info["tool_use_id"].as_str().unwrap();
    assert_eq!(old_call, "toolu_mock2a");
    assert_eq!(
        held.info["tail"],
        json!([{"type":"tool_use","id":old_call,"name":"mcp__evorch__read","input":{"path":"fixture"}}]),
        "the pending call is the persisted tail of the old copy"
    );
    // Old side: the call was pending (baseline + the request that issued it), then killed.
    assert_eq!(held.requests, 2);
    assert_eq!(swap.requests_after_kill, 2, "no inference after the kill");
    assert_eq!(
        swap.requests_after_tree_gone, 2,
        "no inference while the old tree was dying"
    );
    assert!(
        swap.old_processes_at_kill > 0,
        "positive control for the scan"
    );
    assert_eq!(
        swap.old_processes_after_kill, 0,
        "no process naming the old session left"
    );
    // The scan above only sees command lines that name the session. The whole tree taken
    // before the kill (by parent links and process group, command lines not consulted) must
    // be gone before anything of the new session starts: `observe_swap` waits for that, and
    // nothing of it is back after the new session ran. Who was still dying at the first look
    // after `Harness::run` returned is recorded, not required to be empty.
    let old_session = held.info["session_id"].as_str().unwrap();
    let exe = |p: &boundary::Proc| {
        p.cmdline
            .as_deref()
            .and_then(|c| c.split_whitespace().next())
            .and_then(|path| path.rsplit('/').next())
            .unwrap_or("(cmdline unreadable)")
            .to_owned()
    };
    let nameless: Vec<_> = swap
        .old_tree
        .iter()
        .filter(|p| p.cmdline.is_some() && !p.names(old_session))
        .collect();
    assert!(
        swap.old_tree.len() >= 3 && !nameless.is_empty(),
        "the tree must reach members that never name the session: {:?}",
        swap.old_tree.iter().map(exe).collect::<Vec<_>>()
    );
    assert_eq!(swap.old_tree_running_at_end, 0);
    eprintln!(
        "0d old tree before the kill: {:?} ({} never name the session); still running at the first look after the harness returned: {:?}; after the wait: 0",
        swap.old_tree.iter().map(exe).collect::<Vec<_>>(),
        nameless.len(),
        swap.old_tree_running_after_kill
            .iter()
            .map(exe)
            .collect::<Vec<_>>()
    );
    let stats = swap.old.child_stats;
    assert_eq!((stats.unconfirmed, stats.reaped), (0, stats.registered));
    assert!(stats.registered >= 1);
    // New side: Ready under a new ID made no request; B is one request, N is one request.
    let (ready, after_b, after_n) = (
        swap.new.checkpoint("ready"),
        swap.new.checkpoint("after-B"),
        swap.new.checkpoint("after-N"),
    );
    assert!(
        swap.new_processes_at_ready > 0,
        "positive control for the scan"
    );
    assert_eq!(ready.requests, 2, "preparing the new session sends nothing");
    assert_eq!(after_b.requests - ready.requests, 1, "B is one request");
    assert_eq!(after_n.requests - after_b.requests, 1, "N is one request");
    assert_eq!(swap.wire.len(), 4);
    let new = boundary_swap::trace_of(&swap.new);
    assert!(
        events_of(new, "callback").is_empty(),
        "the new side never called the host tool: nothing was redispatched"
    );
    assert!(events_of(new, "host-dispatch").is_empty());
    let old_copy = events_of(new, "old-copy");
    assert_eq!(old_copy.len(), 1);
    assert_eq!(
        old_copy[0]["sha256"], held.info["sha256"],
        "the old copy is untouched"
    );
    let ready_session = &ready.info["session_id"];
    assert_ne!(*ready_session, held.info["session_id"]);
    for (stage, id) in [("B", "msg_mock_3"), ("N", "msg_mock_4")] {
        let start = events_of(new, "message_start")
            .into_iter()
            .filter(|e| e["stage"] == stage)
            .collect::<Vec<_>>();
        assert_eq!(start.len(), 1, "{stage}");
        assert_eq!(start[0]["id"], id);
        let init = events_of(new, "init")
            .into_iter()
            .find(|e| e["stage"] == stage)
            .unwrap();
        assert_eq!(init["session_id"], *ready_session);
    }
    // B carries exactly the host's text: no tool_use, no tool_result, the old call only as text.
    let (b, n) = (&swap.wire[2], &swap.wire[3]);
    let b_host = continuity::host_messages(b);
    let expected_b = json!({"role":"user","content":[{"type":"text","text":swap.boundary_text}]});
    assert_eq!(b_host, std::slice::from_ref(&expected_b));
    for needle in [
        boundary_swap::GOAL,
        boundary_swap::SUMMARY,
        boundary_swap::ORIGINAL_RESULT,
    ] {
        assert!(swap.boundary_text.contains(needle));
    }
    assert!(b.tool_results.is_empty() && n.tool_results.is_empty());
    for request in [b, n] {
        assert!(
            !request.body["messages"]
                .to_string()
                .contains("\"tool_use\""),
            "an old call must not come back as a call"
        );
        assert_prompt(request, boundary::OLD_PROMPT);
    }
    // N reuses B: the history is a prefix, and the cache covers all of B's input.
    assert_normal_prefix(b, n);
    assert_eq!(
        continuity::host_messages(n),
        [
            expected_b,
            json!({"role":"assistant","content":[{"type":"text","text":"Mock reply to message 1"}]}),
            json!({"role":"user","content":[{"type":"text","text":boundary_swap::NEXT}]}),
        ]
    );
    eprintln!(
        "0d boundary: held requests={}, after kill={}, ready={}, B+{}, N+{}, cached {} of {} bytes at N, \
         old procs {}→{}, new procs at ready {}, reaped {}/{}",
        held.requests,
        swap.requests_after_kill,
        ready.requests,
        after_b.requests - ready.requests,
        after_n.requests - after_b.requests,
        n.cached_bytes,
        b.prompt_bytes,
        swap.old_processes_at_kill,
        swap.old_processes_after_kill,
        swap.new_processes_at_ready,
        stats.reaped,
        stats.registered
    );
}

fn events_of<'a>(trace: &'a [Value], kind: &str) -> Vec<&'a Value> {
    trace.iter().filter(|e| e["type"] == kind).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn slash_command_list_is_recorded_at_start_without_any_request() {
    let list = boundary_slash::list().await;
    let names: Vec<&str> = list["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    eprintln!("slash commands at start ({}): {names:?}", names.len());
    for listed in ["compact", "clear", "init"] {
        assert!(names.contains(&listed), "{listed} is a command of this pin");
    }
    for (_, sample) in boundary_slash::SAMPLES {
        let first = sample.split_whitespace().next().unwrap_or_default();
        let listed = first
            .strip_prefix('/')
            .is_some_and(|name| names.contains(&name));
        assert_eq!(
            listed,
            ["/compact", "/clear", "/init"].contains(&first),
            "{sample:?}"
        );
    }
}

async fn slash_cells(inputs: Vec<(String, String)>) -> Vec<boundary_slash::Cell> {
    let work: Vec<_> = inputs
        .into_iter()
        .map(|(label, input)| {
            tokio::spawn(async move {
                let mut cells = Vec::new();
                for shape in boundary_slash::SHAPES {
                    for delivery in boundary_slash::DELIVERIES {
                        cells.push(
                            boundary_slash::observe_cell(&label, shape, delivery, &input).await,
                        );
                    }
                }
                cells
            })
        })
        .collect();
    let mut all = Vec::new();
    for w in work {
        all.extend(w.await.unwrap());
    }
    all
}

/// What a sample became at the CLI, as the table in the PR states it.
fn slash_class(cell: &boundary_slash::Cell) -> &'static str {
    match cell.command.as_deref() {
        Some("/compact") => "CLI command /compact: summarizes, replaces history",
        Some("/clear") => "CLI command /clear: new session id, history gone",
        Some("/init") => "CLI command /init: expands into a model prompt",
        Some(other) => panic!("unexpected command {other}"),
        None if cell.inside_tool_result => "ordinary data, inside the running turn",
        None => "ordinary data, own turn",
    }
}

fn assert_slash_cell(cell: &boundary_slash::Cell, mid_turn_data: bool) {
    let queue = cell.delivery == "queue";
    let what = format!("{cell:?}");
    assert_eq!(cell.follow_requests, 1, "{what}");
    match cell.command.as_deref() {
        Some("/compact") => {
            assert!(!cell.reached_model && cell.compact_boundary, "{what}");
            assert_eq!(cell.local_output.len(), 1, "{what}");
            assert!(cell.local_output[0].starts_with("Compacted"), "{what}");
            assert_eq!(cell.sample_requests, if queue { 4 } else { 2 }, "{what}");
            assert!(
                cell.prompt.starts_with("CRITICAL: Respond with TEXT ONLY"),
                "the CLI asks its own summary prompt, not the sample: {what}"
            );
            assert!(!cell.follow_keeps_old && cell.follow_has_summary, "{what}");
            assert!(
                cell.follow_has_local_output && cell.follow_has_command_record,
                "{what}"
            );
            assert_eq!(cell.follow_messages, if queue { 3 } else { 1 }, "{what}");
            assert_eq!(cell.session_ids, 1, "{what}");
        }
        Some("/clear") => {
            assert!(!cell.reached_model && !cell.compact_boundary, "{what}");
            assert!(cell.local_output.is_empty(), "{what}");
            assert_eq!(cell.sample_requests, if queue { 2 } else { 0 }, "{what}");
            assert_eq!(cell.follow_local_output.as_deref(), Some(""), "{what}");
            assert!(!cell.follow_keeps_old && !cell.follow_has_summary, "{what}");
            assert!(
                cell.follow_has_local_output && cell.follow_has_command_record,
                "{what}"
            );
            assert_eq!(cell.follow_messages, 1, "{what}");
            assert_eq!(cell.session_ids, 2, "the CLI switches to a new session ID");
        }
        Some("/init") => {
            assert!(!cell.reached_model && !cell.compact_boundary, "{what}");
            assert!(cell.local_output.is_empty(), "{what}");
            assert_eq!(cell.sample_requests, if queue { 3 } else { 1 }, "{what}");
            assert!(
                cell.prompt.contains("<command-name>/init</command-name>")
                    && cell.prompt.contains("CLAUDE.md"),
                "{what}"
            );
            assert!(cell.follow_keeps_old && !cell.follow_has_summary, "{what}");
            assert!(
                !cell.follow_has_local_output && cell.follow_has_command_record,
                "{what}"
            );
            assert_eq!(cell.follow_messages, if queue { 9 } else { 5 }, "{what}");
            assert_eq!(cell.session_ids, 1, "{what}");
        }
        Some(other) => panic!("unexpected command {other}: {what}"),
        None => {
            assert!(cell.reached_model && cell.exact, "{what}");
            assert!(
                !cell.compact_boundary && cell.local_output.is_empty(),
                "{what}"
            );
            assert_eq!(cell.inside_tool_result, queue && mid_turn_data, "{what}");
            let own_turn = queue && !mid_turn_data;
            assert_eq!(
                cell.sample_requests,
                if own_turn {
                    3
                } else if queue {
                    2
                } else {
                    1
                },
                "{what}"
            );
            assert!(cell.follow_keeps_old && !cell.follow_has_summary, "{what}");
            assert!(
                !cell.follow_has_local_output && !cell.follow_has_command_record,
                "{what}"
            );
            assert_eq!(cell.session_ids, 1, "{what}");
        }
    }
}

/// 0d: every sample, as a string and as a public block, sent normally and as a queued
/// (`priority: "next"`) message. Only text that starts with `/` followed by a listed command
/// name runs the command; everything else is ordinary data, byte for byte.
#[tokio::test(flavor = "multi_thread")]
async fn slash_samples_split_into_cli_commands_and_ordinary_data() {
    let inputs = boundary_slash::SAMPLES
        .iter()
        .map(|(label, input)| ((*label).to_owned(), (*input).to_owned()))
        .collect();
    let cells = slash_cells(inputs).await;
    assert_eq!(cells.len(), boundary_slash::SAMPLES.len() * 4);
    for cell in &cells {
        eprintln!(
            "slash {:<16} {:<6} {:<6} -> {} | model requests {} | follow-up carries: old turn {}, summary {}, command record {}, local output {}, messages {} | stdout {:?} | asked {:?}",
            cell.sample,
            cell.shape,
            cell.delivery,
            slash_class(cell),
            cell.sample_requests,
            cell.follow_keeps_old,
            cell.follow_has_summary,
            cell.follow_has_command_record,
            cell.follow_has_local_output,
            cell.follow_messages,
            cell.follow_local_output,
            cell.prompt
        );
        assert_slash_cell(cell, cell.sample == "mid-sentence");
        let expected_command = match cell.sample.as_str() {
            "compact" | "compact-args" => Some("/compact"),
            "clear" => Some("/clear"),
            "init" => Some("/init"),
            _ => None,
        };
        assert_eq!(cell.command.as_deref(), expected_command, "{cell:?}");
    }
}

/// 0d: for each form the CLI ran as a command, the same text inside the smallest quoting
/// frame ("the user sent this exact text between the markers") reaches the model as data,
/// byte for byte, and runs nothing.
#[tokio::test(flavor = "multi_thread")]
async fn quoted_command_samples_reach_the_model_as_ordinary_data() {
    let commands = ["compact", "compact-args", "clear", "init"];
    let inputs = boundary_slash::SAMPLES
        .iter()
        .filter(|(label, _)| commands.contains(label))
        .map(|(label, input)| ((*label).to_owned(), boundary_slash::quoted(input)))
        .collect();
    let cells = slash_cells(inputs).await;
    assert_eq!(cells.len(), commands.len() * 4);
    for cell in &cells {
        eprintln!(
            "quoted {:<14} {:<6} {:<6} -> {} | model requests {}",
            cell.sample,
            cell.shape,
            cell.delivery,
            slash_class(cell),
            cell.sample_requests
        );
        assert_slash_cell(cell, true);
        assert_eq!(cell.command, None, "{cell:?}");
    }
}

/// L: where the CLI reads a command in an input, with the list it reports at start. The last
/// block decides (and only when it is text); the name must be a listed name or alias, case
/// included, at the first byte, and end at whitespace or the end of the text. This is the rule
/// the bridge's quoting follows (`protectSlashInput`).
#[tokio::test(flavor = "multi_thread")]
async fn slash_reading_follows_the_last_block_and_the_listed_names() {
    let list = boundary_slash::list().await;
    let aliases = |name: &str| -> Vec<String> {
        list["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_owned())
            .collect()
    };
    assert!(aliases("clear").contains(&"reset".to_owned()));
    let shapes: Vec<&str> = ["string", "blocks"]
        .into_iter()
        .chain(boundary_slash::BLOCK_SHAPES)
        .collect();
    let work: Vec<_> = boundary_slash::EDGE_SAMPLES
        .iter()
        .chain(&[("compact", "/compact"), ("clear", "/clear")])
        .map(|(label, input)| {
            let (label, input, shapes) = ((*label).to_owned(), (*input).to_owned(), shapes.clone());
            tokio::spawn(async move {
                let mut cells = Vec::new();
                for shape in shapes {
                    cells.push(boundary_slash::observe_cell(&label, shape, "normal", &input).await);
                }
                cells
            })
        })
        .collect();
    for w in work {
        for cell in w.await.unwrap() {
            let command = match cell.sample.as_str() {
                "compact" | "compact-newline-args" | "compact-tab-args" | "trailing-newline" => {
                    Some("/compact")
                }
                "clear" | "alias-reset" => Some("/clear"),
                "context" => Some("/context"),
                "effort" => Some("/effort"),
                _ => None,
            };
            // Image or other text last: the sample is data, wherever it begins.
            let last_block_is_it = !matches!(cell.shape.as_str(), "text-image" | "text-text");
            let expected = command.filter(|_| last_block_is_it);
            eprintln!(
                "slash edge {:<22} {:<10} -> {:?}",
                cell.sample, cell.shape, cell.command
            );
            assert_eq!(cell.command.as_deref(), expected, "{cell:?}");
            assert_eq!(cell.reached_model, expected.is_none(), "{cell:?}");
            assert_eq!(
                cell.session_ids,
                if expected == Some("/clear") { 2 } else { 1 },
                "{cell:?}"
            );
        }
    }
}

/// A leader shell with one descendant that never names the marker, and the only write end of
/// the pipe the descendant waits on. Dropping it (also while unwinding) closes that end and
/// reaps the leader through its own `Child` handle; no process is ever signalled by number.
struct EofFixture {
    leader: Option<std::process::Child>,
    gate: Option<std::io::PipeWriter>,
}

impl EofFixture {
    /// Spawn the leader (a process group of its own, marker in its command line only). The
    /// descendant is a second shell that, once it has exec'd, prints its own pid, then reads
    /// the gate (the leader's stdin, passed on explicitly) until EOF. Returns the fixture,
    /// the descendant's pid and the reader that carries its ready line.
    fn start(marker: &str) -> (Self, u32, std::io::BufReader<std::process::ChildStdout>) {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let (gate_reader, gate) = std::io::pipe().unwrap();
        let mut fixture = Self {
            leader: None,
            gate: Some(gate),
        };
        let mut leader = Command::new("sh")
            .arg("-c")
            // dash points a background command's stdin at /dev/null, so the pipe is kept on
            // fd 3 before the command is backgrounded and handed over from there.
            .arg(format!(
                "exec 3<&0; sh -c \"$0\" <&3 3<&- & wait # {marker}"
            ))
            .arg("echo $$; read _")
            .stdin(Stdio::from(gate_reader))
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut ready = std::io::BufReader::new(leader.stdout.take().unwrap());
        fixture.leader = Some(leader);
        let mut line = String::new();
        ready.read_line(&mut line).unwrap();
        let descendant = line.trim().parse().unwrap();
        (fixture, descendant, ready)
    }

    fn leader_pid(&self) -> u32 {
        self.leader.as_ref().unwrap().id()
    }

    /// End only the leader, through the handle that owns it, and reap it.
    fn end_leader(&mut self) {
        let mut leader = self.leader.take().unwrap();
        leader.kill().unwrap();
        leader.wait().unwrap();
    }

    fn close_gate(&mut self) {
        self.gate = None;
    }
}

impl Drop for EofFixture {
    fn drop(&mut self) {
        self.gate = None;
        if let Some(mut leader) = self.leader.take() {
            let _ = leader.kill();
            let _ = leader.wait();
        }
    }
}

/// Negative control for the process-tree check of the boundary observation: when the leader
/// is ended but a descendant that never names the marker survives, the command-line scan is
/// blind to it and the tree check reports it. The descendant ends only when the test closes
/// the write end of the pipe it waits on.
#[tokio::test(flavor = "multi_thread")]
async fn process_tree_check_reports_a_surviving_descendant_that_never_names_the_marker() {
    static NEXT_MARKER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let marker = format!(
        "0d-marker-{}-{}",
        std::process::id(),
        NEXT_MARKER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let (mut fixture, descendant, _ready) = EofFixture::start(&marker);
    let tree = boundary::process_tree(fixture.leader_pid()).unwrap();
    let leader = tree
        .iter()
        .find(|p| p.pid == fixture.leader_pid())
        .unwrap()
        .clone();
    let sleeper = tree.iter().find(|p| p.pid == descendant).unwrap().clone();
    assert!(leader.names(&marker));
    assert!(sleeper.cmdline.is_some() && !sleeper.names(&marker));
    assert_eq!(boundary::still_running(&tree).unwrap().len(), tree.len());

    fixture.end_leader();
    assert_eq!(
        boundary::processes_naming(&marker),
        0,
        "the command-line scan sees nothing"
    );
    let survivors = boundary::still_running(&tree).unwrap();
    assert!(
        survivors.contains(&sleeper) && !survivors.contains(&leader),
        "the tree check reports the surviving descendant: {survivors:?}"
    );

    fixture.close_gate();
    boundary::wait_until_gone(&tree).await;
    assert!(boundary::still_running(&tree).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_member_summary_refused_by_a_429_is_sent_again_to_the_next_member() {
    boundary_member_summary::product_member_summary_b_refused_again().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_member_summary_is_refused_before_commit_when_the_member_cannot_take_the_roles_settings()
 {
    boundary_member_summary::product_member_summary_refused_before_commit_for_unsendable_settings()
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_member_summary_passes_over_a_member_that_cannot_take_the_roles_settings() {
    boundary_member_summary::product_member_summary_passes_over_a_member_that_cannot_carry_the_role_limit()
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_member_summary_passes_over_a_member_that_is_not_set_up() {
    boundary_member_summary::product_member_summary_passes_over_a_member_that_is_not_set_up().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_member_summary_is_refused_when_the_copys_confirmed_part_was_changed() {
    boundary_member_summary::product_member_summary_refused_for_a_copy_the_refusal_does_not_explain(
        boundary_member_summary::Tamper::ConfirmedPart,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_member_summary_is_refused_when_the_copy_cannot_be_read() {
    boundary_member_summary::product_member_summary_refused_for_a_copy_the_refusal_does_not_explain(
        boundary_member_summary::Tamper::Unreadable,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_member_summary_is_refused_when_the_copy_holds_an_unconfirmed_answer() {
    boundary_member_summary::product_member_summary_refused_for_a_copy_the_refusal_does_not_explain(
        boundary_member_summary::Tamper::Unexplained,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_member_summary_is_refused_when_a_line_of_the_copy_has_no_role() {
    boundary_member_summary::product_member_summary_refused_for_a_copy_the_refusal_does_not_explain(
        boundary_member_summary::Tamper::NoRole,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_member_summary_is_refused_when_an_assistant_line_of_the_copy_is_empty() {
    boundary_member_summary::product_member_summary_refused_for_a_copy_the_refusal_does_not_explain(
        boundary_member_summary::Tamper::EmptyAssistant,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_member_summary_follows_a_copy_whose_input_text_differs_from_the_one_sent()
{
    boundary_member_summary::product_member_summary_ignores_what_the_copy_holds_of_the_input(
        boundary_member_summary::Swap::Input,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_member_summary_follows_a_copy_whose_result_text_differs_from_the_one_sent()
{
    boundary_member_summary::product_member_summary_ignores_what_the_copy_holds_of_the_input(
        boundary_member_summary::Swap::Result,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_transition_after_a_429_on_the_first_batch_of_a_new_session_continues_on_a_host_summary()
 {
    boundary_member_summary::product_member_summary_after_429_on_the_first_batch_of_a_new_session()
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_transition_after_a_429_to_another_profile_continues_on_a_host_summary() {
    boundary_member_summary::product_member_summary_after_429_on_another_profile(
        boundary_member_summary::FirstRequest,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_transition_after_a_429_on_the_results_step_to_another_profile_continues_on_a_host_summary()
 {
    boundary_member_summary::product_member_summary_after_429_on_another_profile(
        boundary_member_summary::ResultsStep,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_member_summary_is_refused_when_the_next_request_is_routed_to_another_member() {
    boundary_member_summary::product_member_summary_refused_when_the_next_request_is_routed_to_another_member()
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_transition_to_another_profile_without_a_429_is_refused() {
    boundary_member_summary::product_member_switch_to_another_profile_without_a_429_is_refused()
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_model_selection_of_another_profile_is_refused_on_resume() {
    boundary_member_summary::product_model_selection_of_another_profile_is_refused_on_resume()
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_member_summary_follows_a_refused_image_input() {
    boundary_host::product_member_summary_follows_a_refused_input_whatever_the_copy_holds_of_it(
        boundary_host::RefusedInput::Image,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_member_summary_follows_a_refused_queued_input() {
    boundary_host::product_member_summary_follows_a_refused_input_whatever_the_copy_holds_of_it(
        boundary_host::RefusedInput::Queued,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_transition_after_a_429_on_the_results_step_of_a_summarized_session_continues_on_the_next_member()
 {
    boundary_member_summary::product_member_summary_after_429_on_the_results_step_of_a_summarized_session()
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_discord_candidate_for_a_waiting_lead_is_one_tail_append_and_the_next_turn_reuses_it() {
    boundary_candidate::candidate_for_a_waiting_lead().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_answering_a_discord_candidate_with_send_is_recorded_and_the_next_turn_reuses_the_input()
 {
    boundary_candidate::lead_answers_a_candidate_with_send().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_discord_intake_takes_a_recorded_outcome_as_one_tail_append_and_the_next_turn_reuses_it()
{
    boundary_candidate::intake_takes_a_recorded_outcome().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_member_summary_moves_to_another_profile_and_account() {
    boundary_host::product_member_summary_moves_to_another_profile_and_account(
        boundary_host::RefusedAt::NewInput,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_member_summary_moves_to_another_profile_and_account_on_the_results_step() {
    boundary_host::product_member_summary_moves_to_another_profile_and_account(
        boundary_host::RefusedAt::ResultsStep,
    )
    .await;
}
