//! The fixture is the `delegate` and `wait` ToolSpec pair captured from a real
//! Orchestrator request on main dc9fbc4eee0a5ff1f3ddf5e8247ac58146f868f4,
//! before the child completion descriptions changed. Only JSON formatting changed.
use super::*;
use providers::ToolSpec;

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-child-completion-tools.json");
    let previous: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    successor
        .iter()
        .map(|tool| {
            let mut old = previous
                .iter()
                .find(|old| old.name == tool.name)
                .unwrap_or(tool)
                .clone();
            // The categories were reorganized after this capture; their transition is the
            // `category_schema` scenario's, so this one keeps the schema of the build under test.
            // The same holds for `wait`: its run_id / run_ids union schema is the
            // `wait_liveness` scenario's.
            if matches!(tool.name.as_str(), "delegate" | "wait") {
                old.input_schema.clone_from(&tool.input_schema);
            }
            old
        })
        .collect()
}

pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    let previous = &requests[boundary - 1];
    let current = &requests[boundary];
    assert_eq!(previous["tools"], wait_schema::wire_tools(wire, old));
    assert_eq!(current["tools"], wait_schema::wire_tools(wire, new));
    let mut expected = super::nullable_oracle::predecessor(old_tools(new));
    assert_eq!(old, expected);
    let mut changed = Vec::new();
    for (old, new) in expected.iter_mut().zip(new) {
        if old.description != new.description {
            changed.push(old.name.clone());
            old.description.clone_from(&new.description);
        }
    }
    changed.sort();
    assert_eq!(changed, ["delegate", "wait"]);
    // Only the expectation carries the mark the current build gives these tools.
    assert_eq!(super::nullable_oracle::expected_all(&expected), new);
    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    let stable = |request: &Value| {
        let mut request = request.as_object().unwrap().clone();
        request.remove(history);
        request.remove("tools");
        request
    };
    let prefix = previous[history].as_array().unwrap();
    assert_eq!(
        &current[history].as_array().unwrap()[..prefix.len()],
        prefix
    );
    assert_eq!(stable(current), stable(previous));
    for sample in [&requests[..boundary], &requests[boundary..]] {
        for pair in sample.windows(2) {
            assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
            assert_eq!(pair[0]["tools"], pair[1]["tools"]);
        }
    }
}

#[tokio::test]
async fn planned_child_completion_description_change_is_tools_only_and_unchanged_catalog_is_not_a_boundary()
 {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::ChildCompletion).await;
        recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::ChildCompletionUnchanged,
        )
        .await;
    }
}

#[tokio::test]
async fn non_handoff_child_completion_descriptions_preserve_history_and_reuse_prefix() {
    wait_liveness::non_handoff_catalog(wait_liveness::Predecessor::ChildCompletion, false).await;
}
