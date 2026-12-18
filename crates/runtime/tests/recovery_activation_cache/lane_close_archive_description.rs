//! The lane lead's `lane_close` description before an explicit close started a grace period
//! instead of archiving the lane at once: the whole spec as that build declared it, recorded in
//! `predecessor-lane-close-tool.json`. Only its description changed; the schema, the handler and
//! every other tool are as they were.
//!
//! The dedicated transition tests take the build on `main` before the close-clearing sentences
//! as the old build: its `lane_close` is that record with the grace-period sentence, and its
//! `lane_list` is the current spec with the sentence it had then. That build already marked its
//! tools for the Codex projection, so the old catalog keeps the marks and the Codex wire differs
//! by the two descriptions alone.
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

/// `lane_close` as `main` declared it before the close-clearing sentences: the recorded spec
/// with the grace-period sentence that build already had.
fn main_close_tool() -> ToolSpec {
    let mut tool = predecessor_tool();
    assert!(tool.description.contains(OLD) && tool.description.contains(CLEAR_OLD));
    tool.description = tool.description.replacen(OLD, NEW, 1);
    tool
}

/// The whole `lane_list` description as `main` declared it, so a change to any other part of it
/// is not hidden by deriving the old text from the current one.
const MAIN_LIST_DESCRIPTION: &str = "Read managed lanes in latest real-activity order (lane ID breaks ties), at most 20 entries/16 KiB. By default a lane whose close currently stands is left out; pass include_closed:true to list closed lanes too. Each entry's closed is true while its close stands as of this read; a new input or report to the lane clears the close and it is listed again by default. Continue with next_cursor and the same filter and include_closed; stale_cursor (also when a lane in the listing was closed meanwhile) requires a fresh listing. Reports are bounded self-reports, not verified completion. Each entry carries the management_revision and request_revision that lane_close takes as expected_*; a Ready notification carries request_revision as of that report. Pass notifications_after (empty string starts) to read durable notification references instead of lanes, at most 20/16 KiB including acknowledged notices; follow next_notifications_after until empty. Do not combine notification mode with lane cursor/filter or include_closed:true. Reads do not update activity or wake anyone.";

/// `lane_list` as `main` declared it: the current spec (schema unchanged by this change) with
/// the description it had then.
fn main_list_tool(current: &ToolSpec) -> ToolSpec {
    assert!(MAIN_LIST_DESCRIPTION.contains(LIST_OLD));
    let mut tool = current.clone();
    tool.description = MAIN_LIST_DESCRIPTION.into();
    tool
}

/// The catalog of the build on `main`: `lane_close` and `lane_list` as it described them, every
/// other tool as it is now.
pub(super) fn old_tools(current: &[ToolSpec]) -> Vec<ToolSpec> {
    current
        .iter()
        .map(|tool| match tool.name.as_str() {
            "lane_close" => main_close_tool(),
            "lane_list" => main_list_tool(tool),
            _ => tool.clone(),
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

/// The two tools whose description this change rewrote.
const DESCRIBED: [&str; 2] = ["lane_close", "lane_list"];

/// `tools` as sent on the wire with the descriptions of [`DESCRIBED`] removed and those
/// descriptions returned by tool name: everything else, schema projection included, is left as
/// sent.
fn without_descriptions(
    tools: &Value,
) -> (Value, std::collections::BTreeMap<&'static str, String>) {
    let mut tools = tools.clone();
    let mut found = std::collections::BTreeMap::new();
    for tool in tools.as_array_mut().unwrap() {
        let function = if tool["function"].is_object() {
            &mut tool["function"]
        } else {
            tool
        };
        for name in DESCRIBED {
            if function["name"] == name {
                let text = function
                    .as_object_mut()
                    .unwrap()
                    .remove("description")
                    .and_then(|text| text.as_str().map(str::to_owned))
                    .expect("a described tool carries its description");
                found.insert(name, text);
            }
        }
    }
    assert_eq!(
        found.len(),
        DESCRIBED.len(),
        "both tools are in the sent tools"
    );
    (tools, found)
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
        if !DESCRIBED.contains(&before.name.as_str()) {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
    // Only the two descriptions differ, each by its own close-clearing sentence.
    for name in DESCRIBED {
        let before = old.iter().find(|tool| tool.name == name).unwrap();
        let after = new.iter().find(|tool| tool.name == name).unwrap();
        assert_ne!(before.description, after.description);
        let (from, to) = match name {
            "lane_close" => (CLEAR_OLD, CLEAR_NEW),
            _ => (LIST_OLD, LIST_NEW),
        };
        assert!(before.description.contains(from), "{name} before");
        assert_eq!(
            before.description.replacen(from, to, 1),
            after.description,
            "{name} changed by the close-clearing sentence only"
        );
        // Everything but the description is the previous build's spec.
        let mut unchanged = after.clone();
        unchanged.description = before.description.clone();
        assert_eq!(before, &unchanged, "{name} differs by its description only");
    }
    // The tools actually sent before and after the boundary differ in those descriptions only:
    // on the Codex wire too, where an unmarked old catalog would also change the schema.
    let (sent_before, old_text) = without_descriptions(&requests[boundary - 1]["tools"]);
    let (sent_after, new_text) = without_descriptions(&requests[boundary]["tools"]);
    assert_eq!(sent_before, sent_after);
    for name in DESCRIBED {
        let described = |tools: &[ToolSpec]| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .unwrap()
                .description
                .clone()
        };
        assert_eq!(old_text[name], described(old), "{name} as sent before");
        assert_eq!(new_text[name], described(new), "{name} as sent after");
    }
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
