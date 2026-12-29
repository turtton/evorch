//! `reasoning_content` replay for Chat Completions through the real runtime, routing and HTTP
//! mock: what a model generated is sent back to that same model ID under the decision recorded
//! when it was generated, other models follow the unchanged legacy rule, and every ordinary
//! boundary keeps the wire prefix. Expectations are written out by hand, never derived from the
//! implementation.
use super::*;
use runtime::{ModelPreference, ModelPreferenceUpdate};

mod fork;
mod restored;
mod rig;
mod same_model;
mod summary;
mod switch;

use rig::{Prov, Rig};

pub(super) const DS: &str = "deepseek-v4-pro";
pub(super) const OTHER: &str = "other-model";
pub(super) const KIMI: &str = "kimi-k3";

/// A response with a thought and `calls` (call id, `read` index) in one assistant message.
pub(super) fn calls(
    model: &str,
    id: &str,
    thought: &str,
    calls: &[(&str, usize)],
) -> ScriptedResponse {
    let arguments = |index: usize| json!({"index": index}).to_string();
    let (first_id, first_index) = calls[0];
    let mut script =
        ScriptedResponse::tool_call(id, model, 0, first_id, "read", [arguments(first_index)])
            .with_chat_reasoning([thought]);
    for (position, (call_id, index)) in calls.iter().enumerate().skip(1) {
        script = script.with_extra_tool_call(position, call_id, "read", &arguments(*index));
    }
    script
}

/// A final text response with a thought.
pub(super) fn answer(model: &str, id: &str, thought: &str, text: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream(id, model, [text]).with_chat_reasoning([thought])
}

/// The `reasoning_content` of every assistant message of a request, in order.
pub(super) fn thoughts(request: &Value) -> Vec<Option<String>> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "assistant")
        .map(|message| message["reasoning_content"].as_str().map(str::to_owned))
        .collect()
}

pub(super) fn some(thoughts: &[&str]) -> Vec<Option<String>> {
    thoughts
        .iter()
        .map(|text| Some((*text).to_owned()))
        .collect()
}

pub(super) fn chat_requests_of(mock: &StreamingMockOpenAi) -> Vec<Value> {
    mock.recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .map(|request| request.body)
        .collect()
}

/// `(input, cache_read)` of every completed agent request, in order.
pub(super) fn completed(events: &[Event]) -> Vec<(u64, u64)> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                purpose: Some(RequestPurpose::Agent),
                ..
            }) => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect()
}

/// Consecutive requests only append, and each reuses the previous request's whole input from the
/// mock's input-derived cache.
pub(super) fn assert_chain(requests: &[Value], completed: &[(u64, u64)]) {
    assert_eq!(requests.len(), completed.len(), "{completed:?}");
    for index in 1..requests.len() {
        assert_append_only(
            CacheProtocol::OpenAi,
            &requests[index - 1],
            &requests[index],
        )
        .unwrap_or_else(|error| panic!("request {index}: {error}"));
        assert!(
            completed[index].1 >= completed[index - 1].0,
            "request {index} did not reuse the previous input: {completed:?}"
        );
    }
}

pub(super) fn preference(profile: &str, model: &str) -> ModelPreference {
    ModelPreference {
        profile: profile.into(),
        model: Some(model.into()),
        reasoning_effort: None,
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

pub(super) fn select(profile: &str, model: &str) -> ModelPreferenceUpdate {
    ModelPreferenceUpdate::explicit(preference(profile, model))
}

pub(super) fn interactive() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}
