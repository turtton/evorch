//! Exact `wait` ToolSpec from main 2a9e9cea, immediately before `run_id` / `run_ids` became a
//! union (the exclusive top-level `oneOf` was dropped); see predecessor-wait-union-tools.md.
//! The restart onto the successor is a tools-only, one-request cache boundary.
use super::*;
use providers::ToolSpec;
use std::collections::BTreeMap;

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-wait-union-tools.json");
    let old: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    successor
        .iter()
        .map(|t| old.iter().find(|o| o.name == t.name).unwrap_or(t).clone())
        .collect()
}

fn by_name(tools: &Value) -> BTreeMap<String, Value> {
    tools
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            let name = tool["name"].as_str().unwrap().to_owned();
            (name, tool.clone())
        })
        .collect()
}

pub(super) fn assert_transition(
    wire: Wire,
    lite: bool,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    let before = &requests[boundary - 1];
    let after = &requests[boundary];
    assert_eq!(old, super::nullable_oracle::predecessor(old_tools(new)));
    // Only the expectation carries the mark the current build gives these tools.
    let expected_old = &super::nullable_oracle::expected_all(old);
    let old_wait = expected_old.iter().find(|t| t.name == "wait").unwrap();
    let new_wait = new.iter().find(|t| t.name == "wait").unwrap();
    // The predecessor really is the exclusive form, and the successor really is the union.
    assert_eq!(old_wait.input_schema["oneOf"].as_array().unwrap().len(), 3);
    assert!(new_wait.input_schema.get("oneOf").is_none());
    let mut expected = old_wait.clone();
    expected.description = new_wait.description.clone();
    expected
        .input_schema
        .as_object_mut()
        .unwrap()
        .remove("oneOf");
    for property in ["run_id", "run_ids"] {
        expected.input_schema["properties"][property]["description"] =
            new_wait.input_schema["properties"][property]["description"].clone();
    }
    assert_eq!(expected, *new_wait);
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new));
    assert_eq!(
        expected_old
            .iter()
            .filter(|t| t.name != "wait")
            .collect::<Vec<_>>(),
        new.iter().filter(|t| t.name != "wait").collect::<Vec<_>>()
    );

    if lite {
        // Lite carries the definitions in the leading additional_tools item, with the
        // backend-unsupported keywords stripped, so the wait entry there is what must change.
        let sent_before = by_name(wait_liveness::sent_tools(before, true));
        let sent_after = by_name(wait_liveness::sent_tools(after, true));
        assert_eq!(
            sent_before.keys().collect::<Vec<_>>(),
            sent_after.keys().collect::<Vec<_>>()
        );
        let changed = sent_before
            .iter()
            .filter(|(name, tool)| sent_after[*name] != **tool)
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        // The wait definition changes; so does every definition this build now sends in the
        // strict-compatible form, which the predecessor build did not.
        let mut expected_changed: Vec<&str> = expected_old
            .iter()
            .filter(|tool| tool.codex_nullable_closed_v1 || tool.name == "wait")
            .map(|tool| tool.name.as_str())
            .collect();
        expected_changed.sort_unstable();
        let mut changed = changed;
        changed.sort_unstable();
        assert_eq!(changed, expected_changed);
        assert_eq!(sent_before["wait"]["description"], old_wait.description);
        assert_eq!(sent_after["wait"]["description"], new_wait.description);
        let parameters = &sent_after["wait"]["parameters"];
        assert!(parameters.get("oneOf").is_none());
        for property in ["run_id", "run_ids"] {
            assert_eq!(
                parameters["properties"][property]["description"],
                new_wait.input_schema["properties"][property]["description"]
            );
            assert_ne!(
                sent_before["wait"]["parameters"]["properties"][property]["description"],
                parameters["properties"][property]["description"]
            );
        }
    } else {
        assert_eq!(before["tools"], wait_schema::wire_tools(wire, old));
        assert_eq!(after["tools"], wait_schema::wire_tools(wire, new));
        assert_ne!(before["tools"], after["tools"]);
    }
    wait_liveness::assert_tools_only_boundary(wire, lite, requests, boundary);
}

#[tokio::test]
async fn planned_wait_union_schema_boundary_preserves_history_and_reuses_the_new_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::WaitUnion).await;
    }
}

#[tokio::test]
async fn non_handoff_wait_union_restart_keeps_history_and_reuses_prefix() {
    wait_liveness::non_handoff_catalog(wait_liveness::Predecessor::Union, false).await;
}

// Given: a Responses Lite profile whose tool definitions lead `input` as additional_tools
// When: the process restarts onto the build whose wait carries the union schema
// Then: only the wait definition inside additional_tools changes, once; sent history,
// ToolResults and affinity are unchanged, and the next requests reuse the new prefix
#[tokio::test]
async fn non_handoff_wait_union_restart_on_responses_lite_changes_additional_tools_once() {
    wait_liveness::non_handoff_catalog(wait_liveness::Predecessor::Union, true).await;
}
