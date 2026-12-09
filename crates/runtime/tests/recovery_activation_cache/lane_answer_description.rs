//! The lane lead's `lane_answer` tool before its description told the lead when a question
//! needs the user and how to reflect a met exception (#1641): the whole spec as the previous
//! build declared it, recorded in `predecessor-lane-answer-tool.json`. Only its description
//! changed; the schema, the handler and every other tool are as they were.
use super::*;
use providers::ToolSpec;

fn predecessor_tool() -> ToolSpec {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-lane-answer-tool.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

pub(super) fn old_tools(current: &[ToolSpec]) -> Vec<ToolSpec> {
    let predecessor = predecessor_tool();
    current
        .iter()
        .map(|tool| {
            if tool.name == "lane_answer" {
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
    assert!(
        new.iter().any(|tool| tool.name == "lane_answer"),
        "the lane lead's catalog must carry lane_answer"
    );
    for (before, after) in old.iter().zip(new) {
        if before.name != "lane_answer" {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
    let old_answer = old.iter().find(|tool| tool.name == "lane_answer").unwrap();
    let new_answer = new.iter().find(|tool| tool.name == "lane_answer").unwrap();
    assert_ne!(old_answer.description, new_answer.description);
    // Everything but that one description is the previous build's `lane_answer`.
    let mut unchanged = new_answer.clone();
    unchanged.description = old_answer.description.clone();
    assert_eq!(old_answer, &unchanged);
    super::output_attachment_schema::assert_tools_only(wire, requests, boundary, recorded, new);
}

#[tokio::test]
async fn planned_lane_answer_description_boundary_and_unchanged_build_reuse() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::LaneAnswer).await;
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::LaneAnswerUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn non_handoff_lane_answer_description_restart_keeps_history_and_reuses_prefix() {
    super::output_attachment_schema::non_handoff_schema_case_with(
        || wait_schema::PredecessorCatalog {
            lane_answer: true,
            ..Default::default()
        },
        old_tools,
        assert_transition,
    )
    .await;
}
