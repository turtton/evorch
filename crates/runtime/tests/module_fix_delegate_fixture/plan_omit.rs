//! The Orchestrator's `delegate` tool before a call without `plan_task_id` stopped creating a
//! leaf, as the previous build sent it, and what the successor sends instead.
//!
//! The previous definition is recorded (`fixtures/delegate-plan-omit/predecessor-delegate.json`,
//! one effective definition per model family, taken from the base commit before the change). The
//! successor's differs in exactly two strings, written out here and not read from the product, so
//! that a change of the product's wording fails these tests instead of being followed.
use super::Effective;
use providers::ToolSpec;
use serde_json::Value;
use std::path::Path;

/// The sentence of the `delegate` description that told a call without `plan_task_id` creates a leaf.
pub const OLD_PLAN_SENTENCE: &str = "A leaf of this conversation's plan follows the child's public state; without plan_task_id, a top-level leaf is created for it.";
pub const NEW_PLAN_SENTENCE: &str = "With plan_task_id, that leaf of this conversation's plan follows the child's public state; without it, the plan is unchanged.";
/// The description of the `plan_task_id` property.
pub const OLD_TASK_ID_DESCRIPTION: &str =
    "A task ID from plan_read: an open leaf that no child already follows. Omit to create one.";
pub const NEW_TASK_ID_DESCRIPTION: &str = "A task ID from plan_read: an open leaf that no child already follows. Omit to leave the plan unchanged.";

/// The effective `delegate` of the build before this change, recorded per model family.
pub fn recorded(e: Effective) -> ToolSpec {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/delegate-plan-omit/predecessor-delegate.json");
    let mut all: serde_json::Map<String, Value> =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    serde_json::from_value(all.remove(e.key()).expect("a recorded family")).unwrap()
}

fn rewrite_description(text: &mut String) {
    if text.contains(OLD_PLAN_SENTENCE) {
        assert_eq!(text.matches(OLD_PLAN_SENTENCE).count(), 1, "{text}");
        *text = text.replacen(OLD_PLAN_SENTENCE, NEW_PLAN_SENTENCE, 1);
    }
}

/// The description the successor sends for the tool `name`, which had `old` before this change;
/// `None` for every tool whose description this change leaves alone.
pub fn expected_description(name: &str, old: &str) -> Option<String> {
    let mut text = old.to_owned();
    rewrite_description(&mut text);
    (name == "delegate" && text != old).then_some(text)
}

fn rewrite_schema(value: &mut Value) {
    match value {
        Value::String(text) if text == OLD_TASK_ID_DESCRIPTION => {
            *text = NEW_TASK_ID_DESCRIPTION.to_owned()
        }
        Value::Array(items) => items.iter_mut().for_each(rewrite_schema),
        Value::Object(fields) => fields.values_mut().for_each(rewrite_schema),
        _ => {}
    }
}

/// `spec` as the successor sends it, when it is a `delegate` that still words the plan as before.
pub fn rewrite(spec: &mut ToolSpec) {
    if spec.name == "delegate" {
        rewrite_description(&mut spec.description);
        rewrite_schema(&mut spec.input_schema);
    }
}

/// What the successor sends: the recorded definition with the two strings replaced.
pub fn expected_successor(e: Effective) -> ToolSpec {
    let mut spec = recorded(e);
    assert!(spec.description.contains(OLD_PLAN_SENTENCE));
    assert_eq!(
        spec.input_schema["properties"]["plan_task_id"]["description"],
        OLD_TASK_ID_DESCRIPTION
    );
    rewrite(&mut spec);
    spec
}

/// `successor` with the previous build's `delegate` in its place, as that build sent it.
pub fn old_effective(successor: &[ToolSpec], e: Effective) -> Vec<ToolSpec> {
    let old = recorded(e);
    successor
        .iter()
        .map(|tool| {
            if tool.name == "delegate" {
                old.clone()
            } else {
                tool.clone()
            }
        })
        .collect()
}

fn delegate_of(tools: &[ToolSpec]) -> &ToolSpec {
    tools
        .iter()
        .find(|tool| tool.name == "delegate")
        .expect("delegate")
}

/// `old` is the previous build's catalog and `new` the successor's: the recorded and the expected
/// `delegate`, nothing else in the catalog, and the two strings the only difference.
pub fn assert_transition(old: &[ToolSpec], new: &[ToolSpec], e: Effective) {
    assert_eq!(
        delegate_of(old),
        &recorded(e),
        "the previous delegate is the recorded one"
    );
    assert_eq!(
        delegate_of(new),
        &expected_successor(e),
        "the successor's delegate"
    );
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new), "the same tools in the same order");
    for (before, after) in old.iter().zip(new) {
        if before.name != "delegate" {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
    let (before, after) = (delegate_of(old), delegate_of(new));
    assert_ne!(before, after);
    assert_eq!(
        before
            .description
            .replacen(OLD_PLAN_SENTENCE, NEW_PLAN_SENTENCE, 1),
        after.description,
        "only the plan sentence of the description changed"
    );
    assert_ne!(before.description, after.description);
    // Everything but the `plan_task_id` description is the same schema.
    let (mut old_schema, mut new_schema) =
        (before.input_schema.clone(), after.input_schema.clone());
    for schema in [&mut old_schema, &mut new_schema] {
        schema["properties"]["plan_task_id"]["description"] = Value::Null;
    }
    assert_eq!(
        old_schema, new_schema,
        "only plan_task_id's description changed"
    );
    assert_eq!(
        before.input_schema["properties"]["plan_task_id"]["description"],
        OLD_TASK_ID_DESCRIPTION
    );
    assert_eq!(
        after.input_schema["properties"]["plan_task_id"]["description"],
        NEW_TASK_ID_DESCRIPTION
    );
}

/// For the tests of earlier boundaries, which expect the tools of a recorded request plus the
/// changes after it: the plan wording of `delegate` is the one this change words.
pub fn take_rewritten(expected: &mut [ToolSpec]) {
    expected.iter_mut().for_each(rewrite);
}

/// The same for tools as sent on the wire, in the chat (`function.*`) and the flat form.
pub fn take_rewritten_wire(expected: &mut Value) {
    let Some(tools) = expected.as_array_mut() else {
        return;
    };
    for tool in tools {
        let function = if tool["function"].is_object() {
            &mut tool["function"]
        } else {
            tool
        };
        if function["name"] == "delegate" {
            if let Some(description) = function["description"].as_str().map(str::to_owned) {
                let mut description = description;
                rewrite_description(&mut description);
                function["description"] = Value::String(description);
            }
            rewrite_schema(&mut function["parameters"]);
        }
    }
}
