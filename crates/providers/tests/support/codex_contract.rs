use std::sync::Arc;

use wiremock::{Match, Request};

use super::codex_support::{MODEL, MemStore, now, record_json};

/// The request carries a fresh `x-client-request-id` UUID and none of the old account/version
/// headers; `session-id` and `thread-id` appear together with one value, or not at all.
pub struct CodexIdMatcher;

impl Match for CodexIdMatcher {
    fn matches(&self, request: &Request) -> bool {
        request
            .headers
            .get("x-client-request-id")
            .is_some_and(|value| {
                let bytes = value.as_bytes();
                bytes.len() == 36
                    && bytes.iter().enumerate().all(|(index, byte)| match index {
                        8 | 13 | 18 | 23 => *byte == b'-',
                        _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
                    })
            })
            && request.headers.get("session-id") == request.headers.get("thread-id")
            && [
                "chatgpt-account-id",
                "version",
                "x-openai-internal-codex-responses-lite",
            ]
            .iter()
            .all(|name| request.headers.get(*name).is_none())
    }
}

#[derive(Debug)]
pub struct CodexBodyMatcher;

impl Match for CodexBodyMatcher {
    fn matches(&self, request: &Request) -> bool {
        let body: serde_json::Value = match serde_json::from_slice(&request.body) {
            Ok(body) => body,
            Err(_) => return false,
        };
        body["model"] == MODEL
            && body["store"] == false
            && body["stream"] == true
            && body.get("max_output_tokens").is_none()
            && body.get("service_tier").is_none()
            && body["tool_choice"] == "auto"
            && body["parallel_tool_calls"] == true
            && body["reasoning"].is_object()
            && body["include"].is_array()
            // Codex CLI 0.166.0 has no top-level `instructions`; a system prompt travels as
            // the developer message at input[0].
            && body.get("instructions").is_none()
            && developer_only_first(&body["input"])
    }
}

/// `input` is an array whose only developer message, if any, is a well-formed first item.
fn developer_only_first(input: &serde_json::Value) -> bool {
    let Some(items) = input.as_array() else {
        return false;
    };
    items.iter().enumerate().all(|(index, item)| {
        item["role"] != "developer"
            || (index == 0
                && item["type"] == "message"
                && item["id"].as_str().is_some_and(|id| id.starts_with("msg_"))
                && item["content"][0]["type"] == "input_text")
    })
}

/// A store holding a signed-in record whose access token is `access-tok-1`.
pub fn seeded_store() -> Arc<MemStore> {
    let store = Arc::new(MemStore::new());
    store.put(&record_json(
        "https://auth.openai.com",
        "access-tok-1",
        "refresh-tok-1",
        now() + 3_600,
    ));
    store
}
