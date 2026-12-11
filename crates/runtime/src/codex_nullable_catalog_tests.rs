//! Every build-owned tool of the effective catalog, as Codex is shown it and as the
//! receiving side reads what Codex answers.
//!
//! The expected shapes here are derived from the canonical schemas by a separate, small
//! walker; nothing below calls the projection function that production sends with.

use std::collections::BTreeSet;
use std::sync::Arc;

use providers::wire::responses::{ResponsesRequestOptions, to_wire_request};
use providers::{ChatRequest, CodexModelCapabilities, ResponsesDialect, ToolSpec};
use serde_json::{Map, Value, json};
use tools::{ToolExecutionContext, ToolExecutor};

use crate::agent_loop::tool_catalog::raw_specs;
use crate::meta::{META_OPS, drop_ignored_arguments};

/// Properties that accept `null` in their canonical schema and are promoted: `parent` of
/// `plan_update` operations that add or move a task means "no parent".
const ORIGINALLY_NULLABLE: [&str; 2] = [
    "plan_update/operations[]/oneOf[op=add]/parent",
    "plan_update/operations[]/oneOf[op=move]/parent",
];

fn executor() -> Arc<ToolExecutor> {
    let mut executor = ToolExecutor::with_standard_tools(
        Arc::new(event_bus::EventBus::new(4)),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    );
    tools::compiled_catalog::register_optional_tools(&mut executor);
    Arc::new(executor)
}

fn is_meta(name: &str) -> bool {
    META_OPS.contains(&name)
}

fn effective_catalog(executor: &ToolExecutor) -> Vec<ToolSpec> {
    let mut specs = raw_specs(executor);
    specs.sort_by(|left, right| left.name.cmp(&right.name));
    specs
}

fn wire(tools: &[ToolSpec], lite: bool) -> Vec<Value> {
    let mut request: ChatRequest = serde_json::from_value(json!({
        "model": "gpt-6-astra",
        "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
    }))
    .unwrap();
    request.tools = tools.to_vec();
    let wire = serde_json::to_value(to_wire_request(
        &request,
        &ResponsesRequestOptions {
            dialect: ResponsesDialect::Codex,
            prompt_cache_key: None,
            codex_model: Some(CodexModelCapabilities {
                use_responses_lite: lite,
                ..CodexModelCapabilities::default()
            }),
        },
    ))
    .unwrap();
    let sent = if lite {
        &wire["input"][0]["tools"][0]["tools"]
    } else {
        // The ordinary form places the tools in the `functions` namespace.
        assert_eq!(wire["tools"][0]["type"], "namespace");
        &wire["tools"][0]["tools"]
    };
    sent.as_array().unwrap().clone()
}

fn closed(map: &Map<String, Value>) -> bool {
    map.get("additionalProperties") == Some(&Value::Bool(false))
        && map.get("properties").is_some_and(Value::is_object)
}

fn required_of(map: &Map<String, Value>) -> BTreeSet<String> {
    map.get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect()
}

#[derive(Clone, Debug)]
enum Step {
    Prop(String),
    Items,
    Branch(&'static str, usize),
}

/// A property of a closed record that the canonical schema does not require.
struct Position {
    steps: Vec<Step>,
    key: String,
    accepts_null: bool,
}

fn discriminator(branch: &Value) -> Option<String> {
    let map = branch.as_object()?;
    let properties = map.get("properties")?.as_object()?;
    required_of(map).into_iter().find_map(|key| {
        let property = properties.get(&key)?;
        let fixed = property.get("const").or_else(|| {
            property
                .get("enum")
                .and_then(Value::as_array)
                .filter(|values| values.len() == 1)
                .map(|values| &values[0])
        })?;
        Some(format!("{key}={}", fixed.as_str()?))
    })
}

fn label(schema: &Value, steps: &[Step], key: &str) -> String {
    let mut parts = Vec::new();
    let mut node = schema;
    for step in steps {
        match step {
            Step::Prop(name) => {
                parts.push(name.clone());
                node = &node["properties"][name.as_str()];
            }
            Step::Items => {
                parts.push("[]".into());
                node = &node["items"];
            }
            Step::Branch(selection, index) => {
                node = &node[*selection][*index];
                parts.push(match discriminator(node) {
                    Some(tag) => format!("{selection}[{tag}]"),
                    None => format!("{selection}[{index}]"),
                });
            }
        }
    }
    parts.push(key.into());
    parts.join("/").replace("/[]", "[]")
}

fn positions(schema: &Value, steps: &mut Vec<Step>, out: &mut Vec<Position>) {
    let Value::Object(map) = schema else { return };
    if closed(map) {
        let required = required_of(map);
        for (key, property) in map["properties"].as_object().unwrap() {
            if !required.contains(key) {
                out.push(Position {
                    steps: steps.clone(),
                    key: key.clone(),
                    accepts_null: providers::wire::responses::accepts_null(property),
                });
            }
        }
    }
    if let Some(properties) = map.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            steps.push(Step::Prop(name.clone()));
            positions(property, steps, out);
            steps.pop();
        }
    }
    if let Some(items) = map.get("items") {
        steps.push(Step::Items);
        positions(items, steps, out);
        steps.pop();
    }
    for selection in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = map.get(selection) {
            for (index, branch) in branches.iter().enumerate() {
                steps.push(Step::Branch(
                    if selection == "anyOf" {
                        "anyOf"
                    } else {
                        "oneOf"
                    },
                    index,
                ));
                positions(branch, steps, out);
                steps.pop();
            }
        }
    }
}

/// `(path, property names, required names)` of every closed record.
fn closed_records(
    schema: &Value,
    path: &str,
    out: &mut Vec<(String, BTreeSet<String>, BTreeSet<String>)>,
) {
    let Value::Object(map) = schema else { return };
    if closed(map) {
        let names = map["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        out.push((path.to_owned(), names, required_of(map)));
    }
    if let Some(properties) = map.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            closed_records(property, &format!("{path}/{name}"), out);
        }
    }
    if let Some(items) = map.get("items") {
        closed_records(items, &format!("{path}[]"), out);
    }
    for selection in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = map.get(selection) {
            for (index, branch) in branches.iter().enumerate() {
                closed_records(branch, &format!("{path}/{selection}[{index}]"), out);
            }
        }
    }
}

fn sample_string(map: &Map<String, Value>) -> Value {
    match map.get("pattern").and_then(Value::as_str) {
        Some(pattern) if pattern.starts_with("^run-") => json!("run-1"),
        Some(pattern) if pattern.starts_with("^out-v1-sha256:") => {
            json!(format!("out-v1-sha256:{}", "0".repeat(64)))
        }
        Some(pattern) if pattern.starts_with("^[0-9a-f]{") => {
            let digits: String = pattern["^[0-9a-f]{".len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            json!("0".repeat(digits.parse().unwrap()))
        }
        Some(pattern) => panic!("add a sample for pattern {pattern}"),
        None => {
            let length = map
                .get("minLength")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1);
            json!("x".repeat(usize::try_from(length).unwrap()))
        }
    }
}

/// A valid-looking value of `schema`. Closed records list only what the schema requires,
/// or, with `fill`, also every other property as `null`: what Codex answers.
fn sample(schema: &Value, fill: bool) -> Value {
    let Value::Object(map) = schema else {
        return json!("x");
    };
    if let Some(fixed) = map.get("const") {
        return fixed.clone();
    }
    if let Some(Value::Array(values)) = map.get("enum") {
        return values[0].clone();
    }
    let kind = match map.get("type") {
        Some(Value::String(kind)) => Some(kind.as_str()),
        Some(Value::Array(kinds)) => kinds
            .iter()
            .filter_map(Value::as_str)
            .find(|kind| *kind != "null"),
        _ => None,
    };
    let own_properties = map.contains_key("properties");
    let mut value = if kind == Some("object") || own_properties {
        object_of(map, fill)
    } else {
        Value::Null
    };
    for selection in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = map.get(selection) {
            let branch = sample(&branches[0], fill);
            value = merge(value, branch);
        }
    }
    if !value.is_null() {
        return value;
    }
    match kind {
        Some("string") => sample_string(map),
        Some("integer" | "number") => map.get("minimum").cloned().unwrap_or(json!(0)),
        Some("boolean") => json!(false),
        Some("array") => {
            let count =
                usize::try_from(map.get("minItems").and_then(Value::as_u64).unwrap_or(0)).unwrap();
            let item = map
                .get("items")
                .map_or(json!("x"), |items| sample(items, fill));
            Value::Array(vec![item; count])
        }
        _ => json!("x"),
    }
}

fn object_of(map: &Map<String, Value>, fill: bool) -> Value {
    let mut object = Map::new();
    let required = required_of(map);
    if let Some(properties) = map.get("properties").and_then(Value::as_object) {
        for (key, property) in properties {
            if required.contains(key) {
                object.insert(key.clone(), sample(property, fill));
            } else if fill && closed(map) {
                object.insert(key.clone(), Value::Null);
            }
        }
    }
    Value::Object(object)
}

fn merge(base: Value, extra: Value) -> Value {
    match (base, extra) {
        (Value::Object(mut base), Value::Object(extra)) => {
            base.extend(extra);
            Value::Object(base)
        }
        (Value::Null, extra) => extra,
        (_, extra) => extra,
    }
}

/// The record at the end of `steps`, with the path to it created on the way.
fn build(schema: &Value, steps: &[Step], fill: bool) -> Value {
    match steps.split_first() {
        None => sample(schema, fill),
        Some((Step::Prop(name), rest)) => {
            let mut value = sample(schema, fill);
            let child = build(&schema["properties"][name.as_str()], rest, fill);
            value.as_object_mut().unwrap().insert(name.clone(), child);
            value
        }
        Some((Step::Items, rest)) => Value::Array(vec![build(&schema["items"], rest, fill)]),
        Some((Step::Branch(selection, index), rest)) => {
            let own = schema.as_object().map_or(Value::Null, |map| {
                if map.contains_key("properties") {
                    object_of(map, fill)
                } else {
                    Value::Null
                }
            });
            merge(own, build(&schema[*selection][*index], rest, fill))
        }
    }
}

fn record_mut<'a>(mut value: &'a mut Value, steps: &[Step]) -> &'a mut Map<String, Value> {
    for step in steps {
        value = match step {
            Step::Prop(name) => &mut value[name.as_str()],
            Step::Items => &mut value[0],
            Step::Branch(..) => value,
        };
    }
    value.as_object_mut().expect("the position is a record")
}

/// Starting values for tools whose schema is conditional on one property; the first that
/// leaves the position's property out and validates is used.
fn seeds(tool: &str) -> Vec<Value> {
    if tool == "shell" {
        vec![
            json!({"command": "x"}),
            json!({"action": "poll", "job_id": "job-1"}),
            json!({"action": "stdin", "job_id": "job-1"}),
        ]
    } else {
        vec![json!({})]
    }
}

struct Reader<'a> {
    executor: &'a Arc<ToolExecutor>,
    spec: &'a ToolSpec,
    canonical: &'a jsonschema::Validator,
}

impl Reader<'_> {
    /// What the receiving side makes of `input` before the handler: the arguments it
    /// executes with, or why they are refused. Meta tools go through
    /// `drop_ignored_arguments` and the published schema, the others through the
    /// executor's `validate_call` (its null reading included). Both give the arguments that
    /// reach the handler, so a null and an omission are compared by what they become.
    fn read(&self, input: &Value) -> Result<Option<Value>, String> {
        let name = self.spec.name.as_str();
        if is_meta(name) {
            let mut normalized = input.clone();
            drop_ignored_arguments(name, &mut normalized)?;
            return if self.canonical.is_valid(&normalized) {
                Ok(Some(normalized))
            } else {
                Err("schema".into())
            };
        }
        self.executor
            .validate_call(
                ToolExecutionContext::default(),
                name.to_owned(),
                "call".into(),
                input.clone(),
            )
            .map(|call| Some(call.scope_approved().normalized_args().clone()))
            .map_err(|error| error.to_string())
    }
}

fn accepted_pair(
    reader: &Reader<'_>,
    schema: &Value,
    position: &Position,
    seed: &Value,
) -> Option<(Value, Value)> {
    let mut omitted = build(schema, &position.steps, false);
    if let (Some(root), Some(seed)) = (omitted.as_object_mut(), seed.as_object()) {
        root.extend(seed.clone());
    }
    if record_mut(&mut omitted, &position.steps).contains_key(&position.key) {
        return None;
    }
    reader.read(&omitted).ok()?;
    let mut nulled = omitted.clone();
    record_mut(&mut nulled, &position.steps).insert(position.key.clone(), Value::Null);
    Some((omitted, nulled))
}

fn effective_tools() -> (Arc<ToolExecutor>, Vec<ToolSpec>) {
    let executor = executor();
    let tools = effective_catalog(&executor);
    (executor, tools)
}

// Given: the catalog the runtime offers: meta ops, standard and optional tools
// When: each tool's canonical schema is projected for Codex
// Then: a tool the projection changes is marked, and a marked tool is one it changes; the
// compiled (pure) catalog lists the same marks
#[test]
fn every_tool_the_projection_changes_is_marked() {
    let (_, tools) = effective_tools();
    assert!(tools.len() > 60, "the catalog is {} tools", tools.len());
    let mut wrong = Vec::new();
    for tool in &tools {
        let mut records = Vec::new();
        closed_records(&tool.input_schema, "", &mut records);
        let changes = records.iter().any(|(_, names, required)| names != required);
        if changes != tool.codex_nullable_closed_v1 {
            wrong.push(format!(
                "{}: optional-in-closed-record={changes}, marked={}",
                tool.name, tool.codex_nullable_closed_v1
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let mut pure: Vec<ToolSpec> = crate::compiled_standard_tool_catalog();
    pure.extend(
        tools::compiled_catalog::optional_tools()
            .into_iter()
            .map(|spec| {
                ToolSpec {
                    description_overridden: false,
                    codex_nullable_closed_v1: false,
                    name: spec.name,
                    description: spec.description,
                    input_schema: spec.input_schema,
                }
                .with_codex_nullable_closed_mark()
            }),
    );
    for spec in pure {
        let live = tools.iter().find(|tool| tool.name == spec.name).unwrap();
        assert_eq!(live, &spec, "{}", spec.name);
    }
}

// Given: every tool of the catalog serialized for Codex, top-level and Lite
// When: the closed records of each sent `parameters` are walked
// Then: each lists every property in `required`, none of the canonical records, properties
// or branches is lost (Lite may drop branches only with the conditions the backend rejects)
#[test]
fn every_closed_record_sent_to_codex_lists_all_its_properties() {
    let (_, tools) = effective_tools();
    let mut problems = Vec::new();
    for lite in [false, true] {
        let form = if lite { "lite" } else { "top-level" };
        let sent = wire(&tools, lite);
        assert_eq!(sent.len(), tools.len());
        for (tool, sent) in tools.iter().zip(&sent) {
            assert_eq!(sent["name"], tool.name.as_str());
            if sent.get("parameters").is_none() {
                assert_eq!(sent["type"], "custom", "{}", tool.name);
                continue;
            }
            let mut canonical = Vec::new();
            closed_records(&tool.input_schema, "", &mut canonical);
            let mut records = Vec::new();
            closed_records(&sent["parameters"], "", &mut records);
            for (path, names, required) in &records {
                if !names.is_subset(required) {
                    problems.push(format!(
                        "{form} {}{path}: not required {:?}",
                        tool.name,
                        names.difference(required).collect::<Vec<_>>()
                    ));
                }
            }
            let sent_keys: Vec<_> = records.iter().map(|(_, names, _)| names).collect();
            let canonical_keys: Vec<_> = canonical.iter().map(|(_, names, _)| names).collect();
            if !lite && sent_keys.len() != canonical_keys.len() {
                problems.push(format!(
                    "{form} {}: {} closed records sent, {} canonical",
                    tool.name,
                    sent_keys.len(),
                    canonical_keys.len()
                ));
            }
            for names in sent_keys {
                if !canonical_keys.contains(&names) {
                    problems.push(format!(
                        "{form} {}: a sent record has unknown properties {names:?}",
                        tool.name
                    ));
                }
            }
            if !lite {
                for (_, names, _) in &canonical {
                    if !records.iter().any(|(_, sent, _)| sent == names) {
                        problems.push(format!(
                            "{form} {}: canonical record {names:?} lost",
                            tool.name
                        ));
                    }
                }
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

// Given: every property the canonical schemas leave optional in a closed record
// When: the only difference between two calls is that property being `null` or omitted
// Then: the receiving side reads both the same way, and both are accepted; a call shaped as
// Codex answers (every other optional property `null` too) validates against the schema
// that was sent and reads like the call with those properties omitted
#[test]
fn null_reads_as_omitted_at_every_promoted_position() {
    let (executor, tools) = effective_tools();
    let top_level = wire(&tools, false);
    let lite = wire(&tools, true);
    let mut checked = BTreeSet::new();
    let mut nullable = BTreeSet::new();
    let mut problems = Vec::new();
    for (index, tool) in tools.iter().enumerate() {
        let canonical = jsonschema::validator_for(&tool.input_schema).unwrap();
        let reader = Reader {
            executor: &executor,
            spec: tool,
            canonical: &canonical,
        };
        let sent: Vec<_> = [&top_level[index], &lite[index]]
            .into_iter()
            .filter(|sent| sent.get("parameters").is_some())
            .map(|sent| jsonschema::validator_for(&sent["parameters"]).unwrap())
            .collect();
        let mut found = Vec::new();
        positions(&tool.input_schema, &mut Vec::new(), &mut found);
        for position in found {
            let place = label(&tool.input_schema, &position.steps, &position.key);
            let place = format!("{}/{place}", tool.name);
            if position.accepts_null {
                nullable.insert(place.clone());
            }
            let pair = seeds(&tool.name).into_iter().find_map(|seed| {
                accepted_pair(&reader, &tool.input_schema, &position, &seed)
                    .map(|pair| (pair, seed))
            });
            let Some(((omitted, nulled), seed)) = pair else {
                problems.push(format!(
                    "{place}: no valid call without it, so the position cannot be exercised"
                ));
                continue;
            };
            checked.insert(place.clone());
            let read_omitted = reader.read(&omitted);
            let read_nulled = reader.read(&nulled);
            if position.accepts_null {
                if read_nulled.is_err() {
                    problems.push(format!("{place}: a null the schema accepts is refused"));
                }
                if let Ok(Some(value)) = &read_nulled
                    && record_mut(&mut value.clone(), &position.steps).get(&position.key)
                        != Some(&Value::Null)
                {
                    problems.push(format!(
                        "{place}: the explicit null does not reach the handler"
                    ));
                }
            } else if read_nulled != read_omitted {
                problems.push(format!(
                    "{place}: null reads as {read_nulled:?}, omitted as {read_omitted:?}"
                ));
            }
            let mut answer = build(&tool.input_schema, &position.steps, true);
            if let (Some(root), Some(seed)) = (answer.as_object_mut(), seed.as_object()) {
                root.extend(seed.clone());
            }
            for (form, validator) in ["top-level", "lite"].into_iter().zip(&sent) {
                if !validator.is_valid(&answer) {
                    problems.push(format!(
                        "{place}: an all-null answer is rejected by the {form} schema"
                    ));
                }
            }
            let read_answer = reader.read(&answer);
            let mut expected = build(&tool.input_schema, &position.steps, false);
            if let (Some(root), Some(seed)) = (expected.as_object_mut(), seed.as_object()) {
                root.extend(seed.clone());
            }
            match (&read_answer, reader.read(&expected)) {
                (Ok(Some(read)), Ok(Some(want))) => {
                    let mut read = read.clone();
                    strip_nullable(&mut read, &tool.input_schema);
                    let mut want = want;
                    strip_nullable(&mut want, &tool.input_schema);
                    if read != want {
                        problems.push(format!("{place}: the answer reads differently from the call without those properties"));
                    }
                }
                (Ok(_), Ok(_)) => {}
                (answer, expected) => {
                    problems.push(format!("{place}: answer {answer:?} vs {expected:?}"))
                }
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
    let meta = checked
        .iter()
        .filter(|place| is_meta(place.split('/').next().unwrap()))
        .count();
    println!(
        "positions exercised: {meta} meta, {} other",
        checked.len() - meta
    );
    assert!(
        checked.len() > 150,
        "only {} positions were exercised",
        checked.len()
    );
    assert_eq!(
        nullable.iter().map(String::as_str).collect::<Vec<_>>(),
        ORIGINALLY_NULLABLE,
        "the canonical schemas that already accept null"
    );
}

/// Removes the properties that keep their own `null`, so two reads can be compared.
fn strip_nullable(value: &mut Value, schema: &Value) {
    let _ = schema;
    if let Value::Object(object) = value {
        object.retain(|key, child| !(key == "parent" && child.is_null()));
        for child in object.values_mut() {
            strip_nullable(child, schema);
        }
    } else if let Value::Array(items) = value {
        for child in items {
            strip_nullable(child, schema);
        }
    }
}
