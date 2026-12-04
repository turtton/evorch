//! `lane_open` gained `plan_task_id` and a sentence on the leaf that follows the lane. A
//! conversation that already called `plan_read` under the previous build meets a build whose
//! effective catalog differs only in that one tool: a tools-only, one-request cache boundary on
//! both the planned handoff and the non-handoff restart. The previous definition is the recorded
//! ToolSpec of the predecessor build (`predecessor-lane-open-plan-link.json`), not derived from
//! the successor. Only catalog selection of the predecessor is emulated, as in the other catalog
//! scenarios; the request encoding, HTTP, input-derived cache and recovery activation are
//! production paths.
use super::plan_description::wire_description;
use super::*;
use providers::ToolSpec;

const LANE_OPEN: &str = "lane_open";
const SENTENCE: &str = "A leaf of this conversation's plan follows the lane's public state; without plan_task_id, a top-level leaf is created for it.";

fn recorded() -> ToolSpec {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-lane-open-plan-link.json");
    let tools: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(tools.len(), 1);
    tools.into_iter().next().unwrap()
}

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let old = recorded();
    successor
        .iter()
        .map(|tool| {
            if tool.name == LANE_OPEN {
                old.clone()
            } else {
                tool.clone()
            }
        })
        .collect()
}

/// The independent wire view of the boundary: each side carries its own build's definitions,
/// only `lane_open` differs, and everything that was sent stays as sent.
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
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);
    let find = |tools: &[ToolSpec]| {
        tools
            .iter()
            .find(|tool| tool.name == LANE_OPEN)
            .expect("lane_open is in the catalog")
            .clone()
    };
    let (was, is) = (find(old), find(new));
    assert_eq!(
        wire_description(&before["tools"], LANE_OPEN),
        was.description
    );
    assert_eq!(wire_description(&after["tools"], LANE_OPEN), is.description);
    // The only text added is the one sentence, appended.
    // Words the question-group change later put into the same sentence about question routing
    // (proven against its own predecessor by `ask_user_schema`).
    let was_description = was.description.replace(
        "Attached root questions go",
        "Attached and summary lane root questions go",
    );
    assert_eq!(
        is.description,
        format!("{was_description} {SENTENCE}"),
        "lane_open description"
    );
    assert!(was.input_schema["properties"].get("plan_task_id").is_none());
    assert_eq!(
        is.input_schema["properties"]["plan_task_id"]["type"],
        "string"
    );
    let mut without = is.input_schema.clone();
    without["properties"]
        .as_object_mut()
        .unwrap()
        .remove("plan_task_id");
    assert_eq!(was.input_schema, without, "no other schema field changed");
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new), "tool order");
    for tool in new {
        if tool.name != LANE_OPEN {
            assert!(old.contains(tool), "{} changed", tool.name);
        }
    }

    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    let sent = before[history].as_array().unwrap();
    assert!(
        sent.iter()
            .any(|item| item.to_string().contains("predecessor-plan-read")),
        "the predecessor's plan_read call and result are in the sent prefix"
    );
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
        assert!(
            !request[history]
                .to_string()
                .contains(super::super::plan_cache::NOTICE),
            "a wording change is not a plan notice"
        );
    }
    for pair in requests[boundary..].windows(2) {
        assert_eq!(pair[0]["tools"], pair[1]["tools"], "one boundary only");
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
}

#[tokio::test]
async fn planned_lane_open_plan_link_boundary_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        // A same-build restart cannot change the catalog; only a new build may.
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::LaneOpenPlanLink,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn non_handoff_lane_open_plan_link_change_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        super::plan_description::non_handoff_with(
            wire,
            super::plan_description::Predecessor::LaneOpen,
        )
        .await;
    }
}
