//! Argument normalization shared by every meta op, applied before schema
//! validation. The model-facing schemas are untouched; this only decides which
//! supplied values count as omitted.

use serde_json::Value;

/// Top-level optional properties whose published contract gives an empty value
/// its own meaning, so it must reach the handler: `lane_list` starts reading
/// notifications from the empty string, and `inspect_artifact` clears a field
/// by typing the empty string.
const EMPTY_IS_A_VALUE: &[(&str, &str)] = &[
    ("lane_list", "notifications_after"),
    ("inspect_artifact", "text"),
];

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
            ("thread_read", json!({"thread":"t","around":null})),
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
        let ask = json!({"questions":[{"title":"t","blocking":""}]});
        let ask_out = normalized("ask_user", ask.clone());
        assert_eq!(ask_out, ask);
        let validator = jsonschema::validator_for(&tool_spec("ask_user").input_schema).unwrap();
        assert!(!validator.is_valid(&ask_out));
        assert!(validator.is_valid(&normalized(
            "ask_user",
            json!({"questions":[{"title":"t","options":[]}]})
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
