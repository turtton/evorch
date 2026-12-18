//! The lane lead's `lane_detach` description before a person could move a lane to another lead
//! and before a reattach restored the policy the lane had: the whole spec as the previous build
//! declared it, recorded in `predecessor-lane-detach-tool.json`. Only its description changed;
//! the schema, the handler and every other tool are as they were. The tool has no optional
//! field, so neither build marks it for the Codex projection and the Codex wire differs by the
//! description alone.
use super::*;
use providers::ToolSpec;

const OLD: &str = "Detach a lane, ending lead management without closing or stopping it. Only its current lane-external root Orchestrator lead may call this. Reattachment is a human sidebar drag-and-drop only, never a tool. Use the observed management revision and a unique operation_id; identical retries replay the original result.";
const NEW: &str = "Detach a lane, ending lead management without closing or stopping it. Only its current lane-external root Orchestrator lead may call this. Only a person can give the lane a lead again (by dragging it onto a root Orchestrator in the sidebar, or with Reattach on the Lanes screen), which restores the policy it had before detaching; a person can also move a managed lane to another lead by dragging it in the sidebar. No tool can do either. Use the observed management revision and a unique operation_id; identical retries replay the original result.";

fn predecessor_tool() -> ToolSpec {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-lane-detach-tool.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

pub(super) fn old_tools(current: &[ToolSpec]) -> Vec<ToolSpec> {
    let predecessor = predecessor_tool();
    current
        .iter()
        .map(|tool| {
            if tool.name == "lane_detach" {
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
    if name != "lane_detach" {
        return None;
    }
    assert!(
        description == OLD,
        "recorded {name} description does not match its predecessor"
    );
    Some(NEW.to_owned())
}

/// A catalog recorded before this change, taken as the successor has `lane_detach`.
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
            if text == OLD {
                *text = NEW.to_owned();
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

/// `tools` as sent on the wire with the description of `lane_detach` removed and that tool's
/// description returned: everything else, schema projection included, is left as sent.
fn without_lane_detach_description(tools: &Value) -> (Value, String) {
    let mut tools = tools.clone();
    let mut found = None;
    for tool in tools.as_array_mut().unwrap() {
        let function = if tool["function"].is_object() {
            &mut tool["function"]
        } else {
            tool
        };
        if function["name"] == "lane_detach" {
            found = function
                .as_object_mut()
                .unwrap()
                .remove("description")
                .and_then(|text| text.as_str().map(str::to_owned));
        }
    }
    (tools, found.expect("lane_detach is in the sent tools"))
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
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new));
    assert!(
        new.iter().any(|tool| tool.name == "lane_detach"),
        "the lane lead's catalog must carry lane_detach"
    );
    for (before, after) in old.iter().zip(new) {
        if before.name != "lane_detach" {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
    let old_detach = old.iter().find(|tool| tool.name == "lane_detach").unwrap();
    let new_detach = new.iter().find(|tool| tool.name == "lane_detach").unwrap();
    assert_ne!(old_detach.description, new_detach.description);
    assert_eq!(
        rewrite_description("lane_detach", &old_detach.description).as_deref(),
        Some(new_detach.description.as_str()),
        "the description is the one text the build replaced"
    );
    // Everything but that one description is the previous build's `lane_detach`.
    let mut unchanged = new_detach.clone();
    unchanged.description = old_detach.description.clone();
    assert_eq!(old_detach, &unchanged);
    // The tools actually sent before and after the boundary differ in that description only.
    let (sent_before, old_text) = without_lane_detach_description(&requests[boundary - 1]["tools"]);
    let (sent_after, new_text) = without_lane_detach_description(&requests[boundary]["tools"]);
    assert_eq!(sent_before, sent_after);
    assert_eq!(old_text, old_detach.description);
    assert_eq!(new_text, new_detach.description);
    super::output_attachment_schema::assert_tools_only(wire, requests, boundary, recorded, new);
}

#[tokio::test]
async fn planned_lane_detach_description_boundary_and_unchanged_build_reuse() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::LaneDetach).await;
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::LaneDetachUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn non_handoff_lane_detach_description_restart_keeps_history_and_reuses_prefix() {
    super::output_attachment_schema::non_handoff_marked_schema_case_with(
        || wait_schema::PredecessorCatalog {
            lane_detach: true,
            ..Default::default()
        },
        old_tools,
        assert_transition,
    )
    .await;
}
