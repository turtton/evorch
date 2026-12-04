//! Offline observations for ADR 0048 1B-b2 G1. These describe the pinned SDK,
//! not new product support for the boundary (PRs 1a/1b/2/6/7).
#![cfg(target_os = "linux")]
#[path = "claude_agent_sdk_support/boundary.rs"]
mod boundary;
#[path = "claude_agent_sdk_support/boundary_host.rs"]
mod boundary_host;
mod claude_agent_sdk_support;
use claude_agent_sdk_support::*;

#[tokio::test(flavor = "multi_thread")]
async fn host_provider_refuses_user_images_before_dispatch() {
    boundary_host::product_image_refusals().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_manual_compaction_does_not_reach_the_sdk() {
    boundary_host::product_manual_compaction().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_plain_slash_compact_can_invoke_the_cli_command_without_a_host_boundary() {
    boundary_host::product_slash_as_user_data().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn host_role_chain_transition_is_refused_before_opus_wire() {
    boundary_host::product_role_chain_boundary().await;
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

fn last_user(request: &Recorded) -> &[Value] {
    let last = request.body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    last["content"].as_array().unwrap()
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

fn assert_catalog(observation: &Observation) {
    let catalog = json!([{"name":"read", "description":HOST_TOOL_DESCRIPTION, "inputSchema":host_tool_schema()}]);
    let actual = events(observation, "mcp-catalog");
    assert!(!actual.is_empty());
    for event in actual {
        assert_eq!(event["tools"], catalog);
    }
    for wire in &observation.wire {
        assert_eq!(
            wire.body["tools"],
            json!([{"name":"mcp__evorch__read", "description":HOST_TOOL_DESCRIPTION, "input_schema":host_tool_schema()}])
        );
    }
}

fn assert_normal_prefix(previous: &Recorded, next: &Recorded) {
    let expected = continuity::host_messages(previous);
    let actual = continuity::host_messages(next);
    assert!(
        actual.starts_with(&expected),
        "history must be an ordered prefix"
    );
    assert_eq!(previous.body["tools"], next.body["tools"]);
    assert!(
        next.cached_bytes + 32 * mock::BYTES_PER_TOKEN >= previous.prompt_bytes,
        "only {} of {} input bytes reused",
        next.cached_bytes,
        previous.prompt_bytes
    );
}

fn assert_paired_tool(observation: &Observation, ordinal: usize) -> &Value {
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
    let result = &last_user(&observation.wire[ordinal - 1])[0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], id);
    assert_ne!(result["is_error"], true);
    assert_eq!(
        result["content"][0]["text"].as_str().unwrap().trim_end(),
        "tool-output:fixture"
    );
    result
}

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

#[tokio::test(flavor = "multi_thread")]
async fn tool_image_comparison_is_nested_in_the_matching_result() {
    let o = observe("tool-image", 2).await;
    assert_eq!(o.wire.len(), 2);
    assert_catalog(&o);
    let result = assert_paired_tool(&o, 2);
    assert_wire_image(&result["content"][1], PNG);
    assert!(!last_user(&o.wire[1]).iter().any(|b| b["type"] == "image"));
}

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
