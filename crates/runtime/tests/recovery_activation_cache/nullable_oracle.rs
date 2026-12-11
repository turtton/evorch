//! What a Codex request must carry for a tool the current build marks, written down
//! without calling the production projection: the promotion rule of the change, applied by
//! this independent walker. Tools of the predecessor build carry no mark and keep their
//! schema as it was.
use providers::ToolSpec;
use serde_json::{Map, Value, json};

/// The build before the change: no tool carries the mark.
pub(super) fn predecessor(mut tools: Vec<ToolSpec>) -> Vec<ToolSpec> {
    for tool in &mut tools {
        tool.codex_nullable_closed_v1 = false;
    }
    tools
}

/// The expectation for a current-build tool: marked exactly when the projection changes it.
pub(super) fn expected(mut tool: ToolSpec) -> ToolSpec {
    tool.codex_nullable_closed_v1 = project(&tool.input_schema) != tool.input_schema;
    tool
}

pub(super) fn expected_all(tools: &[ToolSpec]) -> Vec<ToolSpec> {
    tools.iter().cloned().map(expected).collect()
}

/// `parameters` for a marked Codex function tool in the top-level form.
pub(super) fn project(schema: &Value) -> Value {
    let Value::Object(map) = schema else {
        return schema.clone();
    };
    let closed = map.get("additionalProperties") == Some(&json!(false))
        && map.get("properties").is_some_and(Value::is_object);
    let required: Vec<String> = strings(map.get("required"));
    let promoted: Vec<String> = if closed {
        map["properties"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| !required.contains(key))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let mut out = Map::new();
    for (key, value) in map {
        let value = match key.as_str() {
            "properties" => Value::Object(
                value
                    .as_object()
                    .map(|properties| {
                        properties
                            .iter()
                            .map(|(name, property)| {
                                let projected = project(property);
                                let projected = if promoted.contains(name) {
                                    nullable(projected)
                                } else {
                                    projected
                                };
                                (name.clone(), projected)
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
            "items" => project(value),
            "anyOf" | "oneOf" | "allOf" | "if" | "then" | "else" | "not" => match value {
                Value::Array(branches) => Value::Array(
                    branches
                        .iter()
                        .map(|branch| {
                            let branch = if matches!(key.as_str(), "anyOf" | "oneOf") {
                                project(branch)
                            } else {
                                branch.clone()
                            };
                            present(branch, &promoted)
                        })
                        .collect(),
                ),
                other => present(other.clone(), &promoted),
            },
            _ => value.clone(),
        };
        out.insert(key.clone(), value);
    }
    if !promoted.is_empty() {
        let mut all = required;
        all.extend(promoted);
        out.insert("required".into(), json!(all));
    }
    Value::Object(out)
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// In a condition on the same record, a property that the condition requires must be
/// present and not `null`: with every property now required, presence alone means nothing.
fn present(condition: Value, promoted: &[String]) -> Value {
    let Value::Object(mut map) = condition else {
        return condition;
    };
    let named: Vec<String> = strings(map.get("required"))
        .into_iter()
        .filter(|key| promoted.contains(key))
        .collect();
    if !named.is_empty() {
        let mut properties = map
            .remove("properties")
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        for key in named {
            let not_null = json!({"not": {"type": "null"}});
            let constraint = match properties.remove(&key) {
                Some(existing) => json!({"allOf": [existing, not_null]}),
                None => not_null,
            };
            properties.insert(key, constraint);
        }
        map.insert("properties".into(), Value::Object(properties));
    }
    for keyword in ["allOf", "anyOf", "oneOf", "if", "then", "else", "not"] {
        if let Some(inner) = map.remove(keyword) {
            let inner = match inner {
                Value::Array(list) => {
                    Value::Array(list.into_iter().map(|c| present(c, promoted)).collect())
                }
                other => present(other, promoted),
            };
            map.insert(keyword.into(), inner);
        }
    }
    Value::Object(map)
}

fn accepts_null(schema: &Value) -> bool {
    let Value::Object(map) = schema else {
        return schema == &json!(true);
    };
    let typed = match map.get("type") {
        None => true,
        Some(Value::String(kind)) => kind == "null",
        Some(Value::Array(kinds)) => kinds.contains(&json!("null")),
        Some(_) => false,
    };
    let listed = map
        .get("enum")
        .is_none_or(|values| values.as_array().is_some_and(|v| v.contains(&Value::Null)));
    let fixed = map.get("const").is_none_or(Value::is_null);
    let any = ["anyOf", "oneOf"].iter().all(|keyword| {
        map.get(*keyword)
            .and_then(Value::as_array)
            .is_none_or(|branches| branches.iter().any(accepts_null))
    });
    let all = map
        .get("allOf")
        .and_then(Value::as_array)
        .is_none_or(|branches| branches.iter().all(accepts_null));
    let negated = map.get("not").is_none_or(|inner| !accepts_null(inner));
    typed && listed && fixed && any && all && negated && !map.contains_key("$ref")
}

fn nullable(property: Value) -> Value {
    if accepts_null(&property) {
        return property;
    }
    let Value::Object(map) = property else {
        return property;
    };
    let constrained = [
        "enum", "const", "anyOf", "oneOf", "allOf", "not", "if", "then", "else", "$ref",
    ]
    .iter()
    .any(|keyword| map.contains_key(*keyword));
    if !constrained {
        let mut map = map;
        match map.get("type").cloned() {
            Some(Value::String(kind)) => {
                map.insert("type".into(), json!([kind, "null"]));
                return Value::Object(map);
            }
            Some(Value::Array(mut kinds)) => {
                kinds.push(json!("null"));
                map.insert("type".into(), Value::Array(kinds));
                return Value::Object(map);
            }
            _ => return Value::Object(map),
        }
    }
    let (notes, constraint): (Map<_, _>, Map<_, _>) = map.into_iter().partition(|(key, _)| {
        [
            "description",
            "default",
            "title",
            "examples",
            "deprecated",
            "readOnly",
            "writeOnly",
            "$comment",
        ]
        .contains(&key.as_str())
    });
    let mut wrapped = notes;
    wrapped.insert(
        "anyOf".into(),
        json!([Value::Object(constraint), {"type": "null"}]),
    );
    Value::Object(wrapped)
}

/// What Responses Lite does not take in a schema: `uniqueItems`, `if`/`then`/`else` and `not`
/// are removed wherever a schema stands; a `oneOf`/`anyOf` one of whose branches lost a `not`
/// is removed whole, since the branch would otherwise be wider than what was written.
/// Returns whether a `not` was removed anywhere below.
fn lite_strip(schema: &Value) -> (Value, bool) {
    let Value::Object(map) = schema else {
        return (schema.clone(), false);
    };
    let mut lost_not = map.contains_key("not");
    let mut out = Map::new();
    for (key, value) in map {
        if ["uniqueItems", "if", "then", "else", "not"].contains(&key.as_str()) {
            continue;
        }
        let value = match (key.as_str(), value) {
            ("properties", Value::Object(properties)) => Value::Object(
                properties
                    .iter()
                    .map(|(name, property)| {
                        let (stripped, lost) = lite_strip(property);
                        lost_not |= lost;
                        (name.clone(), stripped)
                    })
                    .collect(),
            ),
            ("items" | "additionalProperties", child @ Value::Object(_)) => {
                let (stripped, lost) = lite_strip(child);
                lost_not |= lost;
                stripped
            }
            ("allOf", Value::Array(branches)) => Value::Array(
                branches
                    .iter()
                    .map(|branch| {
                        let (stripped, lost) = lite_strip(branch);
                        lost_not |= lost;
                        stripped
                    })
                    .collect(),
            ),
            ("anyOf" | "oneOf", Value::Array(branches)) => {
                let stripped: Vec<(Value, bool)> = branches.iter().map(lite_strip).collect();
                if stripped.iter().any(|(_, lost)| *lost) {
                    lost_not = true;
                    continue;
                }
                Value::Array(stripped.into_iter().map(|(branch, _)| branch).collect())
            }
            _ => value.clone(),
        };
        out.insert(key.clone(), value);
    }
    (Value::Object(out), lost_not)
}

/// The `additional_tools` item's `tools` as Responses Lite carries a catalog: one `functions`
/// namespace with every function sorted by name. The parameters are the schema with Lite's
/// removals; a marked tool then takes the strict-compatible form of what is left.
pub(super) fn lite_namespace(tools: &[ToolSpec]) -> Value {
    let mut sorted: Vec<&ToolSpec> = tools.iter().collect();
    sorted.sort_by(|left, right| left.name.cmp(&right.name));
    json!([{
        "type": "namespace",
        "name": "functions",
        "description": "",
        "tools": sorted.into_iter().map(|tool| {
            let (stripped, _) = lite_strip(&tool.input_schema);
            let parameters = if tool.codex_nullable_closed_v1 {
                project(&stripped)
            } else {
                stripped
            };
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": parameters,
            })
        }).collect::<Vec<_>>(),
    }])
}

/// One tool definition as a request built before this change carried it, as the current
/// build sends it. Only Codex function definitions (no `function` wrapper, no `strict`)
/// change: their parameters take the form of a marked tool, and only if that differs.
pub(super) fn sent_now(mut definition: Value) -> Value {
    let codex_function = definition["type"] == "function"
        && definition.get("function").is_none()
        && definition.get("strict").is_none();
    if codex_function && let Some(parameters) = definition.get("parameters").cloned() {
        definition["parameters"] = strip_strict(project(&parameters));
    }
    definition
}

/// `sent_now` for a whole `tools` array.
pub(super) fn sent_now_all(tools: Value) -> Value {
    Value::Array(
        tools
            .as_array()
            .expect("a tools array")
            .iter()
            .cloned()
            .map(sent_now)
            .collect(),
    )
}

/// The keywords a Codex function definition no longer carries: the strict checker accepts none of
/// `uniqueItems`, `if`, `then`, `else` or `not`. A `oneOf`/`anyOf` whose branch lost a `not` is
/// dropped whole (its exclusion would otherwise widen to match several branches). Only positions
/// that hold a schema are walked; names, `required`, `enum`, `const`, `default` and the like are data.
pub(super) fn strip_strict(mut schema: Value) -> Value {
    strip_strict_in(&mut schema);
    schema
}

fn strip_strict_in(schema: &mut Value) -> bool {
    let Value::Object(map) = schema else {
        return false;
    };
    let mut weakened = false;
    for keyword in ["uniqueItems", "if", "then", "else", "not"] {
        weakened |= map.remove(keyword).is_some() && keyword == "not";
    }
    let mut drop = Vec::new();
    for (key, child) in map.iter_mut() {
        match (key.as_str(), child) {
            (
                "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas",
                Value::Object(named),
            ) => {
                for value in named.values_mut() {
                    weakened |= strip_strict_in(value);
                }
            }
            ("dependencies", Value::Object(named)) => {
                for value in named.values_mut().filter(|value| value.is_object()) {
                    weakened |= strip_strict_in(value);
                }
            }
            (
                "items"
                | "additionalItems"
                | "additionalProperties"
                | "unevaluatedItems"
                | "unevaluatedProperties"
                | "contains"
                | "propertyNames",
                child,
            ) => match child {
                Value::Array(tuple) => {
                    for value in tuple {
                        weakened |= strip_strict_in(value);
                    }
                }
                child => weakened |= strip_strict_in(child),
            },
            ("allOf" | "prefixItems", Value::Array(branches)) => {
                for value in branches {
                    weakened |= strip_strict_in(value);
                }
            }
            (selection @ ("anyOf" | "oneOf"), Value::Array(branches)) => {
                let changed = branches
                    .iter_mut()
                    .map(strip_strict_in)
                    .fold(false, |any, one| any | one);
                if changed {
                    drop.push(selection.to_owned());
                    weakened = true;
                }
            }
            _ => {}
        }
    }
    for key in drop {
        map.remove(&key);
    }
    weakened
}

/// A recorded `tools` array of the previous build's wire form as the strict-checker form drops
/// keywords from every Codex function definition (other wires' definitions are left as they are).
pub(super) fn strip_all(tools: &mut Value) {
    for definition in tools.as_array_mut().into_iter().flatten() {
        let codex_function = definition["type"] == "function"
            && definition.get("function").is_none()
            && definition.get("strict").is_none();
        if codex_function && let Some(parameters) = definition.get_mut("parameters") {
            *parameters = strip_strict(parameters.take());
        }
    }
}
