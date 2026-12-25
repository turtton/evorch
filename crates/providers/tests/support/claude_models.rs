//! Anthropic Models API (`/v1/models`) fixtures that describe what each model supports, and the
//! helpers that count what a test server was asked.

use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// A model entry that supports `efforts` and the thinking `types` (`adaptive`, `enabled`,
/// `disabled`). Anything not named is described as unsupported.
pub fn model(id: &str, efforts: &[&str], types: &[&str]) -> Value {
    let mut effort = json!({"supported": !efforts.is_empty()});
    for level in ["low", "medium", "high", "xhigh", "max"] {
        effort[level] = json!({"supported": efforts.contains(&level)});
    }
    let mut thinking = serde_json::Map::new();
    for kind in ["adaptive", "enabled", "disabled"] {
        thinking.insert(kind.into(), json!({"supported": types.contains(&kind)}));
    }
    json!({
        "id": id,
        "display_name": id,
        "capabilities": {
            "effort": effort,
            "thinking": {"supported": !types.is_empty(), "types": thinking},
        },
    })
}

/// Sonnet/Opus 4.6: adaptive thinking, thinking can be disabled, no `xhigh`.
pub fn adaptive(id: &str) -> Value {
    model(
        id,
        &["low", "medium", "high", "max"],
        &["adaptive", "disabled"],
    )
}

/// Opus 4.7 and later: adaptive thinking with `xhigh`, thinking can be disabled.
pub fn adaptive_xhigh(id: &str) -> Value {
    model(
        id,
        &["low", "medium", "high", "xhigh", "max"],
        &["adaptive", "disabled"],
    )
}

/// A model that always thinks: adaptive thinking that cannot be disabled.
pub fn always_thinking(id: &str) -> Value {
    model(
        id,
        &["low", "medium", "high", "xhigh", "max"],
        &["adaptive"],
    )
}

/// Opus 4.5: manual thinking budgets with native effort.
pub fn manual_effort(id: &str) -> Value {
    model(id, &["low", "medium", "high"], &["enabled", "disabled"])
}

/// Sonnet 4.5: manual thinking budgets, no native effort.
pub fn manual(id: &str) -> Value {
    model(id, &[], &["enabled", "disabled"])
}

/// The Models API answer listing `models`.
pub fn listing(models: &[Value]) -> Value {
    json!({"data": models, "has_more": false})
}

/// Answers every `GET` (the Models API) with `models`.
pub async fn mount_models(server: &MockServer, models: &[Value]) {
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(listing(models)))
        .mount(server)
        .await;
}

/// The requests the server received with the given HTTP method.
pub async fn received(server: &MockServer, http_method: &str) -> Vec<Request> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|request| request.method.as_str() == http_method)
        .collect()
}

/// The JSON bodies of the inference requests (the `POST`s).
pub async fn posted(server: &MockServer) -> Vec<Value> {
    received(server, "POST")
        .await
        .iter()
        .map(|request| serde_json::from_slice(&request.body).expect("a JSON body"))
        .collect()
}
