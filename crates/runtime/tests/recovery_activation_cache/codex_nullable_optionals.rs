//! A build that sends Codex tool schemas whose optional properties are required and
//! nullable replaces one that did not: a tools-only, one-request cache boundary.
//!
//! The predecessor catalog is the successor's, without the Codex mark, except for the
//! `delegate`, `thread_read` and `wait` ToolSpecs recorded from the build before the mark
//! existed (predecessor-codex-nullable-tools.json). Planned handoff and non-handoff restart
//! both run the production capture, evidence, activation and request paths; the expected
//! wire shapes come from the independent `nullable_oracle`.
use super::*;
use providers::ToolSpec;

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-codex-nullable-tools.json");
    let old: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    successor
        .iter()
        .map(|tool| old.iter().find(|old| old.name == tool.name).unwrap_or(tool))
        .cloned()
        .collect()
}

/// Every property of every closed record in a sent `parameters`, with whether the record
/// requires it. Independent of the production projection.
fn unrequired(schema: &Value, path: &str, found: &mut Vec<String>) {
    let Some(map) = schema.as_object() else {
        return;
    };
    if map.get("additionalProperties") == Some(&json!(false))
        && let Some(properties) = map.get("properties").and_then(Value::as_object)
    {
        let required: Vec<&str> = map
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        found.extend(
            properties
                .keys()
                .filter(|key| !required.contains(&key.as_str()))
                .map(|key| format!("{path}/{key}")),
        );
    }
    for (key, child) in map {
        match (key.as_str(), child) {
            ("properties", Value::Object(properties)) => {
                for (name, property) in properties {
                    unrequired(property, &format!("{path}/{name}"), found);
                }
            }
            ("items", child) => unrequired(child, &format!("{path}[]"), found),
            ("anyOf" | "oneOf", Value::Array(branches)) => {
                for (index, branch) in branches.iter().enumerate() {
                    unrequired(branch, &format!("{path}/{key}[{index}]"), found);
                }
            }
            _ => {}
        }
    }
}

fn definitions(request: &Value, lite: bool) -> Vec<(String, Value, Value)> {
    wait_liveness::sent_tools(request, lite)
        .as_array()
        .unwrap()
        .iter()
        .map(|definition| {
            let name = definition["name"].as_str().unwrap().to_owned();
            (
                name,
                definition["description"].clone(),
                definition["parameters"].clone(),
            )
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
    assert!(matches!(wire, Wire::Codex));
    let (before, after) = (&requests[boundary - 1], &requests[boundary]);
    // The recorded predecessor really is the unmarked build: none of its tools is marked and
    // the three recorded definitions are the ones the successor shows, as their JSON.
    assert!(old.iter().all(|tool| !tool.codex_nullable_closed_v1));
    assert_eq!(old, super::nullable_oracle::predecessor(old_tools(new)));
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new), "tool names and their order");
    // Nothing but the mark and the schema of the marked tools is different: the successor's
    // catalog is the predecessor's with the expectation's marks.
    let expected_new = super::nullable_oracle::expected_all(old);
    assert_eq!(expected_new, new, "only the Codex mark differs");
    let marked: Vec<&str> = expected_new
        .iter()
        .filter(|tool| tool.codex_nullable_closed_v1)
        .map(|tool| tool.name.as_str())
        .collect();
    for name in ["delegate", "thread_read", "wait"] {
        assert!(marked.contains(&name), "{name} must be strict compatible");
    }
    assert!(marked.len() > 10, "{marked:?}");

    let (old_defs, new_defs) = (definitions(before, lite), definitions(after, lite));
    // The wire lists the definitions by name.
    let sorted = |tools: &[ToolSpec]| {
        let mut names = names(tools);
        names.sort();
        names
    };
    assert_eq!(
        old_defs.iter().map(|d| d.0.clone()).collect::<Vec<_>>(),
        sorted(old)
    );
    assert_eq!(
        new_defs.iter().map(|d| d.0.clone()).collect::<Vec<_>>(),
        sorted(new)
    );
    let mut changed = Vec::new();
    for (before, after) in old_defs.iter().zip(&new_defs) {
        assert_eq!(before.1, after.1, "{} description", before.0);
        if before.2 != after.2 {
            changed.push(before.0.as_str());
        }
    }
    let mut expected_changed: Vec<&str> = marked.clone();
    // A custom tool has no `parameters`; it is never marked and never changes.
    changed.sort_unstable();
    expected_changed.sort_unstable();
    assert_eq!(changed, expected_changed, "exactly the marked tools change");
    for (name, _, parameters) in &new_defs {
        let mut missing = Vec::new();
        unrequired(parameters, "", &mut missing);
        assert!(
            missing.is_empty(),
            "{name} still leaves optional properties out of required: {missing:?}"
        );
    }
    for (name, _, parameters) in &old_defs {
        let mut missing = Vec::new();
        unrequired(parameters, "", &mut missing);
        assert_eq!(
            !missing.is_empty(),
            marked.contains(&name.as_str()),
            "{name}: the predecessor request is what the mark changes"
        );
    }
    let delegate = |defs: &[(String, Value, Value)]| {
        defs.iter().find(|d| d.0 == "delegate").unwrap().2.clone()
    };
    let (was, now) = (delegate(&old_defs), delegate(&new_defs));
    assert!(!was["required"].to_string().contains("review_of"));
    assert!(
        now["required"]
            .as_array()
            .unwrap()
            .contains(&json!("review_of"))
    );
    assert!(
        now["properties"]["review_of"]["type"]
            .as_array()
            .unwrap()
            .contains(&json!("null"))
    );
    let worker = now["properties"]["target"]["anyOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|branch| branch["properties"]["role"]["const"] == "worker")
        .expect("the worker branch of delegate.target");
    assert!(
        worker["required"]
            .as_array()
            .unwrap()
            .contains(&json!("category"))
    );
    assert!(
        worker["properties"]["category"]["anyOf"]
            .to_string()
            .contains("\"type\":\"null\"")
    );
    if lite {
        assert_ne!(
            wait_liveness::sent_tools(before, true),
            wait_liveness::sent_tools(after, true)
        );
    } else {
        assert_eq!(before["tools"], wait_schema::wire_tools(wire, old));
        assert_eq!(after["tools"], wait_schema::wire_tools(wire, new));
    }
    wait_liveness::assert_tools_only_boundary(wire, lite, requests, boundary);
}

#[tokio::test]
async fn planned_codex_nullable_boundary_keeps_history_and_reuses_the_new_prefix() {
    for case in [SchemaCase::CodexNullable, SchemaCase::CodexNullableLite] {
        // The same build cannot change its catalog; only a different build carries the boundary.
        for different_build in [false, true] {
            recover_case(false, true, different_build, false, Wire::Codex, case).await;
        }
    }
}

#[tokio::test]
async fn non_handoff_codex_nullable_restart_keeps_history_and_reuses_prefix() {
    wait_liveness::non_handoff_catalog(wait_liveness::Predecessor::CodexNullable, false).await;
}

// Given: a Responses Lite profile whose tool definitions lead `input` as additional_tools
// When: the process restarts onto the build that sends strict-compatible schemas
// Then: only the marked definitions inside additional_tools change, once; sent history,
// ToolResults and affinity are unchanged, and the next requests reuse the new prefix
#[tokio::test]
async fn non_handoff_codex_nullable_restart_on_responses_lite_changes_additional_tools_once() {
    wait_liveness::non_handoff_catalog(wait_liveness::Predecessor::CodexNullable, true).await;
}
