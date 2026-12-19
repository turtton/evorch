//! A build that sends Codex tool schemas whose optional properties are required and
//! nullable replaces one that did not: a tools-only, one-request cache boundary.
//!
//! The predecessor is a record the build before the mark existed wrote
//! (predecessor-codex-nullable-record.json): its `ProviderInput` and `ToolSnapshot`, not a
//! catalog derived from the current build. The predecessor's tools are that record's, read
//! through the current types; the scenarios store them and check the stored raw snapshot is the
//! record's. Planned handoff and non-handoff restart both run the production capture, evidence,
//! activation and request paths; the expected wire shapes come from the independent
//! `nullable_oracle`, for the top-level form and for the whole Lite `additional_tools` item.
use super::*;
use providers::ToolSpec;

/// The record the previous build saved.
pub(super) fn old_record() -> Value {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-codex-nullable-record.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// The `ProviderInput.request.tools` of the previous build's record, read with the current types.
fn recorded_tools() -> Vec<ToolSpec> {
    let input: runtime::quiesce::ProviderInput =
        serde_json::from_value(old_record()["provider_input"].clone()).unwrap();
    input.request.tools
}

/// What the previous build offered: its recorded tool for every tool the successor offers.
pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let recorded = recorded_tools();
    successor
        .iter()
        .filter(|tool| !super::reminder_tools_schema::TOOLS.contains(&tool.name.as_str()))
        .map(|tool| {
            recorded
                .iter()
                .find(|old| old.name == tool.name)
                .unwrap_or(tool)
        })
        .cloned()
        .collect()
}

/// The previous build's raw snapshot arrays, as it saved them.
pub(super) fn recorded_snapshot() -> (Vec<Value>, Vec<Value>) {
    let snapshot = &old_record()["snapshot"];
    let list = |key: &str| snapshot[key].as_array().unwrap().clone();
    (list("effective"), list("builtins"))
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
    // The reminder tools joined after the recorded predecessor; they are asserted apart.
    let reminder = |name: &str| super::reminder_tools_schema::TOOLS.contains(&name);
    let new_all = new;
    let stripped: Vec<ToolSpec> = new
        .iter()
        .filter(|tool| !reminder(&tool.name))
        .cloned()
        .collect();
    let new = &stripped[..];
    let (before, after) = (&requests[boundary - 1], &requests[boundary]);
    // The recorded predecessor really is the unmarked build: none of its tools is marked.
    assert!(old.iter().all(|tool| !tool.codex_nullable_closed_v1));
    assert_eq!(
        old,
        recorded_tools(),
        "the predecessor is the record the previous build saved, whole"
    );
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new), "tool names and their order");
    // From this older build both changes apply: nullable projection and removal of
    // delegate.task. Keep the recorded predecessor intact; edit only the expected successor.
    let mut expected_new = super::nullable_oracle::expected_all(old);
    let delegate = expected_new
        .iter_mut()
        .find(|tool| tool.name == "delegate")
        .unwrap();
    delegate.input_schema = team_removal::without_retired_task(&delegate.input_schema);
    // The question-group rewrite came after this predecessor; it is proven against its own
    // predecessor by `ask_user_schema`, so here those tools are taken as the successor has them.
    super::ask_user_schema::take_rewritten(&mut expected_new);
    super::planner_delegate_description::take_rewritten(&mut expected_new);
    super::lane_brief_description::take_rewritten(&mut expected_new);
    super::lane_close_archive_description::take_rewritten(&mut expected_new);
    super::lane_detach_description::take_rewritten(&mut expected_new);
    super::candidate_send_description::take_rewritten(&mut expected_new);
    crate::module_fix_delegate_fixture::take_rewritten(&mut expected_new);
    assert_eq!(
        expected_new, new,
        "Codex mark, retired property, and independently pinned later descriptions"
    );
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
    let new_defs_all = new_defs.clone();
    let new_defs: Vec<_> = new_defs.into_iter().filter(|d| !reminder(&d.0)).collect();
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
    // The question-group change rewrote these after this predecessor: they are held to their
    // fixed definition in the loop, and whether they change is not the predecessor's to say.
    let rewritten = |name: &str| {
        super::ask_user_schema::CHANGED.contains(&name) || name == super::evaluation_wait::WAIT
    };
    for (before, after) in old_defs.iter().zip(&new_defs) {
        if rewritten(&before.0) {
            // Held to the fixed definition, not to the predecessor.
            let (description, parameters) = super::ask_user_schema::fixed_words(&before.0)
                .or_else(|| super::evaluation_wait::fixed_words(&before.0))
                .unwrap();
            assert_eq!(after.1, description, "{} description", before.0);
            // Responses Lite leaves `uniqueItems` out of what it sends.
            let parameters = if lite {
                super::evaluation_wait::without_unique_items(parameters)
            } else {
                parameters
            };
            assert_eq!(after.2, parameters, "{} parameters", before.0);
            continue;
        }
        let expected_description =
            super::lane_brief_description::expected_description(&before.0, &before.1)
                .or_else(|| {
                    super::lane_close_archive_description::expected_description(
                        &before.0, &before.1,
                    )
                })
                .or_else(|| {
                    super::lane_detach_description::expected_description(&before.0, &before.1)
                })
                .or_else(|| {
                    super::candidate_send_description::expected_description(&before.0, &before.1)
                })
                .or_else(|| {
                    let old = before.1.as_str()?;
                    crate::module_fix_delegate_fixture::plan_omit::expected_description(
                        &before.0, old,
                    )
                    .map(Value::String)
                });
        assert_eq!(
            after.1,
            expected_description.unwrap_or_else(|| before.1.clone()),
            "{} description",
            before.0
        );
        if before.2 != after.2 {
            changed.push(before.0.as_str());
        }
    }
    let mut expected_changed: Vec<&str> = marked.clone();
    expected_changed.retain(|name| !rewritten(name));
    // A custom tool has no `parameters`; it is never marked and never changes.
    changed.sort_unstable();
    expected_changed.sort_unstable();
    assert_eq!(changed, expected_changed, "exactly the marked tools change");
    for (name, _, parameters) in &new_defs_all {
        let mut missing = Vec::new();
        unrequired(parameters, "", &mut missing);
        assert!(
            missing.is_empty(),
            "{name} still leaves optional properties out of required: {missing:?}"
        );
    }
    for (name, _, parameters) in old_defs.iter().filter(|d| !rewritten(&d.0)) {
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
        // The whole item: the namespace and its name, and every definition in it.
        assert_eq!(
            before["input"][0]["tools"],
            super::nullable_oracle::lite_namespace(old)
        );
        assert_eq!(
            after["input"][0]["tools"],
            super::nullable_oracle::lite_namespace(new_all)
        );
        assert_ne!(before["input"][0]["tools"], after["input"][0]["tools"]);
    } else {
        assert_eq!(before["tools"], wait_schema::wire_tools(wire, old));
        assert_eq!(after["tools"], wait_schema::wire_tools(wire, new_all));
    }
    assert_eq!(
        new_defs_all.len() - new_defs.len(),
        super::reminder_tools_schema::TOOLS.len(),
        "the only definitions beyond the predecessor are the reminder tools"
    );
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
