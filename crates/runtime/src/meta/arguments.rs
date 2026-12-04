//! Argument normalization shared by every meta op, applied before schema
//! validation. The model-facing schemas are untouched; this only decides which
//! supplied values count as omitted.

use serde_json::Value;

/// Top-level optional properties whose published contract gives an empty value
/// its own meaning, so it must reach the handler: `lane_list` starts reading
/// notifications from the empty string, and `inspect_artifact` clears a field
/// by typing the empty string. `schedule_reminder` takes
/// exactly one of its two times, so an empty one is a second value to refuse.
const EMPTY_IS_A_VALUE: &[(&str, &str)] = &[
    ("lane_list", "notifications_after"),
    ("inspect_artifact", "text"),
    ("schedule_reminder", "after"),
    ("schedule_reminder", "due_at"),
];

/// Treats a `null` supplied for a declared, optional property as omitted when that
/// property's own schema rejects `null`. Codex is shown optional properties of closed
/// records as required and nullable, and answers with `null` for the ones it has no value
/// for; any other model may do the same.
///
/// The decision comes from the op's published schema only, never from the provider or
/// from `additionalProperties`. Declared, non-required properties of the object, of
/// objects reached through `properties` and of objects in arrays are covered. Where the
/// schema selects between `anyOf` / `oneOf` branches, the branches the value can still
/// match are found from required `const` / single-`enum` discriminators, required keys and
/// the keys a closed branch allows. A `null` is removed only when every remaining
/// branch agrees, so an undeclared key (`category` on the planner branch), a required
/// property, a property whose schema accepts `null`, a free key of an open record and an
/// array element itself stay for validation to reject or the handler to interpret.
pub(super) fn omit_null_optional_arguments(name: &str, input: &mut Value) {
    if let Some(op) = super::MetaOp::from_name(name) {
        omit_null_optional(&op.spec().input_schema, input);
    }
}

fn omit_null_optional(schema: &Value, value: &mut Value) {
    match value {
        Value::Object(object) => omit_null_in_object(schema, object),
        Value::Array(items) => {
            if let Some(item_schema) = array_item_schema(schema) {
                for item in items {
                    omit_null_optional(item_schema, item);
                }
            }
        }
        _ => {}
    }
}

/// The `items` schema of an array value: the schema's own, or the only one among its
/// `anyOf` / `oneOf` branches.
fn array_item_schema(schema: &Value) -> Option<&Value> {
    if let Some(items) = schema.get("items").filter(|items| items.is_object()) {
        return Some(items);
    }
    let mut found = None;
    for selection in ["anyOf", "oneOf"] {
        for branch in schema
            .get(selection)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(items) = array_item_schema(branch) {
                if found.is_some() {
                    return None;
                }
                found = Some(items);
            }
        }
    }
    found
}

/// The schema nodes that together describe an object: the schema itself plus, for each
/// `anyOf` / `oneOf` it holds, one branch the value can still match. One list per
/// combination of branches.
fn object_combinations<'a>(
    schema: &'a Value,
    object: &serde_json::Map<String, Value>,
) -> Vec<Vec<&'a Value>> {
    let mut combinations = vec![vec![schema]];
    for selection in ["anyOf", "oneOf"] {
        let Some(branches) = schema.get(selection).and_then(Value::as_array) else {
            continue;
        };
        let mut next = Vec::new();
        for base in &combinations {
            for branch in branches
                .iter()
                .filter(|branch| branch_may_match(branch, object))
            {
                for tail in object_combinations(branch, object) {
                    let mut combination = base.clone();
                    combination.extend(tail);
                    next.push(combination);
                }
            }
        }
        combinations = next;
    }
    combinations
}

fn branch_may_match(branch: &Value, object: &serde_json::Map<String, Value>) -> bool {
    if let Some(kind) = branch.get("type") {
        let object_typed = match kind {
            Value::String(kind) => kind == "object",
            Value::Array(kinds) => kinds.iter().any(|kind| kind == "object"),
            _ => true,
        };
        if !object_typed {
            return false;
        }
    }
    let properties = branch.get("properties").and_then(Value::as_object);
    let required = branch
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for key in required {
        let Some(value) = object.get(key) else {
            return false;
        };
        let fixed = properties
            .and_then(|properties| properties.get(key))
            .and_then(|property| {
                property.get("const").or_else(|| {
                    property
                        .get("enum")
                        .and_then(Value::as_array)
                        .filter(|values| values.len() == 1)
                        .map(|values| &values[0])
                })
            });
        if fixed.is_some_and(|fixed| fixed != value) {
            return false;
        }
    }
    if branch.get("additionalProperties") == Some(&Value::Bool(false))
        && let Some(properties) = properties
        && object.keys().any(|key| !properties.contains_key(key))
    {
        return false;
    }
    true
}

fn omit_null_in_object(schema: &Value, object: &mut serde_json::Map<String, Value>) {
    let combinations = object_combinations(schema, object);
    let Some(first) = combinations.first() else {
        return;
    };
    let declared = |nodes: &[&Value], key: &str| -> Vec<Value> {
        nodes
            .iter()
            .filter_map(|node| node.get("properties")?.get(key))
            .cloned()
            .collect()
    };
    let removable = |nodes: &[&Value]| -> std::collections::BTreeSet<String> {
        object
            .iter()
            .filter(|(_, value)| value.is_null())
            .filter(|(key, _)| {
                let schemas = declared(nodes, key);
                !schemas.is_empty()
                    && schemas
                        .iter()
                        .all(|property| !providers::wire::responses::accepts_null(property))
                    && !nodes.iter().any(|node| {
                        node.get("required")
                            .and_then(Value::as_array)
                            .is_some_and(|required| {
                                required.iter().any(|name| name == key.as_str())
                            })
                    })
            })
            .map(|(key, _)| key.clone())
            .collect()
    };
    let removals = removable(first);
    if combinations
        .iter()
        .all(|nodes| removable(nodes) == removals)
    {
        for key in &removals {
            object.remove(key);
        }
    }
    for (key, child) in object.iter_mut() {
        let mut schemas: Vec<Value> = Vec::new();
        for nodes in &combinations {
            for schema in declared(nodes, key) {
                if !schemas.contains(&schema) {
                    schemas.push(schema);
                }
            }
        }
        if let [only] = schemas.as_slice() {
            omit_null_optional(only, child);
        }
    }
}

/// Treats an empty string or empty array supplied for an optional property as
/// omitted. Models tend to fill every property of a schema, using `""` or `[]`
/// for the ones they have no value for.
///
/// "Optional" comes from the op's own published schema: a property that its
/// object schema does not list in `required`. Objects reached through
/// `properties` are handled the same way. An empty value is omitted only when
/// it has the type the property declares (`""` for string, `[]` for array); a
/// mismatch such as `blocking:""` stays for validation to reject. Required
/// properties, unknown properties, `null`, other types, anything under `items`/`oneOf` and the
/// [`EMPTY_IS_A_VALUE`] properties keep their value, so the schema and handler
/// still reject or interpret them. Names that are not meta ops are left alone.
pub(super) fn omit_empty_optional_arguments(name: &str, input: &mut Value) {
    if let Some(op) = super::MetaOp::from_name(name) {
        let keep: Vec<&str> = EMPTY_IS_A_VALUE
            .iter()
            .filter(|(op_name, _)| *op_name == name)
            .map(|(_, property)| *property)
            .collect();
        omit_empty_optional(&op.spec().input_schema, input, &keep);
    }
}

fn omit_empty_optional(schema: &Value, value: &mut Value, keep: &[&str]) {
    let (Some(properties), Some(object)) = (
        schema.get("properties").and_then(Value::as_object),
        value.as_object_mut(),
    ) else {
        return;
    };
    let required = schema.get("required").and_then(Value::as_array);
    for (key, property_schema) in properties {
        let Some(argument) = object.get_mut(key) else {
            continue;
        };
        let is_required = required.is_some_and(|names| names.iter().any(|n| n == key));
        let is_empty = (argument.as_str().is_some_and(str::is_empty)
            && accepts_type(property_schema, "string"))
            || (argument.as_array().is_some_and(Vec::is_empty)
                && accepts_type(property_schema, "array"));
        if is_empty && !is_required && !keep.contains(&key.as_str()) {
            object.remove(key);
        } else {
            omit_empty_optional(property_schema, argument, &[]);
        }
    }
}

/// Whether the property's schema declares `type` (directly or in a type list).
/// An empty value of any other type is a type error, not an omission, so it is
/// left for validation to reject.
fn accepts_type(schema: &Value, type_name: &str) -> bool {
    match schema.get("type") {
        Some(Value::String(declared)) => declared == type_name,
        Some(Value::Array(declared)) => declared.iter().any(|t| t == type_name),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::{META_OPS, MetaOp, drop_ignored_arguments, tool_spec};
    use serde_json::json;

    fn normalized(name: &str, mut input: Value) -> Value {
        drop_ignored_arguments(name, &mut input).expect("arguments normalize");
        input
    }

    #[test]
    fn empty_optional_string_and_array_are_omitted_for_every_meta_op() {
        let mut checked = 0;
        for name in META_OPS {
            let schema = MetaOp::from_name(name).unwrap().spec().input_schema;
            let required = schema["required"].as_array().cloned().unwrap_or_default();
            for (key, property) in schema["properties"].as_object().into_iter().flatten() {
                let empty = match property["type"].as_str() {
                    Some("string") => json!(""),
                    Some("array") => json!([]),
                    _ => continue,
                };
                let input = json!({ key.as_str(): empty });
                let output = normalized(name, input.clone());
                if required.contains(&json!(key))
                    || EMPTY_IS_A_VALUE.contains(&(name, key.as_str()))
                {
                    assert_eq!(output, input, "{name}.{key} keeps its empty value");
                } else {
                    assert_eq!(output, json!({}), "{name}.{key} is optional");
                    checked += 1;
                }
            }
        }
        assert!(checked > 20, "only {checked} optional properties covered");
    }

    #[test]
    fn empty_values_with_their_own_meaning_reach_the_handler() {
        for (name, property) in EMPTY_IS_A_VALUE {
            let schema = MetaOp::from_name(name).unwrap().spec().input_schema;
            assert_eq!(
                schema["properties"][property]["type"], "string",
                "{name}.{property}"
            );
            let input = json!({ *property: "" });
            assert_eq!(normalized(name, input.clone()), input);
        }
    }

    #[test]
    fn values_other_than_empty_string_or_array_are_not_touched() {
        for (name, input) in [
            ("thread_read", json!({"thread":"t","around":" "})),
            ("thread_read", json!({"thread":"t","around":0})),
            ("thread_read", json!({"thread":"t","cursor":{}})),
            ("thread_read", json!({"thread":"t","bogus":""})),
            ("thread_read", json!({"thread":"","view":"overview"})),
            ("lane_list", json!({"filter":"bogus"})),
            ("shell", json!({"command":"","cwd":""})),
        ] {
            assert_eq!(normalized(name, input.clone()), input, "{name} {input}");
        }
    }

    #[test]
    fn empty_values_of_another_type_are_left_for_validation_to_reject() {
        let ask = json!({"title":"g","questions":[{"heading":"h","body":"b","blocking":""}]});
        let ask_out = normalized("ask_user", ask.clone());
        assert_eq!(ask_out, ask);
        let validator = jsonschema::validator_for(&tool_spec("ask_user").input_schema).unwrap();
        assert!(!validator.is_valid(&ask_out));
        assert!(validator.is_valid(&normalized(
            "ask_user",
            json!({"title":"g","questions":[{"heading":"h","body":"b","options":[]}]})
        )));

        let mut brief = json!({
            "objective":"o","inputs":[],"deliverables":[],"acceptance_criteria":[],
            "constraints":[],"report_policy":"attached","workspace":[]
        });
        let open = json!({ "brief": brief.clone() });
        let open_out = normalized("lane_open", open.clone());
        assert_eq!(open_out, open);
        let validator = jsonschema::validator_for(&tool_spec("lane_open").input_schema).unwrap();
        assert!(!validator.is_valid(&open_out));
        brief["workspace"] = json!({});
        assert!(validator.is_valid(&normalized("lane_open", json!({ "brief": brief }))));
    }

    #[test]
    fn nested_optional_properties_follow_their_own_required_list() {
        let input = json!({"brief":{
            "objective":"o","inputs":[],"deliverables":[],"acceptance_criteria":[],
            "constraints":[],"report_policy":"attached",
            "workspace":{"branch":"","worktree":"w","notes":""}
        }});
        let output = normalized("lane_open", input)["brief"].clone();
        assert_eq!(output["workspace"], json!({"worktree":"w"}));
        for required in [
            "inputs",
            "deliverables",
            "acceptance_criteria",
            "constraints",
        ] {
            assert_eq!(output[required], json!([]), "{required}");
        }
    }

    // Given: Codex-style calls that fill every optional property with null
    // When: normalized
    // Then: the nulls of declared optional properties that reject null are omitted, in
    // nested records, array elements and the selected anyOf branch; nothing else changes
    #[test]
    fn null_optionals_are_omitted_where_the_schema_rejects_null() {
        let delegate = json!({
            "target": {"role": "worker", "category": null},
            "prompt": "p", "review_of": null, "output_attachments": null,
            "background": null, "interactive": null, "name": null, "plan_task_id": null,
            "load_skills": null
        });
        assert_eq!(
            normalized("delegate", delegate.clone()),
            json!({"target": {"role": "worker"}, "prompt": "p"})
        );
        assert_eq!(
            normalized(
                "thread_search",
                json!({"query": null, "match": null, "kinds": null})
            ),
            json!({})
        );
        let attachments = json!({
            "target": {"role": "worker"}, "prompt": "p",
            "output_attachments": [{"run_id": "run-1", "output_ref": null}]
        });
        assert_eq!(normalized("delegate", attachments.clone()), attachments);
        let ask = json!({"title": "g", "questions": [{"heading": "h", "body": "b", "options": null, "blocking": null}]});
        assert_eq!(
            normalized("ask_user", ask),
            json!({"title": "g", "questions": [{"heading": "h", "body": "b"}]})
        );
        let once = normalized("delegate", delegate);
        assert_eq!(normalized("delegate", once.clone()), once);
    }

    // Given: nulls that must stay for validation or the handler
    // When: normalized
    // Then: they are untouched: a required property, a property of a branch that does not
    // declare it, a discriminator, a null the property accepts, an open record's free key,
    // an array element and a null of another type's slot
    #[test]
    fn nulls_that_carry_meaning_or_are_invalid_are_left_alone() {
        for (name, input) in [
            (
                "delegate",
                json!({"target": {"role": "worker"}, "prompt": null}),
            ),
            ("delegate", json!({"target": {"role": null}, "prompt": "p"})),
            ("delegate", json!({"target": null, "prompt": "p"})),
            (
                "delegate",
                json!({"target": {"role": "planner", "category": null}, "prompt": "p"}),
            ),
            (
                "delegate",
                json!({"target": {"role": "worker", "unknown": null}, "prompt": "p"}),
            ),
            (
                "delegate",
                json!({"target": {"role": "worker"}, "prompt": "p", "unknown": null}),
            ),
            ("wait", json!({"run_ids": [null]})),
            ("wait", json!({"mode": "bad", "run_id": "run-1"})),
            ("lane_list", json!({"unknown": null})),
        ] {
            let output = normalized(name, input.clone());
            let validator = jsonschema::validator_for(&tool_spec(name).input_schema).unwrap();
            assert_eq!(output, input, "{name} {input}");
            assert!(!validator.is_valid(&output), "{name} {input} stays invalid");
        }
        let open = json!({"run_id": "run-1", "message": "m", "extra": null});
        assert_eq!(
            normalized("send", open.clone()),
            open,
            "a free key keeps its null"
        );
        let reply = normalized(
            "send",
            json!({"run_id": "run-1", "message": "m", "kind": "reply", "reply_to": null}),
        );
        assert_eq!(
            reply,
            json!({"run_id": "run-1", "message": "m", "kind": "reply"})
        );
        let validator = jsonschema::validator_for(&tool_spec("send").input_schema).unwrap();
        assert!(!validator.is_valid(&reply), "reply still needs reply_to");
        let parent = json!({"expected_revision": 0, "operations": [
            {"op": "add", "client_ref": "a", "title": "t", "parent": null, "description": null}
        ]});
        assert_eq!(
            normalized("plan_update", parent)["operations"][0],
            json!({"op": "add", "client_ref": "a", "title": "t", "parent": null})
        );
    }

    #[test]
    fn wait_combines_and_deduplicates_targets_before_schema_validation() {
        let validator = jsonschema::validator_for(&tool_spec("wait").input_schema).unwrap();
        let accepted = normalized(
            "wait",
            json!({"run_id":"run-1","run_ids":["run-2","run-1","run-2"],"mode":"all"}),
        );
        assert_eq!(accepted, json!({"run_ids":["run-1","run-2"],"mode":"all"}));
        assert!(validator.is_valid(&accepted));
        let (runs, _, legacy) = crate::meta::wait_contract(&accepted).unwrap();
        assert_eq!(runs.len(), 2);
        assert!(!legacy);

        let targetless = normalized("wait", json!({"run_id":"","run_ids":[],"mode":"all"}));
        assert_eq!(targetless, json!({}));

        let too_many = json!({
            "run_id":"run-9",
            "run_ids":["run-1","run-2","run-3","run-4","run-5","run-6","run-7","run-8"]
        });
        let error = crate::meta::wait_contract(&too_many).unwrap_err();
        assert!(error.contains("run_id") && error.contains("run_ids") && error.contains("8"));

        for input in [
            json!({"run_id":"not-a-run"}),
            json!({"run_id":"","unknown":""}),
            json!({"run_id":"","mode":"some"}),
        ] {
            let executable = normalized("wait", input.clone());
            assert!(!validator.is_valid(&executable), "schema accepted {input}");
            assert!(
                crate::meta::wait_contract(&executable).is_err(),
                "handler accepted {input}"
            );
        }
    }
}
