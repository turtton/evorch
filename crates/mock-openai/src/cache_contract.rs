//! Independent assertions for the prompt prefix captured at the HTTP boundary.
//!
//! These checks protect reusable request content; they do not predict a service's
//! cache hit rate. They deliberately do not use the provider's cache observer.
//! JSON object key order is not observable through `Value`; array order and all
//! string bytes (including serialized function arguments) are compared exactly.

use serde_json::{Map, Value};

/// Wire format of the captured request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheProtocol {
    /// Chat Completions (`messages`), used by OpenAI-compatible endpoints.
    OpenAi,
    /// Responses API (`input` plus optional `instructions`), shared by the Codex
    /// backend (developer input message) and the official OpenAI provider.
    Codex,
    /// Anthropic Messages.
    Anthropic,
}

impl CacheProtocol {
    fn history_key(self) -> &'static str {
        match self {
            Self::OpenAi | Self::Anthropic => "messages",
            Self::Codex => "input",
        }
    }
}

/// Require unchanged input settings and the entire previous conversation prefix.
///
/// Only root `stream` / `stream_options` and the placement of Anthropic message
/// block `cache_control: {"type": "ephemeral"}` markers are normalized. Tool
/// definitions, nested tool arguments, system content, and unknown fields remain
/// part of the comparison. Identical requests are permitted for retries.
///
/// # Errors
/// Returns an explanation for a malformed request or a changed input prefix.
pub fn assert_append_only(
    protocol: CacheProtocol,
    previous: &Value,
    current: &Value,
) -> Result<(), String> {
    let (previous_settings, previous_history) = request_parts(protocol, previous)?;
    let (current_settings, current_history) = request_parts(protocol, current)?;
    same_settings(&previous_settings, &current_settings)?;
    if current_history.len() < previous_history.len() {
        return Err("conversation history shrank without a compaction boundary".to_owned());
    }
    for (index, (old, new)) in previous_history.iter().zip(&current_history).enumerate() {
        if old != new {
            return Err(format!("previous conversation item {index} changed"));
        }
    }
    Ok(())
}

/// Permit conversation replacement at one verified compaction boundary.
///
/// The caller MUST identify the boundary using a successful `Compacted` event
/// from the same run, pass that event's checkpoint ID, and consume the exception
/// exactly once. A request containing checkpoint text alone does not authorize
/// this assertion. All later ordinary requests must use [`assert_append_only`]
/// against the new baseline. Failed compaction does not create an exception.
///
/// Input settings and system/developer instructions still must remain unchanged.
/// The checkpoint must be new and occur exactly once as a user message, with a
/// nonempty summary after `[COMPACTION CHECKPOINT {checkpoint_id}]\n`.
/// Codex also permits exactly one newly inserted compaction item whose opaque
/// encrypted_content did not occur in the previous history. The caller still
/// must verify and consume the successful Compacted event exactly once.
///
/// # Errors
/// Returns an explanation for malformed input, a changed configuration or
/// instruction, or a missing, reused, or duplicated checkpoint.
pub fn assert_compaction_transition(
    protocol: CacheProtocol,
    previous: &Value,
    current: &Value,
    checkpoint_id: &str,
) -> Result<(), String> {
    if checkpoint_id.is_empty() || checkpoint_id.contains(['\n', '\r', '[', ']']) {
        return Err("invalid compaction checkpoint ID".to_owned());
    }
    let (previous_settings, previous_history) = request_parts(protocol, previous)?;
    let (current_settings, current_history) = request_parts(protocol, current)?;
    same_settings(&previous_settings, &current_settings)?;
    let instructions = |history: &[Value]| {
        history
            .iter()
            .filter(|item| matches!(item["role"].as_str(), Some("system" | "developer")))
            .cloned()
            .collect::<Vec<_>>()
    };
    if instructions(&previous_history) != instructions(&current_history) {
        return Err("system/developer messages changed during compaction".to_owned());
    }
    new_checkpoint(protocol, &previous_history, &current_history, checkpoint_id)
}

/// Require the one new compaction checkpoint of [`assert_compaction_transition`] and nothing
/// else: settings, tools and system/developer instructions may differ.
///
/// This is for a boundary whose request may be rebuilt besides its history replacement (a
/// role-chain switch to another provider or resolved model). The caller MUST identify the
/// boundary with a successful `Compacted` event of the same run and pass its checkpoint ID,
/// exactly as for [`assert_compaction_transition`].
///
/// # Errors
/// Returns an explanation for an invalid ID, malformed input, or a missing, reused, or
/// duplicated checkpoint.
pub fn assert_new_checkpoint(
    protocol: CacheProtocol,
    previous: &Value,
    current: &Value,
    checkpoint_id: &str,
) -> Result<(), String> {
    if checkpoint_id.is_empty() || checkpoint_id.contains(['\n', '\r', '[', ']']) {
        return Err("invalid compaction checkpoint ID".to_owned());
    }
    let (_, previous_history) = request_parts(protocol, previous)?;
    let (_, current_history) = request_parts(protocol, current)?;
    new_checkpoint(protocol, &previous_history, &current_history, checkpoint_id)
}

fn new_checkpoint(
    protocol: CacheProtocol,
    previous_history: &[Value],
    current_history: &[Value],
    checkpoint_id: &str,
) -> Result<(), String> {
    if protocol == CacheProtocol::Codex {
        let new_items: Vec<_> = current_history
            .iter()
            .filter(|item| item["type"] == "compaction")
            .filter(|item| {
                !previous_history.iter().any(|old| {
                    old["type"] == "compaction"
                        && old["encrypted_content"] == item["encrypted_content"]
                })
            })
            .collect();
        if new_items.len() == 1 {
            return Ok(());
        }
        if !new_items.is_empty() {
            return Err("expected exactly one new Codex compaction item".to_owned());
        }
    }
    let marker = format!("[COMPACTION CHECKPOINT {checkpoint_id}]\n");
    if previous_history
        .iter()
        .flat_map(message_texts)
        .any(|text| text.starts_with(&marker))
    {
        return Err("compaction checkpoint was already present in previous input".to_owned());
    }
    let checkpoints: Vec<_> = current_history
        .iter()
        .filter(|item| item["role"] == "user")
        .flat_map(message_texts)
        .filter_map(|text| text.strip_prefix(&marker))
        .collect();
    if checkpoints.len() != 1 || checkpoints[0].trim().is_empty() {
        return Err(
            "expected exactly one new user compaction checkpoint with a summary".to_owned(),
        );
    }
    Ok(())
}

fn request_parts(
    protocol: CacheProtocol,
    request: &Value,
) -> Result<(Map<String, Value>, Vec<Value>), String> {
    let mut settings = request
        .as_object()
        .ok_or("request must be a JSON object")?
        .clone();
    required_string(request, "model")?;
    // Codex CLI 0.166.0 carries instructions as a developer input message and has no
    // top-level `instructions`; the official OpenAI dialect still sends one.
    if protocol == CacheProtocol::Codex
        && request
            .get("instructions")
            .is_some_and(|instructions| !instructions.is_string())
    {
        return Err("Codex instructions must be a string when present".to_owned());
    }
    if let Some(tools) = request.get("tools")
        && !tools
            .as_array()
            .is_some_and(|tools| tools.iter().all(Value::is_object))
    {
        return Err("tools must be an array of objects".to_owned());
    }
    if let Some(tools) = request.get("tools").and_then(Value::as_array) {
        for tool in tools.iter().filter(|tool| tool["type"] == "namespace") {
            validate_namespace_tool(tool)?;
        }
    }
    let mut history = settings
        .remove(protocol.history_key())
        .and_then(|value| value.as_array().cloned())
        .ok_or_else(|| format!("{} must be present as an array", protocol.history_key()))?;
    for (index, item) in history.iter_mut().enumerate() {
        validate_item(protocol, item)
            .map_err(|error| format!("{}[{index}]: {error}", protocol.history_key()))?;
        if protocol == CacheProtocol::Anthropic
            && let Some(blocks) = item["content"].as_array_mut()
        {
            for block in blocks {
                // Deliberately nonrecursive: a tool input/schema can have a
                // meaningful property named cache_control, stream, or messages.
                if block.get("cache_control") == Some(&serde_json::json!({"type": "ephemeral"}))
                    && let Some(block) = block.as_object_mut()
                {
                    block.remove("cache_control");
                }
            }
        }
    }
    settings.remove("stream");
    settings.remove("stream_options");
    Ok((settings, history))
}

fn same_settings(
    previous: &Map<String, Value>,
    current: &Map<String, Value>,
) -> Result<(), String> {
    if previous != current {
        return Err(
            "request input settings changed (model, tools, instructions, or other fields)"
                .to_owned(),
        );
    }
    Ok(())
}

fn required_string(value: &Value, key: &str) -> Result<(), String> {
    if !value[key].as_str().is_some_and(|value| !value.is_empty()) {
        return Err(format!("{key} must be a nonempty string"));
    }
    Ok(())
}

fn validate_item(protocol: CacheProtocol, item: &Value) -> Result<(), String> {
    if !item.is_object() {
        return Err("conversation item must be an object".to_owned());
    }
    if protocol == CacheProtocol::Codex {
        match item["type"].as_str() {
            Some("custom_tool_call") => {
                for field in ["call_id", "name"] {
                    required_string(item, field)?;
                }
                if !item["input"].is_string() {
                    return Err("custom_tool_call must contain a string input".to_owned());
                }
                return Ok(());
            }
            Some("custom_tool_call_output") => {
                required_string(item, "call_id")?;
                if !item["output"].is_string() {
                    return Err("custom_tool_call_output must contain a string output".to_owned());
                }
                return Ok(());
            }
            Some("function_call") => {
                for field in ["call_id", "name", "arguments"] {
                    required_string(item, field)?;
                }
                return Ok(());
            }
            Some("function_call_output") => {
                required_string(item, "call_id")?;
                if !item["output"].is_string() {
                    return Err("function_call_output must contain a string output".to_owned());
                }
                return Ok(());
            }
            Some(kind @ ("video_metadata_call" | "video_read_call")) => {
                for field in ["call_id", "video_id"] {
                    required_string(item, field).map_err(|error| format!("{kind}: {error}"))?;
                }
                return client_execution(kind, item);
            }
            Some(kind @ ("video_metadata_call_output" | "video_read_call_output")) => {
                required_string(item, "call_id").map_err(|error| format!("{kind}: {error}"))?;
                if !(item["output"].is_string() || item["output"].is_object()) {
                    return Err(format!("{kind} must contain a string or object output"));
                }
                return client_execution(kind, item);
            }
            Some("additional_tools") => return validate_additional_tools(item),
            Some("compaction") => return required_string(item, "encrypted_content"),
            Some("reasoning") => return validate_reasoning(item),
            Some("message") => {}
            _ => return Err("unsupported or missing Codex input type".to_owned()),
        }
    }
    let role = item["role"]
        .as_str()
        .ok_or("message role must be a string")?;
    if !matches!(role, "system" | "developer" | "user" | "assistant" | "tool") {
        return Err("unsupported message role".to_owned());
    }
    if protocol == CacheProtocol::Anthropic && !matches!(role, "user" | "assistant") {
        return Err("Anthropic messages must use user or assistant roles".to_owned());
    }
    let content = &item["content"];
    if content.is_string()
        || content.as_array().is_some_and(|blocks| {
            blocks
                .iter()
                .all(|block| block.is_object() && block.get("type").is_some_and(Value::is_string))
        })
        || (protocol == CacheProtocol::OpenAi
            && role == "assistant"
            && content.is_null()
            && item["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty() && calls.iter().all(Value::is_object)))
    {
        return Ok(());
    }
    Err("message requires string/block content or assistant tool calls".to_owned())
}

/// A video item is client-executed: the model never reads a video the server holds.
fn client_execution(kind: &str, item: &Value) -> Result<(), String> {
    if item["execution"] == "client" {
        Ok(())
    } else {
        Err(format!("{kind} must have execution client"))
    }
}

/// A top-level namespace tool (the non-Lite Codex shape) names itself and holds a nonempty array of
/// tool objects. The namespace is part of the settings, so any change of it or of a tool inside
/// it changes the cache prefix and is rejected by the settings comparison.
fn validate_namespace_tool(tool: &Value) -> Result<(), String> {
    if !tool["name"].as_str().is_some_and(|name| !name.is_empty()) {
        return Err("namespace tool needs a nonempty name".to_owned());
    }
    if !tool["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty() && tools.iter().all(Value::is_object))
    {
        return Err("namespace tool must contain a nonempty array of tool objects".to_owned());
    }
    Ok(())
}

/// Responses Lite carries its tool definitions as a developer-role input item whose ID
/// is derived from the tools, so the same tools keep the same item across requests.
fn validate_additional_tools(item: &Value) -> Result<(), String> {
    if !item["id"].as_str().is_some_and(|id| id.starts_with("at_")) {
        return Err("additional_tools id must start with at_".to_owned());
    }
    if item["role"] != "developer" {
        return Err("additional_tools must use the developer role".to_owned());
    }
    if !item["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty() && tools.iter().all(Value::is_object))
    {
        return Err("additional_tools must contain a nonempty array of tool objects".to_owned());
    }
    Ok(())
}

/// A replayed Responses reasoning item must be the complete confirmed output item:
/// unknown fields pass through, but an unconfirmed status, missing or empty
/// ciphertext, or evorch's internal replay origin must never reach the wire.
fn validate_reasoning(item: &Value) -> Result<(), String> {
    for field in ["id", "encrypted_content"] {
        required_string(item, field)?;
    }
    let summary_ok = item["summary"].as_array().is_some_and(|parts| {
        parts
            .iter()
            .all(|part| part["type"] == "summary_text" && part["text"].is_string())
    });
    if !summary_ok {
        return Err("reasoning summary must be an array of summary_text parts".to_owned());
    }
    if item
        .get("status")
        .is_some_and(|status| *status != "completed")
    {
        return Err("only completed reasoning items may be replayed".to_owned());
    }
    if item
        .get("content")
        .is_some_and(|content| !content.is_array())
    {
        return Err("reasoning content must be an array".to_owned());
    }
    if item.get("origin").is_some() {
        return Err("reasoning replay origin is internal and must not be sent".to_owned());
    }
    Ok(())
}

fn message_texts(item: &Value) -> Vec<&str> {
    match &item["content"] {
        Value::String(text) => vec![text],
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| {
                matches!(
                    block["type"].as_str(),
                    Some("text" | "input_text" | "output_text")
                )
            })
            .filter_map(|block| block["text"].as_str())
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PROTOCOLS: [CacheProtocol; 3] = [
        CacheProtocol::OpenAi,
        CacheProtocol::Codex,
        CacheProtocol::Anthropic,
    ];

    fn message(protocol: CacheProtocol, role: &str, text: &str) -> Value {
        match protocol {
            CacheProtocol::OpenAi => json!({"role": role, "content": text}),
            CacheProtocol::Codex => json!({"type": "message", "role": role,
                "content": [{"type": "input_text", "text": text}]}),
            CacheProtocol::Anthropic => json!({"role": role,
                "content": [{"type": "text", "text": text}]}),
        }
    }

    fn fixture(protocol: CacheProtocol) -> Value {
        let mut request = json!({"model": "test-model", "stream": false,
            "tools": [{"name": "a", "schema": {"required": ["first", "second"],
                "properties": {"cache_control": {"const": "keep"}}}}, {"name": "b"}],
            "temperature": 0, "reasoning_effort": "medium", "prompt_cache_key": "run-1"});
        request[protocol.history_key()] = json!([
            message(protocol, "user", "first request"),
            message(protocol, "assistant", "old result"),
        ]);
        match protocol {
            CacheProtocol::OpenAi => request["messages"]
                .as_array_mut()
                .unwrap()
                .insert(0, message(protocol, "system", "fixed instructions")),
            CacheProtocol::Codex => request["instructions"] = json!("fixed instructions"),
            CacheProtocol::Anthropic => {
                request["system"] = json!([
                    {"type": "text", "text": "fixed instructions", "cache_control": {"type": "ephemeral"}}
                ])
            }
        }
        request
    }

    fn appended(protocol: CacheProtocol, previous: &Value) -> Value {
        let mut current = previous.clone();
        current[protocol.history_key()]
            .as_array_mut()
            .unwrap()
            .push(message(protocol, "user", "continue"));
        current
    }

    fn compacted(protocol: CacheProtocol, previous: &Value) -> Value {
        let mut current = previous.clone();
        let history = current[protocol.history_key()].as_array_mut().unwrap();
        history.retain(|item| matches!(item["role"].as_str(), Some("system" | "developer")));
        history.push(message(
            protocol,
            "user",
            "[COMPACTION CHECKPOINT ckpt-1]\nsummary",
        ));
        current
    }

    #[test]
    fn append_and_retry_preserve_the_entire_prefix() {
        for protocol in PROTOCOLS {
            let previous = fixture(protocol);
            let mut current = appended(protocol, &previous);
            current["stream"] = json!(true);
            current["stream_options"] = json!({"include_usage": true});
            assert_append_only(protocol, &previous, &current).unwrap();
            assert_append_only(protocol, &previous, &previous).unwrap();
        }
    }

    #[test]
    fn input_settings_mutations_are_rejected_even_during_compaction() {
        for protocol in PROTOCOLS {
            let previous = fixture(protocol);
            for (key, replacement) in [
                ("model", json!("different-model")),
                ("prompt_cache_key", json!("run-2")),
                ("reasoning_effort", json!("high")),
                ("temperature", json!(1)),
                ("unknown_future_setting", json!(true)),
            ] {
                let mut current = appended(protocol, &previous);
                current[key] = replacement.clone();
                assert!(
                    assert_append_only(protocol, &previous, &current).is_err(),
                    "{key}"
                );
                let mut compact = compacted(protocol, &previous);
                compact[key] = replacement;
                assert!(
                    assert_compaction_transition(protocol, &previous, &compact, "ckpt-1").is_err()
                );
            }
            let mut current = appended(protocol, &previous);
            current["tools"].as_array_mut().unwrap().reverse();
            assert!(assert_append_only(protocol, &previous, &current).is_err());
            let mut current = appended(protocol, &previous);
            current["tools"][0]["schema"]["required"]
                .as_array_mut()
                .unwrap()
                .reverse();
            assert!(assert_append_only(protocol, &previous, &current).is_err());
            let mut current = appended(protocol, &previous);
            current["tools"][0]["schema"]["properties"]["cache_control"]["const"] =
                json!("changed");
            assert!(assert_append_only(protocol, &previous, &current).is_err());
        }
    }

    #[test]
    fn old_tool_output_and_unsampled_suffix_changes_are_rejected() {
        for protocol in PROTOCOLS {
            let mut previous = fixture(protocol);
            let long_output = format!("{}original suffix", "x".repeat(100_000));
            let tool_output = match protocol {
                CacheProtocol::OpenAi => {
                    json!({"role": "tool", "tool_call_id": "call-1", "content": long_output})
                }
                CacheProtocol::Codex => {
                    json!({"type": "function_call_output", "call_id": "call-1", "output": long_output})
                }
                CacheProtocol::Anthropic => {
                    json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call-1",
                    "content": [{"type": "text", "text": long_output}]}]})
                }
            };
            previous[protocol.history_key()]
                .as_array_mut()
                .unwrap()
                .push(tool_output);
            for replacement in [
                "[moved to file]".to_owned(),
                format!("{}changed suffix", "x".repeat(100_000)),
            ] {
                let mut current = appended(protocol, &previous);
                let index = previous[protocol.history_key()].as_array().unwrap().len() - 1;
                let item = &mut current[protocol.history_key()][index];
                match protocol {
                    CacheProtocol::OpenAi => item["content"] = json!(replacement),
                    CacheProtocol::Codex => item["output"] = json!(replacement),
                    CacheProtocol::Anthropic => {
                        item["content"][0]["content"][0]["text"] = json!(replacement)
                    }
                }
                assert!(assert_append_only(protocol, &previous, &current).is_err());
            }
        }
    }

    #[test]
    fn anthropic_only_normalizes_direct_message_breakpoint_placement() {
        let protocol = CacheProtocol::Anthropic;
        let mut previous = fixture(protocol);
        previous["messages"][1]["content"] = json!([{"type": "tool_use", "id": "call-1", "name": "test",
            "input": {"cache_control": "argument", "stream": false}, "cache_control": {"type": "ephemeral"}}]);
        let mut current = appended(protocol, &previous);
        current["messages"][1]["content"][0]
            .as_object_mut()
            .unwrap()
            .remove("cache_control");
        current["messages"][2]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
        assert_append_only(protocol, &previous, &current).unwrap();
        let mut changed = current.clone();
        changed["messages"][1]["content"][0]["input"]["cache_control"] = json!("changed");
        assert!(assert_append_only(protocol, &previous, &changed).is_err());
        let mut changed = current.clone();
        changed["messages"][1]["content"][0]["input"]["stream"] = json!(true);
        assert!(assert_append_only(protocol, &previous, &changed).is_err());
        let mut changed = current.clone();
        changed["system"][0]
            .as_object_mut()
            .unwrap()
            .remove("cache_control");
        assert!(assert_append_only(protocol, &previous, &changed).is_err());
        current["messages"][1]["content"][0]["cache_control"] =
            json!({"type": "ephemeral", "ttl": "1h"});
        assert!(assert_append_only(protocol, &previous, &current).is_err());
    }

    #[test]
    fn malformed_or_missing_requests_cannot_pass_as_an_empty_prefix() {
        for protocol in PROTOCOLS {
            let valid = fixture(protocol);
            let mut missing = valid.clone();
            missing
                .as_object_mut()
                .unwrap()
                .remove(protocol.history_key());
            let mut wrong_type = valid.clone();
            wrong_type[protocol.history_key()] = json!({});
            let mut bad_item = valid.clone();
            bad_item[protocol.history_key()] = json!([{}]);
            let mut missing_model = valid.clone();
            missing_model.as_object_mut().unwrap().remove("model");
            for invalid in [
                Value::Null,
                json!([]),
                missing,
                wrong_type,
                bad_item,
                missing_model,
            ] {
                assert!(assert_append_only(protocol, &invalid, &valid).is_err());
                assert!(assert_append_only(protocol, &valid, &invalid).is_err());
                assert!(
                    assert_compaction_transition(protocol, &invalid, &valid, "ckpt-1").is_err()
                );
            }
        }
    }

    #[test]
    fn compaction_is_a_single_boundary_followed_by_a_new_append_only_baseline() {
        for protocol in PROTOCOLS {
            let previous = fixture(protocol);
            let current = compacted(protocol, &previous);
            assert!(assert_append_only(protocol, &previous, &current).is_err());
            assert_compaction_transition(protocol, &previous, &current, "ckpt-1").unwrap();
            let appended = appended(protocol, &current);
            assert_append_only(protocol, &current, &appended).unwrap();
            assert!(assert_compaction_transition(protocol, &current, &appended, "ckpt-1").is_err());
            assert!(
                assert_compaction_transition(protocol, &previous, &current, "wrong-id").is_err()
            );
            let mut duplicate = current.clone();
            duplicate[protocol.history_key()]
                .as_array_mut()
                .unwrap()
                .push(message(
                    protocol,
                    "user",
                    "[COMPACTION CHECKPOINT ckpt-1]\nother summary",
                ));
            assert!(
                assert_compaction_transition(protocol, &previous, &duplicate, "ckpt-1").is_err()
            );
            for (role, text) in [
                ("assistant", "[COMPACTION CHECKPOINT ckpt-1]\nsummary"),
                ("user", "[COMPACTION CHECKPOINT ckpt-1]\n"),
            ] {
                let mut invalid = current.clone();
                *invalid[protocol.history_key()]
                    .as_array_mut()
                    .unwrap()
                    .last_mut()
                    .unwrap() = message(protocol, role, text);
                assert!(
                    assert_compaction_transition(protocol, &previous, &invalid, "ckpt-1").is_err()
                );
            }
        }
    }

    #[test]
    fn ordinary_append_cannot_change_instructions() {
        for protocol in PROTOCOLS {
            let previous = fixture(protocol);
            let mut current = appended(protocol, &previous);
            match protocol {
                CacheProtocol::OpenAi => {
                    current["messages"][0]["content"] = json!("changed system")
                }
                CacheProtocol::Codex => current["instructions"] = json!("changed instructions"),
                CacheProtocol::Anthropic => current["system"][0]["text"] = json!("changed system"),
            }
            assert!(assert_append_only(protocol, &previous, &current).is_err());
        }
    }

    #[test]
    fn compaction_cannot_change_system_or_developer_instructions() {
        for protocol in PROTOCOLS {
            let mut previous = fixture(protocol);
            if protocol == CacheProtocol::OpenAi {
                previous["messages"]
                    .as_array_mut()
                    .unwrap()
                    .insert(1, message(protocol, "developer", "fixed developer"));
            }
            let mut current = compacted(protocol, &previous);
            match protocol {
                CacheProtocol::OpenAi => {
                    current["messages"][0]["content"] = json!("changed system")
                }
                CacheProtocol::Codex => current["instructions"] = json!("changed instructions"),
                CacheProtocol::Anthropic => current["system"][0]["text"] = json!("changed system"),
            }
            assert!(assert_compaction_transition(protocol, &previous, &current, "ckpt-1").is_err());
            if protocol == CacheProtocol::OpenAi {
                let mut current = compacted(protocol, &previous);
                current["messages"][1]["content"] = json!("changed developer");
                assert!(
                    assert_compaction_transition(protocol, &previous, &current, "ckpt-1").is_err()
                );
            }
        }
    }
}

#[cfg(test)]
mod official_compaction_tests {
    use super::*;
    use serde_json::json;

    fn request(input: Value) -> Value {
        json!({"model":"codex", "instructions":"fixed", "tools":[], "input":input})
    }
    fn blob(value: &str) -> Value {
        json!({"type":"compaction", "encrypted_content":value})
    }

    #[test]
    fn new_blob_is_a_boundary_and_then_append_only() {
        let previous = request(json!([blob("old")]));
        let current = request(json!([blob("new")]));
        assert_compaction_transition(CacheProtocol::Codex, &previous, &current, "ckpt-2").unwrap();
        let next =
            request(json!([blob("new"), {"type":"message", "role":"user", "content":"next"}]));
        assert_append_only(CacheProtocol::Codex, &current, &next).unwrap();
        assert!(assert_append_only(CacheProtocol::Codex, &previous, &current).is_err());
    }

    #[test]
    fn rejects_empty_reused_multiple_blobs_and_changed_settings() {
        let previous = request(json!([blob("old")]));
        for input in [
            json!([blob("")]),
            json!([blob("old")]),
            json!([blob("new"), blob("new")]),
            json!([blob("one"), blob("two")]),
        ] {
            assert!(
                assert_compaction_transition(
                    CacheProtocol::Codex,
                    &previous,
                    &request(input),
                    "ckpt-2"
                )
                .is_err()
            );
        }
        for key in ["instructions", "model", "tools"] {
            let mut current = request(json!([blob("new")]));
            current[key] = json!("changed");
            assert!(
                assert_compaction_transition(CacheProtocol::Codex, &previous, &current, "ckpt-2")
                    .is_err()
            );
        }
    }
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;
    use serde_json::json;

    fn request(input: Value) -> Value {
        json!({"model": "codex", "instructions": "fixed", "tools": [],
            "include": ["reasoning.encrypted_content"], "input": input})
    }
    fn user(text: &str) -> Value {
        json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": text}]})
    }
    fn reasoning(id: &str, ciphertext: &str) -> Value {
        json!({"type": "reasoning", "id": id,
            "summary": [{"type": "summary_text", "text": "plan"}],
            "encrypted_content": ciphertext})
    }
    fn round(id: &str) -> [Value; 2] {
        [
            json!({"type": "function_call", "call_id": id, "name": "read", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": id, "output": "result"}),
        ]
    }
    /// `user, R1, C1, C1 output`, then the second turn appending `R2, answer, user`.
    fn turns() -> (Value, Value) {
        let [call, output] = round("call-1");
        let first = vec![user("go"), reasoning("rs_1", "R1"), call, output];
        let mut second = first.clone();
        second.extend([
            reasoning("rs_2", "R2"),
            json!({"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "done"}]}),
            user("next"),
        ]);
        (request(Value::Array(first)), request(Value::Array(second)))
    }

    // Given: Responses requests that replay reasoning items before and after a tool round
    // When: the next request appends R2 and later turns
    // Then: the replayed items are an ordinary part of the append-only prefix
    #[test]
    fn replayed_reasoning_is_part_of_the_append_only_prefix() {
        let (first, second) = turns();
        assert_append_only(CacheProtocol::Codex, &request(json!([user("go")])), &first).unwrap();
        assert_append_only(CacheProtocol::Codex, &first, &second).unwrap();
        assert_append_only(CacheProtocol::Codex, &second, &second).unwrap();
    }

    // Given: a replayed reasoning item already sent in the previous request
    // When: its ciphertext, id, summary or status changes, it moves, or it is dropped
    // Then: the prefix contract fails at that item; reasoning has no reset exception
    #[test]
    fn rewriting_moving_or_dropping_replayed_reasoning_breaks_the_prefix() {
        let (first, second) = turns();
        let changed = |mutate: &dyn Fn(&mut Vec<Value>)| {
            let mut current = second.clone();
            mutate(current["input"].as_array_mut().unwrap());
            assert_append_only(CacheProtocol::Codex, &first, &current)
        };
        let at = |index: usize| Err(format!("previous conversation item {index} changed"));
        assert_eq!(
            changed(&|input| input[1]["encrypted_content"] = json!("R1-reencoded")),
            at(1)
        );
        assert_eq!(changed(&|input| input[1]["id"] = json!("rs_other")), at(1));
        assert_eq!(changed(&|input| input[1]["summary"] = json!([])), at(1));
        assert_eq!(
            changed(&|input| input[1]["status"] = json!("completed")),
            at(1)
        );
        assert_eq!(changed(&|input| input.swap(1, 2)), at(1));
        assert_eq!(
            changed(&|input| {
                input.remove(1);
            }),
            at(1)
        );
        let mut truncated = first.clone();
        truncated["input"].as_array_mut().unwrap().remove(1);
        assert_eq!(
            assert_append_only(CacheProtocol::Codex, &first, &truncated),
            Err("conversation history shrank without a compaction boundary".to_owned())
        );
    }

    // Given: Responses input items typed `reasoning`
    // When: their shape is validated
    // Then: only a complete replayable item (unknown fields kept) passes; partial,
    // unconfirmed, wrapper-shaped or non-Responses uses are rejected
    #[test]
    fn only_complete_replayable_reasoning_items_are_valid_responses_input() {
        let valid = [
            reasoning("rs_1", "R1"),
            json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "R1"}),
            json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "R1",
                "status": "completed", "content": [{"type": "reasoning_text", "text": "t"}],
                "future_field": {"kept": true}}),
        ];
        for item in valid {
            validate_item(CacheProtocol::Codex, &item)
                .unwrap_or_else(|error| panic!("{item}: {error}"));
        }
        let mut invalid = Vec::new();
        for (key, value) in [
            ("id", json!("")),
            ("id", json!(7)),
            ("encrypted_content", json!("")),
            ("encrypted_content", json!(null)),
            ("encrypted_content", json!({"ciphertext": "R1"})),
            ("summary", json!("plan")),
            ("summary", json!([{"type": "summary_text"}])),
            ("summary", json!([{"type": "output_text", "text": "plan"}])),
            ("status", json!("in_progress")),
            ("status", json!("incomplete")),
            ("content", json!("t")),
            ("origin", json!({"dialect": "codex"})),
        ] {
            let mut item = reasoning("rs_1", "R1");
            item[key] = value;
            invalid.push(item);
        }
        for key in ["id", "summary", "encrypted_content"] {
            let mut item = reasoning("rs_1", "R1");
            item.as_object_mut().unwrap().remove(key);
            invalid.push(item);
        }
        invalid.push(
            json!({"type": "responses_reasoning", "item": reasoning("rs_1", "R1"),
            "origin": {"dialect": "codex"}}),
        );
        for item in &invalid {
            assert!(
                validate_item(CacheProtocol::Codex, item).is_err(),
                "accepted {item}"
            );
        }
        for protocol in [CacheProtocol::OpenAi, CacheProtocol::Anthropic] {
            assert!(validate_item(protocol, &reasoning("rs_1", "R1")).is_err());
        }
        assert!(validate_item(CacheProtocol::Codex, &json!({"type": "unknown_item"})).is_err());
    }

    // Given: an ordinary turn after a request that asked for encrypted reasoning
    // When: the next request drops or changes `include`
    // Then: the wire contract rejects it (the mock cache also counts include as a setting)
    #[test]
    fn include_must_stay_fixed_between_ordinary_turns() {
        let (first, second) = turns();
        for include in [json!([]), json!(null), json!(["other"])] {
            let mut current = second.clone();
            current["include"] = include;
            assert!(assert_append_only(CacheProtocol::Codex, &first, &current).is_err());
        }
    }

    // Given: an official compaction whose new history keeps only a new reasoning item
    // When: the boundary request and the next ordinary request are checked
    // Then: the single new blob permits the replacement and the new prefix is append-only
    #[test]
    fn official_compaction_boundary_may_carry_new_reasoning_then_append_only() {
        let (_, previous) = turns();
        let blob = json!({"type": "compaction", "encrypted_content": "blob"});
        let current = request(json!([blob, reasoning("rs_3", "R3")]));
        assert_compaction_transition(CacheProtocol::Codex, &previous, &current, "ckpt-1").unwrap();
        let mut next = current.clone();
        next["input"].as_array_mut().unwrap().push(user("after"));
        assert_append_only(CacheProtocol::Codex, &current, &next).unwrap();
    }
}

#[cfg(test)]
mod codex_developer_tests {
    use super::*;
    use serde_json::json;

    fn item(role: &str, text: &str) -> Value {
        json!({"type": "message", "role": role,
            "content": [{"type": "input_text", "text": text}]})
    }
    fn developer(text: &str) -> Value {
        let mut item = item("developer", text);
        item["id"] = json!("msg_fixed");
        item
    }
    /// Codex CLI 0.166.0 shape: no top-level `instructions`, developer at input[0].
    fn request(input: Vec<Value>) -> Value {
        json!({"model": "codex", "tools": [], "input": input})
    }

    #[test]
    fn developer_request_without_instructions_is_append_only() {
        let previous = request(vec![developer("rules"), item("user", "one")]);
        let current = request(vec![
            developer("rules"),
            item("user", "one"),
            item("assistant", "two"),
        ]);
        assert_append_only(CacheProtocol::Codex, &previous, &current).unwrap();
        assert_append_only(CacheProtocol::Codex, &previous, &previous).unwrap();
    }

    #[test]
    fn changed_developer_text_or_id_is_rejected() {
        let previous = request(vec![developer("rules"), item("user", "one")]);
        let mut changed_text = previous.clone();
        changed_text["input"][0] = developer("other rules");
        let mut changed_id = previous.clone();
        changed_id["input"][0]["id"] = json!("msg_other");
        for current in [changed_text, changed_id] {
            assert!(assert_append_only(CacheProtocol::Codex, &previous, &current).is_err());
        }
    }

    #[test]
    fn non_string_instructions_are_rejected() {
        let mut bad = request(vec![developer("rules")]);
        bad["instructions"] = json!(null);
        assert!(assert_append_only(CacheProtocol::Codex, &bad, &bad).is_err());
    }

    #[test]
    fn compaction_keeps_the_developer_message_unchanged() {
        let previous = request(vec![developer("rules"), item("user", "one")]);
        let checkpoint = item("user", "[COMPACTION CHECKPOINT ckpt-1]\nsummary");
        let ok = request(vec![developer("rules"), checkpoint.clone()]);
        assert_compaction_transition(CacheProtocol::Codex, &previous, &ok, "ckpt-1").unwrap();
        let changed = request(vec![developer("other rules"), checkpoint.clone()]);
        assert!(
            assert_compaction_transition(CacheProtocol::Codex, &previous, &changed, "ckpt-1")
                .is_err()
        );
        let dropped = request(vec![checkpoint]);
        assert!(
            assert_compaction_transition(CacheProtocol::Codex, &previous, &dropped, "ckpt-1")
                .is_err()
        );
    }

    // Given: a boundary request rebuilt with another model, tools and developer message
    // When: only its checkpoint is checked
    // Then: one new checkpoint with a summary passes; a missing, duplicated, reused or empty
    //       one, or one of another boundary, does not
    #[test]
    fn a_new_checkpoint_is_required_whatever_else_the_request_changes() {
        let checkpoint = item("user", "[COMPACTION CHECKPOINT ckpt-1]\nsummary");
        let previous = request(vec![developer("rules"), item("user", "one")]);
        let mut rebuilt = request(vec![developer("other rules"), checkpoint.clone()]);
        rebuilt["model"] = json!("other");
        rebuilt["tools"] = json!([{"type": "function", "name": "read"}]);
        assert_new_checkpoint(CacheProtocol::Codex, &previous, &rebuilt, "ckpt-1").unwrap();
        let rejected = [
            request(vec![developer("other rules"), item("user", "one")]),
            request(vec![
                developer("other rules"),
                checkpoint.clone(),
                checkpoint.clone(),
            ]),
            request(vec![
                developer("other rules"),
                item("user", "[COMPACTION CHECKPOINT ckpt-1]\n "),
            ]),
        ];
        for current in &rejected {
            assert!(
                assert_new_checkpoint(CacheProtocol::Codex, &previous, current, "ckpt-1").is_err()
            );
        }
        let already_sent = request(vec![developer("rules"), checkpoint]);
        assert!(
            assert_new_checkpoint(CacheProtocol::Codex, &already_sent, &rebuilt, "ckpt-1").is_err()
        );
        assert!(
            assert_new_checkpoint(CacheProtocol::Codex, &previous, &rebuilt, "ckpt-2").is_err()
        );
    }
}

#[cfg(test)]
mod additional_tools_tests {
    use super::*;
    use serde_json::json;

    fn lite_request(tools_item: Value, extra: &[Value]) -> Value {
        let mut input = vec![
            tools_item,
            json!({"type": "message", "role": "developer",
                "content": [{"type": "input_text", "text": "fixed"}]}),
        ];
        input.extend_from_slice(extra);
        json!({"model": "lite", "parallel_tool_calls": false, "input": input})
    }
    fn tools_item(id: &str) -> Value {
        json!({"type": "additional_tools", "id": id, "role": "developer",
            "tools": [{"type": "namespace", "name": "functions", "description": "", "tools": []}]})
    }
    fn user(text: &str) -> Value {
        json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": text}]})
    }

    // Given: a Responses Lite request that carries its tools as an additional_tools item
    // When: later requests append history
    // Then: the item is an ordinary part of the append-only prefix
    #[test]
    fn lite_tools_item_is_part_of_the_append_only_prefix() {
        let first = lite_request(tools_item("at_1"), &[user("go")]);
        let second = lite_request(tools_item("at_1"), &[user("go"), user("next")]);
        assert_append_only(CacheProtocol::Codex, &first, &second).unwrap();
    }

    // Given: a non-Lite request whose tools sit in a top-level `functions` namespace
    // When: later requests append history, change a tool inside it, reorder its tools, or break it
    // Then: appended history is accepted; every tool change and every malformed namespace is rejected
    #[test]
    fn namespace_tools_are_part_of_the_settings_prefix() {
        let namespace = |tools: Value| json!([{"type": "namespace", "name": "functions", "description": "", "tools": tools}]);
        let tool = |name: &str, description: &str| json!({"type": "function", "name": name, "description": description, "parameters": {}});
        let request = |tools: Value, history: &[Value]| json!({"model": "codex", "tools": tools, "input": history});
        let base = namespace(json!([tool("a", "x"), tool("b", "y")]));
        let first = request(base.clone(), &[user("go")]);
        let second = request(base.clone(), &[user("go"), user("next")]);
        assert_append_only(CacheProtocol::Codex, &first, &second).unwrap();
        for changed in [
            namespace(json!([tool("a", "x"), tool("b", "changed")])),
            namespace(json!([tool("b", "y"), tool("a", "x")])),
            namespace(json!([tool("a", "x")])),
            json!([tool("a", "x"), tool("b", "y")]),
        ] {
            let current = request(changed, &[user("go"), user("next")]);
            assert!(assert_append_only(CacheProtocol::Codex, &first, &current).is_err());
        }
        for bad in [
            json!([{"type": "namespace", "tools": [tool("a", "x")]}]),
            json!([{"type": "namespace", "name": "functions", "tools": []}]),
            json!([{"type": "namespace", "name": "functions", "tools": ["a"]}]),
        ] {
            let broken = request(bad, &[user("go")]);
            assert!(assert_append_only(CacheProtocol::Codex, &broken, &broken).is_err());
        }
    }

    // Given: a Lite request whose tools item changes id, or is malformed
    // When: it is checked against the previous request or on its own
    // Then: both are rejected
    #[test]
    fn changed_or_malformed_lite_tools_item_is_rejected() {
        let first = lite_request(tools_item("at_1"), &[user("go")]);
        let changed = lite_request(tools_item("at_2"), &[user("go")]);
        assert!(assert_append_only(CacheProtocol::Codex, &first, &changed).is_err());
        for bad in [
            json!({"type": "additional_tools", "id": "x_1", "role": "developer", "tools": [{}]}),
            json!({"type": "additional_tools", "id": "at_1", "role": "user", "tools": [{}]}),
            json!({"type": "additional_tools", "id": "at_1", "role": "developer", "tools": []}),
        ] {
            let request = lite_request(bad, &[user("go")]);
            assert!(assert_append_only(CacheProtocol::Codex, &request, &request).is_err());
        }
    }
}
