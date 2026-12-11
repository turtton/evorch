//! The Orchestrator's `delegate` tool before the Planner branch described its own scratch
//! (#1550): the whole spec as the previous build declared it, recorded in
//! `predecessor-planner-delegate-tool.json`. Only the description of that branch changed.
use super::*;
use providers::ToolSpec;

pub(super) fn old_tools(current: &[ToolSpec]) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-planner-delegate-tool.json");
    let predecessor: ToolSpec = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    current
        .iter()
        .map(|tool| {
            if tool.name == "delegate" {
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

/// The branch description of `role` inside the delegate target schema, taken out of `schema`.
fn take_branch_description(schema: &mut Value, role: &str) -> String {
    let branch = schema["properties"]["target"]["anyOf"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|branch| branch["properties"]["role"]["const"] == role)
        .unwrap();
    branch
        .as_object_mut()
        .unwrap()
        .remove("description")
        .and_then(|text| text.as_str().map(str::to_owned))
        .unwrap()
}

pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    assert_eq!(old, super::nullable_oracle::predecessor(old_tools(new)));
    let recorded = old;
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new));
    for (before, after) in old.iter().zip(new) {
        if before.name != "delegate" {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
    let old_delegate = old.iter().find(|tool| tool.name == "delegate").unwrap();
    let new_delegate = new.iter().find(|tool| tool.name == "delegate").unwrap();
    let mut old_schema = old_delegate.input_schema.clone();
    let mut new_schema = new_delegate.input_schema.clone();
    // The Worker branch came later; `module_fix_category` proves it against its own predecessor.
    let mut rewritten = [old_delegate.clone()];
    crate::module_fix_delegate_fixture::take_rewritten(&mut rewritten);
    old_schema.clone_from(&rewritten[0].input_schema);
    let before = take_branch_description(&mut old_schema, "planner");
    let after = take_branch_description(&mut new_schema, "planner");
    assert!(before.contains("Cannot create/edit files, run shell commands"));
    assert!(after.contains("own scratch directory"));
    // Everything but that one description is the previous build's `delegate`.
    assert_eq!(old_schema, new_schema);
    assert_eq!(old_delegate.description, new_delegate.description);
    super::output_attachment_schema::assert_tools_only(wire, requests, boundary, recorded, new);
}

#[tokio::test]
async fn planned_planner_delegate_description_boundary_and_unchanged_build_reuse() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::PlannerDelegate).await;
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::PlannerDelegateUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn non_handoff_planner_delegate_description_restart_keeps_history_and_reuses_prefix() {
    super::output_attachment_schema::non_handoff_schema_case_with(
        || wait_schema::PredecessorCatalog {
            planner_delegate: true,
            ..Default::default()
        },
        old_tools,
        assert_transition,
    )
    .await;
}

/// The Planner branch of `delegate` as this change words it, written out as the successor's
/// definition so that the tests of earlier boundaries compare against a fixed text.
const SUCCESSOR_PLANNER_DESCRIPTION: &str = "Create a plan from read-only investigation of the project and return it in the final response body. When the runtime can sandbox it, it may also try things out and measure in its own scratch directory; nothing there reaches the project or you, so measurements arrive only in the body. Cannot change project files or delegate. Omit category; plan-review belongs to reviewer.";

/// The Planner branch description of the recorded `delegate`.
fn predecessor_planner_description() -> String {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-planner-delegate-tool.json");
    let mut delegate: ToolSpec = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    take_branch_description(&mut delegate.input_schema, "planner")
}

fn replace(value: &mut Value, old: &str) {
    match value {
        Value::String(text) if text == old => {
            *text = SUCCESSOR_PLANNER_DESCRIPTION.to_owned();
        }
        Value::Array(items) => items.iter_mut().for_each(|item| replace(item, old)),
        Value::Object(fields) => fields.values_mut().for_each(|item| replace(item, old)),
        _ => {}
    }
}

/// For the tests of earlier boundaries that expect the tools of a recorded request plus the
/// changes after it: the Planner description of `delegate` is the one this change words.
pub(super) fn take_rewritten_wire(expected: &mut Value) {
    replace(expected, &predecessor_planner_description());
}

/// The same for tool specs, for the tests that compare them before projection.
pub(super) fn take_rewritten(expected: &mut [ToolSpec]) {
    let old = predecessor_planner_description();
    for tool in expected.iter_mut().filter(|tool| tool.name == "delegate") {
        replace(&mut tool.input_schema, &old);
    }
}
