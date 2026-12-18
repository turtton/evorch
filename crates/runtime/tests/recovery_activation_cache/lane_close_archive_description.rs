//! The lane lead's `lane_close` description before an explicit close started a grace period
//! instead of archiving the lane at once: the whole spec as the previous build declared it,
//! recorded in `predecessor-lane-close-tool.json`. Only its description changed; the schema, the
//! handler and every other tool are as they were. That build already marked its tools for the
//! Codex projection, so the old catalog keeps the marks and the Codex wire differs by the
//! description alone.
use super::*;
use providers::ToolSpec;

const OLD: &str = "Archives the lane thread and its descendants (not the lead), pauses their PR monitoring, and allows idle scratch and attachments to be collected.";
const NEW: &str = "At once, pauses the lane thread's PR monitoring and auto-fix, holds the user's reminders and cancels undelivered agent reminders. After the closed-lane archive grace period set by the user (never, when that setting is off), archives the lane thread and its descendants (not the lead), which also pauses their PR monitoring, and lets idle scratch and attachments be collected.";
/// The sentence on what clears a close, as the previous build had it, and the sentences that
/// followed it once recovery diagnostics and pre-close input stopped lifting a close.
const CLEAR_OLD: &str = "after new lane input, a new report or a brief or management change the close is cleared and the same arguments are rejected as stale_request (never closed again silently).";
const CLEAR_NEW: &str = "after new lane input, a new report or a brief or management change the close is cleared and the same arguments are rejected as stale_request (never closed again silently). Two things leave a standing close in place: runtime recovery or failure diagnostics (Harness reports restore_failed, chat_resume_required, activated_claim_requires_chat_resume, setup_required, runtime_failed), which are still recorded and visible, and input that already existed when the close was made (such as a pending Answer delivered after a restore).";

/// The same for the `lane_list` description.
const LIST_OLD: &str =
    "a new input or report to the lane clears the close and it is listed again by default.";
const LIST_NEW: &str = "a new input or report to the lane clears the close and it is listed again by default; runtime recovery or failure diagnostics and input that already existed when the close was made (such as a pending Answer delivered after a restore) leave the close standing.";

fn rewrite_text(text: &str) -> String {
    text.replacen(OLD, NEW, 1)
        .replacen(CLEAR_OLD, CLEAR_NEW, 1)
        .replacen(LIST_OLD, LIST_NEW, 1)
}

fn predecessor_tool() -> ToolSpec {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-lane-close-tool.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

pub(super) fn old_tools(current: &[ToolSpec]) -> Vec<ToolSpec> {
    let predecessor = predecessor_tool();
    current
        .iter()
        .map(|tool| {
            if tool.name == "lane_close" {
                predecessor.clone()
            } else {
                tool.clone()
            }
        })
        .collect()
}

pub(super) fn legacy_call() -> ScriptedResponse {
    call("old-inbox", "inbox", json!({}))
}

fn rewrite_description(name: &str, description: &str) -> Option<String> {
    let recorded = match name {
        "lane_close" => description.contains(OLD) && description.contains(CLEAR_OLD),
        "lane_list" => description.contains(LIST_OLD),
        _ => return None,
    };
    assert!(
        recorded,
        "recorded {name} description does not match its predecessor"
    );
    Some(rewrite_text(description))
}

/// A catalog recorded before this change, taken as the successor has `lane_close`.
pub(super) fn take_rewritten(expected: &mut [ToolSpec]) {
    for tool in expected {
        if let Some(description) = rewrite_description(&tool.name, &tool.description) {
            tool.description = description;
        }
    }
}

fn rewrite_value(value: &mut Value) {
    match value {
        Value::String(text) => {
            if text.contains(OLD) || text.contains(LIST_OLD) {
                *text = rewrite_text(text);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(rewrite_value),
        Value::Object(fields) => fields.values_mut().for_each(rewrite_value),
        _ => {}
    }
}

pub(super) fn take_rewritten_wire(expected: &mut Value) {
    rewrite_value(expected);
}

pub(super) fn expected_description(name: &str, description: &Value) -> Option<Value> {
    rewrite_description(name, description.as_str()?).map(Value::String)
}

/// `tools` as sent on the wire with the description of `lane_close` removed and that tool's
/// description returned: everything else, schema projection included, is left as sent.
fn without_lane_close_description(tools: &Value) -> (Value, String) {
    let mut tools = tools.clone();
    let mut found = None;
    for tool in tools.as_array_mut().unwrap() {
        let function = if tool["function"].is_object() {
            &mut tool["function"]
        } else {
            tool
        };
        if function["name"] == "lane_close" {
            found = function
                .as_object_mut()
                .unwrap()
                .remove("description")
                .and_then(|text| text.as_str().map(str::to_owned));
        }
    }
    (tools, found.expect("lane_close is in the sent tools"))
}

pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    assert_eq!(old, old_tools(new));
    let recorded = old;
    assert!(
        recorded
            .iter()
            .any(|tool| tool.name == "lane_close" && tool.codex_nullable_closed_v1),
        "the previous build's lane_close carries the Codex mark"
    );
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new));
    assert!(
        new.iter().any(|tool| tool.name == "lane_close"),
        "the lane lead's catalog must carry lane_close"
    );
    for (before, after) in old.iter().zip(new) {
        if before.name != "lane_close" {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
    let old_close = old.iter().find(|tool| tool.name == "lane_close").unwrap();
    let new_close = new.iter().find(|tool| tool.name == "lane_close").unwrap();
    assert_ne!(old_close.description, new_close.description);
    assert_eq!(
        rewrite_description("lane_close", &old_close.description).as_deref(),
        Some(new_close.description.as_str()),
        "the description changed by the archive grace and the close-clearing sentences"
    );
    // Everything but that one description is the previous build's `lane_close`.
    let mut unchanged = new_close.clone();
    unchanged.description = old_close.description.clone();
    assert_eq!(old_close, &unchanged);
    // The tools actually sent before and after the boundary differ in that description only:
    // on the Codex wire too, where an unmarked old catalog would also change the schema.
    let (sent_before, old_text) = without_lane_close_description(&requests[boundary - 1]["tools"]);
    let (sent_after, new_text) = without_lane_close_description(&requests[boundary]["tools"]);
    assert_eq!(sent_before, sent_after);
    assert_eq!(old_text, old_close.description);
    assert_eq!(new_text, new_close.description);
    super::output_attachment_schema::assert_tools_only(wire, requests, boundary, recorded, new);
}

#[tokio::test]
async fn planned_lane_close_description_boundary_and_unchanged_build_reuse() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::LaneClose).await;
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::LaneCloseUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn non_handoff_lane_close_description_restart_keeps_history_and_reuses_prefix() {
    super::output_attachment_schema::non_handoff_marked_schema_case_with(
        || wait_schema::PredecessorCatalog {
            lane_close: true,
            ..Default::default()
        },
        old_tools,
        assert_transition,
    )
    .await;
}
