//! Codex function tools: closed records with every property required and nullable.
//!
//! The Codex backend compiles a function tool's `parameters` as a strict schema, and a
//! model answering under one fills every property it sees (`additionalProperties:false`
//! is read as "every property is listed"). A canonical schema with an optional property in
//! a closed record therefore gets that property filled, with a placeholder rather than
//! `null`. [`project_closed_optionals`] makes the schema the model sees say what it is
//! meant to do: such a property is required and may be `null`, and the receiving side
//! reads that `null` as omitted. The canonical schema is never changed; only the copy
//! serialized for a marked Codex function tool is projected.

use serde_json::{Map, Value, json};

/// Keywords that annotate a schema without constraining a value. They stay at the
/// property's position when its constraint is wrapped, so the model keeps the description.
const ANNOTATIONS: &[&str] = &[
    "description",
    "default",
    "title",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "$comment",
];

/// Keywords whose presence means a plain `type` widening would not keep the constraint
/// meaning: the whole constraint is wrapped instead.
const COMPOSITE: &[&str] = &[
    "enum", "const", "anyOf", "oneOf", "allOf", "not", "if", "then", "else", "$ref",
];

/// Keywords of the same JSON instance: a `required` list found through them names
/// properties of the record being projected.
const SAME_INSTANCE_OBJECTS: &[&str] = &["if", "then", "else", "not"];
const SAME_INSTANCE_LISTS: &[&str] = &["allOf", "anyOf", "oneOf"];

/// Whether `schema` accepts the JSON `null`, decided from its own keywords only.
/// Unknown shapes (`$ref`, conditionals) count as rejecting, so a property of one is
/// widened rather than left unable to hold `null`.
#[must_use]
pub fn accepts_null(schema: &Value) -> bool {
    let map = match schema {
        Value::Bool(accepts) => return *accepts,
        Value::Object(map) => map,
        _ => return false,
    };
    if map.contains_key("$ref") {
        return false;
    }
    if let Some(declared) = map.get("type") {
        let nullable = match declared {
            Value::String(kind) => kind == "null",
            Value::Array(kinds) => kinds.iter().any(|kind| kind == "null"),
            _ => false,
        };
        if !nullable {
            return false;
        }
    }
    if map
        .get("enum")
        .is_some_and(|values| !values.as_array().is_some_and(|v| v.contains(&Value::Null)))
    {
        return false;
    }
    if map.get("const").is_some_and(|value| !value.is_null()) {
        return false;
    }
    for selection in ["anyOf", "oneOf"] {
        if let Some(branches) = map.get(selection).and_then(Value::as_array)
            && !branches.iter().any(accepts_null)
        {
            return false;
        }
    }
    if let Some(branches) = map.get("allOf").and_then(Value::as_array)
        && !branches.iter().all(accepts_null)
    {
        return false;
    }
    if let Some(inner) = map.get("not")
        && accepts_null(inner)
    {
        return false;
    }
    true
}

/// A copy of `schema` in which every closed record lists all its properties in
/// `required` and each added property accepts `null`.
///
/// A closed record is a schema node holding both `properties` and
/// `additionalProperties:false`; `type:"object"` is not required. Nodes are found through
/// `properties` values, `items` and `anyOf` / `oneOf` branches; branches are never merged.
/// Open records (`additionalProperties` true or absent, or a schema), free-form maps and
/// the data of `enum` / `const` / `default` / `examples` are left as they are.
#[must_use]
pub fn project_closed_optionals(schema: &Value) -> Value {
    let mut projected = schema.clone();
    project_node(&mut projected);
    projected
}

fn project_node(node: &mut Value) {
    let Value::Object(map) = node else { return };
    let closed = map.get("additionalProperties") == Some(&Value::Bool(false))
        && map.get("properties").is_some_and(Value::is_object);
    // The conditions are read before the branches below are projected, while their
    // `required` lists still name only what the canonical schema requires.
    let promoted = if closed {
        optional_keys(map)
    } else {
        Vec::new()
    };
    if !promoted.is_empty() {
        require_non_null_where_present(map, &promoted);
    }
    if let Some(Value::Object(properties)) = map.get_mut("properties") {
        for property in properties.values_mut() {
            project_node(property);
        }
    }
    match map.get_mut("items") {
        Some(items @ Value::Object(_)) => project_node(items),
        Some(Value::Array(tuple)) => tuple.iter_mut().for_each(project_node),
        _ => {}
    }
    for selection in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = map.get_mut(selection) {
            branches.iter_mut().for_each(project_node);
        }
    }
    if !promoted.is_empty() {
        promote(map, &promoted);
    }
}

fn optional_keys(map: &Map<String, Value>) -> Vec<String> {
    let required: Vec<&str> = map
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    map.get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::keys)
        .filter(|key| !required.contains(&key.as_str()))
        .cloned()
        .collect()
}

fn promote(map: &mut Map<String, Value>, promoted: &[String]) {
    if let Some(Value::Object(properties)) = map.get_mut("properties") {
        for key in promoted {
            if let Some(property) = properties.get_mut(key) {
                make_nullable(property);
            }
        }
    }
    let required = map
        .entry("required")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(list) = required {
        list.extend(promoted.iter().cloned().map(Value::String));
    }
}

/// A property that is now always present can no longer say "absent" through `required`:
/// inside the record's own conditions (`if` / `then` / `else` / `not` / `allOf` ...), a
/// `required` list names the properties that must be present and meaningful. Each promoted
/// key in such a list also has to be non-null, or `null` would satisfy "present".
fn require_non_null_where_present(map: &mut Map<String, Value>, promoted: &[String]) {
    for keyword in SAME_INSTANCE_OBJECTS {
        if let Some(condition) = map.get_mut(*keyword) {
            strengthen_condition(condition, promoted);
        }
    }
    for keyword in SAME_INSTANCE_LISTS {
        if let Some(Value::Array(conditions)) = map.get_mut(*keyword) {
            for condition in conditions {
                strengthen_condition(condition, promoted);
            }
        }
    }
}

fn strengthen_condition(condition: &mut Value, promoted: &[String]) {
    let Value::Object(map) = condition else {
        return;
    };
    let named: Vec<String> = map
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|key| promoted.iter().any(|promoted| promoted == key))
        .map(str::to_owned)
        .collect();
    if !named.is_empty() {
        let properties = map
            .entry("properties")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(properties) = properties {
            for key in named {
                let present = json!({"not": {"type": "null"}});
                let constraint = match properties.remove(&key) {
                    Some(existing) => json!({"allOf": [existing, present]}),
                    None => present,
                };
                properties.insert(key, constraint);
            }
        }
    }
    require_non_null_where_present(map, promoted);
}

/// Lets a property accept `null` without changing what else it accepts.
fn make_nullable(property: &mut Value) {
    if accepts_null(property) {
        return;
    }
    let Value::Object(map) = property else { return };
    let simple = !COMPOSITE.iter().any(|keyword| map.contains_key(*keyword));
    if simple {
        match map.get_mut("type") {
            Some(Value::String(kind)) => {
                let kind = std::mem::take(kind);
                map.insert("type".into(), json!([kind, "null"]));
                return;
            }
            Some(Value::Array(kinds)) => {
                kinds.push(Value::String("null".into()));
                return;
            }
            _ => {}
        }
    }
    let mut constraint = Map::new();
    let mut annotations = Map::new();
    for (key, value) in std::mem::take(map) {
        if ANNOTATIONS.contains(&key.as_str()) {
            annotations.insert(key, value);
        } else {
            constraint.insert(key, value);
        }
    }
    *map = annotations;
    map.insert(
        "anyOf".into(),
        json!([Value::Object(constraint), {"type": "null"}]),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: a closed record with required and optional properties of every constraint kind
    // When: projected
    // Then: all optional properties are required and accept null, the originals keep their
    // constraint, and the input schema is untouched
    #[test]
    fn closed_record_lists_every_property_and_widens_the_added_ones() {
        let canonical = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "count": {"type": "integer", "minimum": 1, "description": "How many."},
                "mode": {"type": "string", "enum": ["a", "b"], "default": "a", "description": "Mode."},
                "tag": {"const": "x"},
                "free": {"description": "anything"},
                "known": {"type": ["string", "null"]},
                "pick": {"anyOf": [{"type": "string"}, {"type": "array"}]}
            },
            "required": ["name"],
            "additionalProperties": false
        });
        let before = canonical.clone();
        let projected = project_closed_optionals(&canonical);
        assert_eq!(canonical, before);
        assert_eq!(
            projected,
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "count": {"type": ["integer", "null"], "minimum": 1, "description": "How many."},
                    "mode": {
                        "anyOf": [{"type": "string", "enum": ["a", "b"]}, {"type": "null"}],
                        "default": "a", "description": "Mode."
                    },
                    "tag": {"anyOf": [{"const": "x"}, {"type": "null"}]},
                    "free": {"description": "anything"},
                    "known": {"type": ["string", "null"]},
                    "pick": {"anyOf": [{"anyOf": [{"type": "string"}, {"type": "array"}]}, {"type": "null"}]}
                },
                "required": ["name", "count", "free", "known", "mode", "pick", "tag"],
                "additionalProperties": false
            })
        );
    }

    // Given: open records, maps and data that look like closed records
    // When: projected
    // Then: nothing is promoted or widened
    #[test]
    fn open_records_free_maps_and_data_are_left_alone() {
        let canonical = json!({
            "type": "object",
            "properties": {
                "open": {"type": "object", "properties": {"a": {"type": "string"}}},
                "map": {"type": "object", "additionalProperties": {"type": "string"}},
                "also_open": {"type": "object", "properties": {"a": {"type": "string"}}, "additionalProperties": true},
                "data": {"type": "string", "enum": [{"properties": {"a": 1}, "additionalProperties": false}], "default": {"properties": {"x": {}}, "additionalProperties": false}}
            },
            "required": ["open", "map", "also_open", "data"],
            "additionalProperties": false
        });
        assert_eq!(project_closed_optionals(&canonical), canonical);
    }

    // Given: a closed record without `type`, nested in items and in anyOf branches
    // When: projected
    // Then: each closed record is completed on its own and branches are not merged
    #[test]
    fn nested_records_items_and_branches_are_projected_separately() {
        let canonical = json!({
            "properties": {
                "list": {"type": "array", "items": {
                    "type": "object",
                    "properties": {"a": {"type": "string"}, "b": {"type": "boolean"}},
                    "required": ["a"], "additionalProperties": false
                }},
                "target": {"anyOf": [
                    {"type": "object", "properties": {"role": {"const": "w"}, "category": {"type": "string", "enum": ["x"]}}, "required": ["role"], "additionalProperties": false},
                    {"type": "object", "properties": {"role": {"const": "p"}}, "required": ["role"], "additionalProperties": false}
                ]}
            },
            "additionalProperties": false
        });
        let projected = project_closed_optionals(&canonical);
        assert_eq!(projected["required"], json!(["list", "target"]));
        assert_eq!(
            projected["properties"]["list"]["type"],
            json!(["array", "null"])
        );
        assert_eq!(
            projected["properties"]["list"]["items"]["required"],
            json!(["a", "b"])
        );
        assert_eq!(
            projected["properties"]["list"]["items"]["properties"]["b"]["type"],
            json!(["boolean", "null"])
        );
        let branches = &projected["properties"]["target"]["anyOf"][0]["anyOf"];
        assert_eq!(branches[0]["required"], json!(["role", "category"]));
        assert_eq!(
            branches[0]["properties"]["category"],
            json!({"anyOf": [{"type": "string", "enum": ["x"]}, {"type": "null"}]})
        );
        assert_eq!(branches[1]["required"], json!(["role"]));
        assert!(branches[1]["properties"].get("category").is_none());
    }

    // Given: the `shell` shape: conditions that name a promoted property in `required`
    // When: projected
    // Then: each such key must be non-null where a condition requires it, and the
    // condition's own `required` list stays
    #[test]
    fn conditions_require_non_null_values_for_promoted_keys() {
        let canonical = json!({
            "type": "object",
            "properties": {"action": {"type": "string", "enum": ["start", "poll"]}, "command": {"type": "string"}, "job_id": {"type": "string"}},
            "additionalProperties": false,
            "allOf": [{
                "if": {"properties": {"action": {"enum": ["poll"]}}, "required": ["action"]},
                "then": {"required": ["job_id"], "not": {"anyOf": [{"required": ["command"]}]}},
                "else": {"required": ["command"]}
            }]
        });
        let projected = project_closed_optionals(&canonical);
        let condition = &projected["allOf"][0];
        let present = json!({"not": {"type": "null"}});
        assert_eq!(condition["if"]["required"], json!(["action"]));
        assert_eq!(
            condition["if"]["properties"]["action"],
            json!({"allOf": [{"enum": ["poll"]}, present]})
        );
        assert_eq!(condition["then"]["required"], json!(["job_id"]));
        assert_eq!(condition["then"]["properties"]["job_id"], present);
        assert_eq!(
            condition["then"]["not"]["anyOf"][0],
            json!({"required": ["command"], "properties": {"command": present}})
        );
        assert_eq!(condition["else"]["properties"]["command"], present);
    }

    // Given: schemas that do and do not accept null
    // When: asked
    // Then: the answer follows type, enum, const and combinators
    #[test]
    fn accepts_null_follows_the_keywords_that_decide_it() {
        for accepting in [
            json!({}),
            json!(true),
            json!({"description": "d"}),
            json!({"type": "null"}),
            json!({"type": ["string", "null"]}),
            json!({"enum": ["a", null]}),
            json!({"anyOf": [{"type": "string"}, {"type": "null"}]}),
        ] {
            assert!(accepts_null(&accepting), "{accepting}");
        }
        for rejecting in [
            json!(false),
            json!({"type": "string"}),
            json!({"type": ["string", "integer"]}),
            json!({"enum": ["a"]}),
            json!({"const": "a"}),
            json!({"type": ["string", "null"], "enum": ["a"]}),
            json!({"anyOf": [{"type": "string"}, {"type": "array"}]}),
            json!({"allOf": [{"type": "null"}, {"type": "string"}]}),
            json!({"not": {"type": "null"}}),
        ] {
            assert!(!accepts_null(&rejecting), "{rejecting}");
        }
    }
}
