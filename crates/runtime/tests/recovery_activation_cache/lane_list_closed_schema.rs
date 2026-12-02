//! `lane_list` gained the optional `include_closed` and now leaves closed lanes out by
//! default. A conversation that already called `lane_list` under the previous build meets a
//! build whose effective catalog differs only in that one tool: a tools-only, one-request cache
//! boundary on both the planned handoff and the non-handoff restart. The previous definition
//! is the recorded ToolSpec of the predecessor build (`predecessor-lane-list-closed.json`,
//! "B"), not derived from the successor. Only catalog selection of the predecessor is emulated,
//! as in the other catalog scenarios; the request encoding, HTTP, input-derived cache and
//! recovery activation are production paths.
use super::lane_revision_description::{Case, non_handoff_restart};
use super::plan_description::wire_description;
use super::*;
use providers::ToolSpec;

const LANE_LIST: &str = "lane_list";
const CALL_ID: &str = "closed-lane-list";

pub(super) fn recorded() -> ToolSpec {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-lane-list-closed.json");
    let tools: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(tools.len(), 1);
    tools.into_iter().next().unwrap()
}

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let old = recorded();
    successor
        .iter()
        .map(|tool| {
            if tool.name == LANE_LIST {
                old.clone()
            } else {
                tool.clone()
            }
        })
        .collect()
}

pub(super) fn legacy_call() -> ScriptedResponse {
    call(CALL_ID, LANE_LIST, json!({}))
}

/// The independent wire view of the boundary: each side carries its own build's definitions,
/// only `lane_list` differs (its description and the one optional property), and everything
/// that was sent, the legacy `lane_list({})` call and its result included, stays as sent.
pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    let before = &requests[boundary - 1];
    let after = &requests[boundary];
    assert_eq!(before["tools"], wait_schema::wire_tools(wire, old));
    assert_eq!(after["tools"], wait_schema::wire_tools(wire, new));
    assert_eq!(
        old,
        super::nullable_oracle::predecessor(old_tools(new)),
        "the old catalog is the recorded one"
    );
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);
    let find = |tools: &[ToolSpec]| {
        tools
            .iter()
            .find(|tool| tool.name == LANE_LIST)
            .expect("lane_list is in the catalog")
            .clone()
    };
    let (was, is) = (find(old), find(new));
    assert_eq!(
        wire_description(&before["tools"], LANE_LIST),
        was.description
    );
    assert_eq!(wire_description(&after["tools"], LANE_LIST), is.description);
    assert_ne!(was.description, is.description);
    assert!(!was.description.contains("include_closed"));
    for word in ["include_closed", "closed", "stale_cursor"] {
        assert!(is.description.contains(word), "{word}");
    }

    // The schema differs by exactly one optional boolean property.
    assert!(
        was.input_schema["properties"]
            .get("include_closed")
            .is_none()
    );
    assert_eq!(
        is.input_schema["properties"]["include_closed"],
        json!({"type":"boolean","default":false})
    );
    let mut without = is.input_schema.clone();
    without["properties"]
        .as_object_mut()
        .unwrap()
        .remove("include_closed");
    assert_eq!(was.input_schema, without, "no other schema field changed");
    assert_eq!(is.input_schema["required"], json!([]));

    // Nothing else moved: same tools in the same order, every other definition equal.
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new), "tool order");
    for tool in new {
        if tool.name != LANE_LIST {
            assert!(old.contains(tool), "{} changed", tool.name);
        }
    }

    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    let sent = before[history].as_array().unwrap();
    // The pre-change call and its result are in the prefix exactly as they were sent.
    let (arguments, outputs) = if matches!(wire, Wire::ChatCompletions) {
        let call = sent
            .iter()
            .find_map(|m| {
                m["tool_calls"]
                    .as_array()?
                    .iter()
                    .find(|c| c["id"] == CALL_ID)
            })
            .unwrap();
        assert_eq!(call["function"]["name"], LANE_LIST);
        let outputs = sent
            .iter()
            .filter(|m| m["role"] == "tool" && m["tool_call_id"] == CALL_ID)
            .map(|m| m["content"].clone())
            .collect::<Vec<_>>();
        (call["function"]["arguments"].clone(), outputs)
    } else {
        let call = sent
            .iter()
            .find(|m| m["type"] == "function_call" && m["call_id"] == CALL_ID)
            .unwrap();
        assert_eq!(call["name"], LANE_LIST);
        let outputs = sent
            .iter()
            .filter(|m| m["type"] == "function_call_output" && m["call_id"] == CALL_ID)
            .map(|m| m["output"].clone())
            .collect::<Vec<_>>();
        (call["arguments"].clone(), outputs)
    };
    assert_eq!(
        arguments,
        json!("{}"),
        "arguments are the exact sent string"
    );
    assert_eq!(outputs.len(), 1, "one result for the call");

    let stable = |request: &Value| {
        let mut object = request.as_object().unwrap().clone();
        object.remove("tools");
        object.remove(history);
        object
    };
    for request in &requests[boundary..] {
        assert_eq!(&request[history].as_array().unwrap()[..sent.len()], sent);
        assert_eq!(
            stable(request),
            stable(before),
            "system/settings/affinity are not a boundary"
        );
    }
    for pair in requests[..boundary].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
    for pair in requests[boundary..].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
        assert_eq!(pair[0]["tools"], pair[1]["tools"], "one boundary only");
    }
}

#[tokio::test]
async fn planned_lane_list_closed_boundary_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        // A same-build restart cannot change the catalog; only a new build may.
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::LaneListClosed,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn non_handoff_lane_list_closed_change_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        non_handoff_restart(wire, Case::ListClosed).await;
    }
}
