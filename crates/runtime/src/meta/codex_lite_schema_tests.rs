//! The Codex Responses Lite backend compiles every tool schema as a strict schema and
//! answers HTTP 400 `invalid_json_schema` ("Unimplemented keys") for the keywords it does
//! not implement. These tests serialize the tools the runtime itself owns the way a Lite
//! request does and fail on any such keyword, so a new tool cannot silently break Codex.

use providers::wire::responses::{ResponsesRequestOptions, to_wire_request};
use providers::{ChatRequest, CodexModelCapabilities, ResponsesDialect, ToolSpec};
use serde_json::{Value, json};

use super::registry::{META_OPS, MetaOp};

/// Keywords the backend reported as unimplemented (`uniqueItems`, `if` / `then` / `else` in
/// #816, `not` for `wait` afterwards). Kept literal so the test does not depend on the list
/// the sanitizer itself uses.
const REJECTED: [&str; 5] = ["not", "uniqueItems", "if", "then", "else"];

/// Schema-valued positions, so a property that is merely *named* `not` is not a keyword.
fn violations(schema: &Value, path: &str, found: &mut Vec<String>) {
    let Value::Object(map) = schema else { return };
    for (key, child) in map {
        let here = format!("{path}.{key}");
        if REJECTED.contains(&key.as_str()) {
            found.push(here.clone());
        }
        match (key.as_str(), child) {
            (
                "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas",
                Value::Object(named),
            ) => {
                for (name, value) in named {
                    violations(value, &format!("{here}.{name}"), found);
                }
            }
            ("dependencies", Value::Object(named)) => {
                for (name, value) in named.iter().filter(|(_, value)| value.is_object()) {
                    violations(value, &format!("{here}.{name}"), found);
                }
            }
            ("allOf" | "anyOf" | "oneOf" | "prefixItems", Value::Array(branches)) => {
                for (index, value) in branches.iter().enumerate() {
                    violations(value, &format!("{here}[{index}]"), found);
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
                Value::Array(tuple),
            ) => {
                for (index, value) in tuple.iter().enumerate() {
                    violations(value, &format!("{here}[{index}]"), found);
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
            ) => violations(child, &here, found),
            _ => {}
        }
    }
}

fn lite_wire(tools: Vec<ToolSpec>) -> Value {
    let request: ChatRequest = serde_json::from_value(json!({
        "model": "gpt-6-astra",
        "messages": [
            {"role": "system", "content": [{"type": "text", "text": "rules"}]},
            {"role": "user", "content": [{"type": "text", "text": "hi"}]}
        ],
        "tools": tools,
    }))
    .unwrap();
    serde_json::to_value(to_wire_request(
        &request,
        &ResponsesRequestOptions {
            dialect: ResponsesDialect::Codex,
            prompt_cache_key: None,
            codex_model: Some(CodexModelCapabilities {
                use_responses_lite: true,
                ..CodexModelCapabilities::default()
            }),
        },
    ))
    .unwrap()
}

// Given: every runtime meta tool, every compiled standard tool and the metadata of the
// optional browser, web and LSP tools
// When: serialized as a Codex Responses Lite request (`additional_tools` namespace)
// Then: no tool's `parameters` carries a keyword the strict schema check rejects
#[test]
fn every_runtime_owned_tool_is_free_of_codex_lite_unsupported_keywords() {
    let mut tools: Vec<ToolSpec> = META_OPS
        .iter()
        .map(|name| MetaOp::from_name(name).unwrap().spec())
        .collect();
    tools.extend(crate::compiled_standard_tool_catalog());
    tools.extend(
        tools::compiled_catalog::optional_tools()
            .into_iter()
            .map(|spec| ToolSpec {
                description_overridden: false,
                codex_nullable_closed_v1: false,
                name: spec.name,
                description: spec.description,
                input_schema: spec.input_schema,
            }),
    );
    let expected = tools.len();
    let wire = lite_wire(tools);
    let sent = wire["input"][0]["tools"][0]["tools"].as_array().unwrap();
    assert_eq!(sent.len(), expected, "every tool is on the wire");
    let mut found = Vec::new();
    for tool in sent {
        violations(
            &tool["parameters"],
            tool["name"].as_str().unwrap(),
            &mut found,
        );
    }
    assert!(found.is_empty(), "unsupported keywords sent: {found:?}");
}

// Given: the `wait` tool, whose run_id / run_ids are a union rather than exclusive alternatives
// When: the canonical schema and its Lite wire copy are compared
// Then: the canonical schema carries no `oneOf` / `not` branches that the Lite sanitizer would
// have to drop, so the union contract reaches the model unchanged; only `uniqueItems` on
// run_ids (dropped on the wire, deduplicated by normalization) differs
#[test]
fn the_canonical_wait_schema_has_no_exclusivity_branches_to_strip() {
    let spec = MetaOp::from_name("wait").unwrap().spec();
    assert!(spec.input_schema.get("oneOf").is_none());
    let mut found = Vec::new();
    violations(&spec.input_schema, "wait", &mut found);
    assert_eq!(found, ["wait.properties.run_ids.uniqueItems"]);
    let wire = lite_wire(vec![spec.clone()]);
    let sent = &wire["input"][0]["tools"][0]["tools"][0]["parameters"];
    assert!(sent.get("oneOf").is_none());
    assert_eq!(
        sent["properties"]["run_id"]["description"],
        spec.input_schema["properties"]["run_id"]["description"]
    );
    assert_eq!(
        sent["properties"]["run_ids"]["description"],
        spec.input_schema["properties"]["run_ids"]["description"]
    );
}

// Given: a schema with `not` inside tuple-form `items` and `dependencies`, and a property named `not`
// When: the scanner above walks it
// Then: it reports exactly the keyword positions, so a blind spot cannot hide a rejected keyword
#[test]
fn the_scanner_sees_tuple_items_and_dependencies_but_not_property_names() {
    let schema = json!({
        "properties": {"not": {"type": "string"}},
        "items": [{"type": "string"}, {"not": {"type": "null"}}],
        "dependencies": {"a": {"uniqueItems": true}, "b": ["not"]}
    });
    let mut found = Vec::new();
    violations(&schema, "t", &mut found);
    found.sort();
    assert_eq!(
        found,
        ["t.dependencies.a.uniqueItems", "t.items[1].not"].map(String::from)
    );
}

// Given: every runtime meta tool and compiled standard tool, among them `shell` and `send`
// whose canonical schemas start with a top-level `allOf` (#1669)
// When: serialized as an OpenAI-compatible Chat Completions request
// Then: no tool's `parameters` carries a top-level `oneOf` / `allOf` / `anyOf` / `not`,
// which that API answers with HTTP 400, while the nested conditions stay in the schema
#[test]
fn chat_completions_tool_parameters_have_no_top_level_combinators() {
    let mut tools: Vec<ToolSpec> = META_OPS
        .iter()
        .map(|name| MetaOp::from_name(name).unwrap().spec())
        .collect();
    tools.extend(crate::compiled_standard_tool_catalog());
    for name in ["shell", "send"] {
        let spec = tools.iter().find(|spec| spec.name == name).unwrap();
        assert!(spec.input_schema.get("allOf").is_some(), "{name} canonical");
    }
    let request: ChatRequest = serde_json::from_value(json!({
        "model": "gpt-test", "messages": [], "tools": tools,
    }))
    .unwrap();
    let wire =
        serde_json::to_value(providers::wire::openai::to_wire_request(&request, false)).unwrap();
    let sent = wire["tools"].as_array().unwrap();
    assert_eq!(sent.len(), tools.len(), "every tool is on the wire");
    for tool in sent {
        let parameters = &tool["function"]["parameters"];
        for keyword in ["oneOf", "allOf", "anyOf", "not"] {
            assert!(
                parameters.get(keyword).is_none(),
                "{} top-level {keyword}",
                tool["function"]["name"]
            );
        }
    }
    let shell = sent
        .iter()
        .find(|t| t["function"]["name"] == "shell")
        .unwrap();
    assert!(shell["function"]["parameters"]["properties"]["action"].is_object());
}

/// Every tool's `(name, parameters)` found anywhere in a serialized request, whichever
/// provider shape carries it: Anthropic `input_schema`, Chat Completions `function.parameters`,
/// Responses `parameters` (also inside the Lite `additional_tools` namespace).
fn wire_parameters(value: &Value, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Object(map) => {
            let schema = ["parameters", "input_schema"]
                .iter()
                .find_map(|key| map.get(*key).filter(|schema| schema.is_object()));
            if let (Some(Value::String(name)), Some(schema)) = (map.get("name"), schema) {
                out.push((name.clone(), schema.clone()));
            }
            map.values().for_each(|child| wire_parameters(child, out));
        }
        Value::Array(items) => items.iter().for_each(|child| wire_parameters(child, out)),
        _ => {}
    }
}

// Given: every runtime meta tool and compiled standard tool
// When: serialized for each provider wire (Anthropic, Chat Completions, Responses, Codex and
// Codex Lite), several of which drop a top-level `oneOf` / `anyOf` / `allOf`
// Then: the schema the model sees still lists every top-level property the canonical schema
// declares and every top-level required argument, and the canonical schema itself has no
// top-level `oneOf` / `anyOf` that would carry them only inside a branch
#[test]
fn every_wire_schema_keeps_the_top_level_properties_and_required_arguments() {
    let mut tools: Vec<ToolSpec> = META_OPS
        .iter()
        .map(|name| MetaOp::from_name(name).unwrap().spec())
        .collect();
    tools.extend(crate::compiled_standard_tool_catalog());
    let chat: ChatRequest = serde_json::from_value(json!({
        "model": "gpt-test", "messages": [], "tools": tools,
    }))
    .unwrap();
    let responses = |dialect, lite| {
        serde_json::to_value(providers::wire::responses::to_wire_request(
            &chat,
            &ResponsesRequestOptions {
                dialect,
                prompt_cache_key: None,
                codex_model: Some(CodexModelCapabilities {
                    use_responses_lite: lite,
                    ..CodexModelCapabilities::default()
                }),
            },
        ))
        .unwrap()
    };
    let wires = [
        (
            "anthropic",
            serde_json::to_value(providers::wire::anthropic::to_wire_request(&chat, false))
                .unwrap(),
        ),
        (
            "chat_completions",
            serde_json::to_value(providers::wire::openai::to_wire_request(&chat, false)).unwrap(),
        ),
        ("responses", responses(ResponsesDialect::OpenAi, false)),
        ("codex", responses(ResponsesDialect::Codex, false)),
        ("codex_lite", responses(ResponsesDialect::Codex, true)),
    ];
    for tool in &tools {
        for keyword in ["oneOf", "anyOf"] {
            assert!(
                tool.input_schema.get(keyword).is_none(),
                "{} has a top-level {keyword}, which providers drop",
                tool.name
            );
        }
    }
    for (wire, request) in &wires {
        let mut sent = Vec::new();
        wire_parameters(request, &mut sent);
        for tool in &tools {
            let found = sent.iter().find(|(name, _)| *name == tool.name);
            // Responses carries `apply_patch` as a freeform grammar tool, with no JSON schema.
            if found.is_none()
                && tool.name == "apply_patch"
                && ["responses", "codex", "codex_lite"].contains(wire)
            {
                continue;
            }
            let (_, parameters) =
                found.unwrap_or_else(|| panic!("{wire}: {} is not on the wire", tool.name));
            let canonical = tool.input_schema["properties"].as_object();
            for property in canonical.into_iter().flat_map(|map| map.keys()) {
                assert!(
                    parameters["properties"].get(property).is_some(),
                    "{wire}: {}.{property} is not visible to the model",
                    tool.name
                );
            }
            for required in tool.input_schema["required"]
                .as_array()
                .into_iter()
                .flatten()
            {
                assert!(
                    parameters["required"]
                        .as_array()
                        .is_some_and(|list| list.contains(required)),
                    "{wire}: {} does not require {required}",
                    tool.name
                );
            }
        }
    }
}
