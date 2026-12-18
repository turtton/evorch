//! Exact predecessor delegate spec from origin/main 52350cda, before review_of.
use super::*;
use providers::ToolSpec;

pub(super) fn old_tools(current: &[ToolSpec]) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-review-of-tool.json");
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
    let mut old = super::nullable_oracle::expected_all(old);
    // The Worker branch came later; `module_fix_category` proves it against its own predecessor.
    crate::module_fix_delegate_fixture::take_rewritten(&mut old);
    let old = &old;
    let delegate = new.iter().find(|tool| tool.name == "delegate").unwrap();
    let old_delegate = old.iter().find(|tool| tool.name == "delegate").unwrap();
    // Without the plan sentence, so only the review_of guidance can make the texts differ.
    let without_plan = delegate
        .description
        .strip_suffix(&format!(
            " {}",
            crate::module_fix_delegate_fixture::plan_omit::NEW_PLAN_SENTENCE
        ))
        .expect("the plan sentence is the last change");
    assert_ne!(old_delegate.description, without_plan);
    let mut expected = plan_link_tools::without_plan_link(&delegate.input_schema);
    assert!(
        expected["properties"]
            .as_object_mut()
            .unwrap()
            .remove("review_of")
            .is_some()
    );
    // Later wording changes inside the schema (plan_review_verdict_schema) are not review_of's.
    assert_eq!(
        plan_review_verdict_schema::without_descriptions(&team_removal::without_retired_task(
            &old_delegate.input_schema
        )),
        plan_review_verdict_schema::without_descriptions(&expected)
    );
    assert_eq!(
        delegate.input_schema["properties"]["review_of"]["type"],
        "string"
    );
    output_attachment_schema::assert_tools_only(wire, requests, boundary, recorded, new);
}

#[tokio::test]
async fn planned_review_of_schema_boundary_reuses_the_successor_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::ReviewOf).await;
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::ReviewOfUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn non_handoff_review_of_schema_boundary_reuses_the_successor_prefix() {
    output_attachment_schema::non_handoff_schema_case(true).await;
}
