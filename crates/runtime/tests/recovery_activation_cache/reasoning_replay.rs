//! A planned handoff keeps the reasoning a Chat Completions model generated, with the decision
//! recorded when it was generated, in the history the successor sends: the sent messages stay
//! byte-identical, and the cache affinity and the following prefix are reused.
use super::*;

const THOUGHT: &str = "HANDOFF_R1";

/// Every profile of the fixture serves `model` with the decision `preserve` for its own reasoning.
pub(super) fn record_decisions(current: &mut Config, model: &str) {
    for profile in current.providers.values_mut() {
        match profile.models.iter_mut().find(|entry| entry.id == model) {
            Some(entry) => entry.reasoning_replay = Some(config::ReasoningReplay::Preserve),
            None => {
                let mut entry = config::types::provider::ModelEntryConfig::enabled(model);
                entry.reasoning_replay = Some(config::ReasoningReplay::Preserve);
                profile.models.push(entry);
            }
        }
    }
}

fn thoughts(request: &Value) -> Vec<Option<&str>> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "assistant")
        .map(|message| message["reasoning_content"].as_str())
        .collect()
}

/// The intent holds the reasoning with its marker, and the last request before the handoff sent it.
pub(super) fn assert_recorded(intent: &[providers::Message], sent: &Value, model: &str) {
    let blocks: Vec<Value> = intent
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, providers::ContentBlock::Reasoning { .. }))
        .map(|block| serde_json::to_value(block).unwrap())
        .collect();
    assert_eq!(
        blocks,
        [json!({
            "type": "reasoning",
            "text": THOUGHT,
            "replay": {"model": model, "decision": "preserve"},
        })]
    );
    assert_eq!(thoughts(sent), [Some(THOUGHT)]);
}

/// The first request after the handoff sends the same reasoning, and nothing else is sent for it.
pub(super) fn assert_sent_unchanged(before: &Value, after: &Value) {
    assert_eq!(thoughts(after), [Some(THOUGHT), None]);
    assert_eq!(before["prompt_cache_key"], after["prompt_cache_key"]);
}

// H1. Given: a Chat Completions run whose first response carries a reasoning, with the setting
// `preserve` for its model, stopped at a verified planned handoff
// When: the successor continues it, with the same tools and with a changed tool schema
// Then: the saved intent holds the reasoning with its `{model, preserve}` marker, the request
// before the handoff and the first one after it send it as `reasoning_content`, the sent
// messages and the affinity are unchanged (the changed schema is the only permitted
// difference), and the following requests reuse the new prefix.
#[tokio::test]
async fn a_planned_handoff_keeps_the_recorded_reasoning_in_the_sent_prefix() {
    for (different_build, changed_tool) in [(false, false), (true, true)] {
        recover_case(
            false,
            true,
            different_build,
            changed_tool,
            Wire::ChatCompletions,
            SchemaCase::ReasoningReplay,
        )
        .await;
    }
}
