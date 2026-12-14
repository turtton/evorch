//! `delegate` gained `plan_task_id` and a sentence on the leaf that follows the child, and
//! `plan_update` a sentence on tracked leaves; `plan_read` replaced its top-level `oneOf`
//! (dropped by some provider wires) with flat properties and a sentence on `view`. A
//! conversation that already called `plan_read` under the previous build meets a build whose
//! effective catalog differs only in those three tools: a tools-only, one-request cache
//! boundary on both the planned handoff and the
//! non-handoff restart. The previous definitions are the recorded ToolSpecs of the predecessor
//! build (`predecessor-plan-link-tools.json`), not derived from the successor. Only catalog
//! selection of the predecessor is emulated, as in the other catalog scenarios; the request
//! encoding, HTTP, input-derived cache and recovery activation are production paths.
use super::plan_description::wire_description;
use super::*;
use providers::ToolSpec;

const DELEGATE: &str = "delegate";
const READ: &str = "plan_read";
const UPDATE: &str = "plan_update";

fn recorded() -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-plan-link-tools.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let old = recorded();
    successor
        .iter()
        .map(|tool| {
            old.iter()
                .find(|old| old.name == tool.name)
                .unwrap_or(tool)
                .clone()
        })
        .collect()
}

/// The independent wire view of the boundary: each side carries its own build's definitions,
/// only `delegate`, `plan_read` and `plan_update` differ, and everything that was sent stays as sent.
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
    let find = |tools: &[ToolSpec], name: &str| {
        tools
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("{name} is not in the catalog"))
            .clone()
    };
    for name in [DELEGATE, READ, UPDATE] {
        let (was, is) = (find(old, name), find(new, name));
        assert_ne!(
            was.description, is.description,
            "{name} text did not change"
        );
        assert_eq!(wire_description(&before["tools"], name), was.description);
        assert_eq!(wire_description(&after["tools"], name), is.description);
    }
    // `plan_read` left its top-level `oneOf`, which the Anthropic and Chat Completions wires
    // drop whole, for flat top-level properties the model can see.
    let (read_was, read_is) = (find(old, READ), find(new, READ));
    assert!(read_was.input_schema["oneOf"].is_array());
    assert!(read_was.input_schema.get("properties").is_none());
    assert!(read_is.input_schema.get("oneOf").is_none());
    assert_eq!(read_is.input_schema["required"], json!(["view"]));
    for property in ["view", "cursor", "limit", "task_id"] {
        assert!(read_is.input_schema["properties"].get(property).is_some());
    }
    assert!(
        find(old, DELEGATE).input_schema["properties"]
            .get("plan_task_id")
            .is_none(),
        "the recorded predecessor has no plan_task_id"
    );
    assert_eq!(
        find(new, DELEGATE).input_schema["properties"]["plan_task_id"]["type"],
        "string"
    );
    assert_eq!(
        find(old, UPDATE).input_schema,
        find(new, UPDATE).input_schema,
        "plan_update schema"
    );
    // What the schema cannot say stays in the descriptions.
    let update = wire_description(&after["tools"], UPDATE);
    assert!(update.contains("128 nodes, depth 8, 128 KiB"));
    assert!(update.contains("ends tracking"));
    assert!(wire_description(&after["tools"], DELEGATE).contains("plan_task_id"));
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new), "tool order");
    for tool in new {
        if ![DELEGATE, READ, UPDATE].contains(&tool.name.as_str()) {
            assert_eq!(find(old, &tool.name), *tool, "{} changed", tool.name);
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
async fn planned_plan_link_tool_boundary_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        // A same-build restart cannot change the catalog; only a new build may.
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::PlanLink,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn non_handoff_plan_link_tool_change_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        super::plan_description::non_handoff(wire, true).await;
    }
}

/// The sentence `delegate` gained after the earlier predecessors the other catalog scenarios
/// record, so that they can still tell their own change from this one.
pub(super) const DELEGATE_PLAN_SENTENCE: &str = " A leaf of this conversation's plan follows the child's public state; without plan_task_id, a top-level leaf is created for it.";

/// `delegate`'s schema as it was before `plan_task_id`.
pub(super) fn without_plan_link(schema: &Value) -> Value {
    let mut schema = schema.clone();
    schema["properties"]
        .as_object_mut()
        .unwrap()
        .remove("plan_task_id");
    schema
}
