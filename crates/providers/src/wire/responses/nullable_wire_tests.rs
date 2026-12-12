//! What a marked tool looks like on each wire. Expected values are written out by hand, so
//! they do not depend on the projection function they check.

use serde_json::{Value, json};

use super::{ResponsesDialect, ResponsesRequestOptions, to_wire_request};
use crate::message::{ChatRequest, ToolSpec};
use crate::models::CodexModelCapabilities;

fn canonical() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {"type": "string"},
            "limit": {"type": "integer", "minimum": 1},
            "mode": {"type": "string", "enum": ["a", "b"], "default": "a"},
            "free": {"type": "object", "additionalProperties": {"type": "string"}}
        },
        "required": ["path"],
        "additionalProperties": false
    })
}

fn conditional() -> Value {
    json!({
        "type": "object",
        "properties": {"action": {"type": "string", "enum": ["start", "poll"]}, "command": {"type": "string"}, "job_id": {"type": "string"}},
        "additionalProperties": false,
        "allOf": [{
            "if": {"properties": {"action": {"enum": ["poll"]}}, "required": ["action"]},
            "then": {"required": ["job_id"], "not": {"anyOf": [{"required": ["command"]}]}},
            "else": {"required": ["command"]}
        }]
    })
}

fn spec(name: &str, schema: Value, marked: bool) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: format!("{name} tool"),
        description_overridden: false,
        codex_nullable_closed_v1: marked,
        input_schema: schema,
    }
}

fn request(tools: Vec<ToolSpec>) -> ChatRequest {
    let mut request: ChatRequest = serde_json::from_value(json!({
        "model": "gpt-6-astra",
        "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
    }))
    .unwrap();
    request.tools = tools;
    request
}

fn wire(request: &ChatRequest, dialect: ResponsesDialect, lite: bool) -> Value {
    serde_json::to_value(to_wire_request(
        request,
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
}

fn tools_of(wire: &Value, lite: bool) -> Vec<Value> {
    let tools = if lite {
        &wire["input"][0]["tools"][0]["tools"]
    } else {
        &wire["tools"][0]["tools"]
    };
    tools.as_array().unwrap().clone()
}

fn by_name<'a>(tools: &'a [Value], name: &str) -> &'a Value {
    tools.iter().find(|tool| tool["name"] == name).unwrap()
}

// Given: a marked tool with required, optional and free-form properties
// When: serialized for top-level `tools` and for the Lite namespace
// Then: its closed record lists every property, each added one accepts null, the free-form
// map is untouched, and the canonical spec is unchanged
#[test]
fn a_marked_tool_is_sent_with_every_property_required_and_nullable() {
    let expected = json!({
        "type": "object",
        "properties": {
            "path": {"type": "string"},
            "limit": {"type": ["integer", "null"], "minimum": 1},
            "mode": {"anyOf": [{"type": "string", "enum": ["a", "b"]}, {"type": "null"}], "default": "a"},
            "free": {"type": ["object", "null"], "additionalProperties": {"type": "string"}}
        },
        "required": ["path", "free", "limit", "mode"],
        "additionalProperties": false
    });
    let request = request(vec![spec("probe", canonical(), true)]);
    for lite in [false, true] {
        let wire = wire(&request, ResponsesDialect::Codex, lite);
        let tools = tools_of(&wire, lite);
        assert_eq!(by_name(&tools, "probe")["parameters"], expected, "{lite}");
        assert!(by_name(&tools, "probe").get("strict").is_none());
    }
    assert_eq!(request.tools[0].input_schema, canonical());
}

// Given: a marked tool whose conditions name an optional property in `required`
// When: serialized for the top-level namespace and for Lite
// Then: the top-level form keeps the conditions and makes "required" mean "present and not null";
// Lite keeps the sanitizer's weakening (no conditions come back, no `not` is added)
#[test]
fn conditions_survive_top_level_and_are_not_revived_for_lite() {
    let present = json!({"not": {"type": "null"}});
    let nullable = json!({"type": ["string", "null"]});
    let top_level = json!({
        "type": "object",
        "properties": {
            "action": {"anyOf": [{"type": "string", "enum": ["start", "poll"]}, {"type": "null"}]},
            "command": nullable, "job_id": nullable
        },
        "required": ["action", "command", "job_id"],
        "additionalProperties": false,
        "allOf": [{
            "if": {"properties": {"action": {"allOf": [{"enum": ["poll"]}, present]}}, "required": ["action"]},
            "then": {
                "required": ["job_id"],
                "properties": {"job_id": present},
                "not": {"anyOf": [{"required": ["command"], "properties": {"command": present}}]}
            },
            "else": {"required": ["command"], "properties": {"command": present}}
        }]
    });
    let lite = json!({
        "type": "object",
        "properties": top_level["properties"],
        "required": ["action", "command", "job_id"],
        "additionalProperties": false,
        "allOf": [{}]
    });
    let request = request(vec![spec("probe", conditional(), true)]);
    let sent = |is_lite| {
        let wire = wire(&request, ResponsesDialect::Codex, is_lite);
        by_name(&tools_of(&wire, is_lite), "probe")["parameters"].clone()
    };
    assert_eq!(sent(false), top_level);
    assert_eq!(sent(true), lite);
}

// Given: an unmarked tool, and a marked tool sent to every other dialect
// When: serialized
// Then: Codex sends the unmarked schema as it always did, and the official Responses API
// keeps the canonical schema with `strict:false`
#[test]
fn only_marked_codex_function_tools_are_projected() {
    let unmarked = request(vec![spec("probe", canonical(), false)]);
    let marked = request(vec![spec("probe", canonical(), true)]);
    for lite in [false, true] {
        let wire = wire(&unmarked, ResponsesDialect::Codex, lite);
        assert_eq!(
            by_name(&tools_of(&wire, lite), "probe")["parameters"],
            canonical()
        );
    }
    let official = wire(&marked, ResponsesDialect::OpenAi, false);
    assert_eq!(official["tools"][0]["parameters"], canonical());
    assert_eq!(official["tools"][0]["strict"], false);
    assert_eq!(official, wire(&unmarked, ResponsesDialect::OpenAi, false));
}

// Given: marked and unmarked specs of the same tools, listed in different orders
// When: serialized by Anthropic, Chat Completions, official Responses and unmarked Codex
// Then: the bytes are identical, and the mark appears on no wire
#[test]
fn the_mark_never_changes_or_reaches_another_wire() {
    let tools = |marked: bool, reverse: bool| {
        let mut tools = vec![
            spec("alpha", canonical(), marked),
            spec("beta", conditional(), marked),
        ];
        if reverse {
            tools.reverse();
        }
        tools
    };
    let serialized: Vec<(String, String)> = [(false, false), (true, true)]
        .into_iter()
        .map(|(marked, reverse)| {
            let request = request(tools(marked, reverse));
            let anthropic =
                serde_json::to_string(&crate::wire::anthropic::to_wire_request(&request, false))
                    .unwrap();
            let chat =
                serde_json::to_string(&crate::wire::openai::to_wire_request(&request, false))
                    .unwrap();
            (anthropic, chat)
        })
        .collect();
    assert_eq!(serialized[0].0, serialized[1].0, "anthropic");
    assert_eq!(serialized[0].1, serialized[1].1, "chat completions");
    // Order is a property of the request, not of the mark: the same order gives the same bytes.
    let plain = request(tools(false, false));
    let flagged = request(tools(true, false));
    let official = |request: &ChatRequest| {
        serde_json::to_string(&wire(request, ResponsesDialect::OpenAi, false)).unwrap()
    };
    assert_eq!(official(&plain), official(&flagged));
    for text in [&serialized[1].0, &serialized[1].1, &official(&flagged)] {
        assert!(!text.contains("codex_nullable"), "{text}");
    }
    let codex = |request: &ChatRequest, lite| {
        serde_json::to_string(&wire(request, ResponsesDialect::Codex, lite)).unwrap()
    };
    assert_ne!(codex(&plain, false), codex(&flagged, false));
    assert!(!codex(&flagged, false).contains("codex_nullable"));
    assert!(!codex(&flagged, true).contains("codex_nullable"));
}

// Given: a ToolSpec serialized for storage / When: the mark is false vs true
// Then: false is not written and an absent mark reads as false; true round-trips
#[test]
fn the_mark_is_stored_only_when_set() {
    let plain = serde_json::to_value(spec("probe", json!({}), false)).unwrap();
    assert!(plain.get("codex_nullable_closed_v1").is_none());
    assert!(
        !serde_json::from_value::<ToolSpec>(plain)
            .unwrap()
            .codex_nullable_closed_v1
    );
    let marked = serde_json::to_value(spec("probe", json!({}), true)).unwrap();
    assert_eq!(marked["codex_nullable_closed_v1"], true);
    assert!(
        serde_json::from_value::<ToolSpec>(marked)
            .unwrap()
            .codex_nullable_closed_v1
    );
}
