use mock_openai::ScriptedResponse;
use serde_json::{Value, json};

fn payloads(body: &str) -> Vec<Value> {
    body.split("\n\n")
        .filter(|frame| !frame.is_empty())
        .filter_map(|frame| {
            let payload = frame
                .strip_prefix("data: ")
                .expect("SSE data prefix")
                .trim_end();
            (payload != "[DONE]").then(|| serde_json::from_str(payload).expect("JSON payload"))
        })
        .collect()
}

// Given: a tool-call script with reasoning and an extra call / When: rendered as Chat SSE
// Then: the reasoning fragments come first, then every call, and the finish reason stays last.
#[test]
fn chat_sse_streams_reasoning_before_calls_and_keeps_the_finish_reason_last() {
    let script = ScriptedResponse::tool_call("c1", "m", 1, "call_b", "read", ["{\"p\":", "1}"])
        .with_chat_reasoning(["think ", "hard"])
        .with_extra_tool_call(0, "call_a", "read", "{\"p\":0}");
    let chunks = payloads(&script.body());
    let deltas: Vec<_> = chunks
        .iter()
        .filter(|chunk| chunk["choices"].as_array().is_some_and(|c| !c.is_empty()))
        .map(|chunk| chunk["choices"][0].clone())
        .collect();
    assert_eq!(
        deltas[0]["delta"],
        json!({"role": "assistant", "reasoning_content": "think "})
    );
    assert_eq!(deltas[1]["delta"], json!({"reasoning_content": "hard"}));
    assert_eq!(deltas[2]["delta"]["tool_calls"][0]["id"], "call_a");
    assert_eq!(deltas[2]["delta"]["tool_calls"][0]["index"], 0);
    assert_eq!(deltas[3]["delta"]["tool_calls"][0]["id"], "call_b");
    assert_eq!(deltas[3]["delta"]["tool_calls"][0]["index"], 1);
    assert!(
        deltas[..deltas.len() - 1]
            .iter()
            .all(|choice| choice["finish_reason"].is_null())
    );
    assert_eq!(deltas.last().unwrap()["finish_reason"], "tool_calls");
}

// Given: the same script / When: rendered as non-streaming JSON / Then: reasoning is one field and
// the calls are ordered by index with their complete arguments.
#[test]
fn chat_json_carries_reasoning_content_and_orders_calls_by_index() {
    let script = ScriptedResponse::tool_call("c1", "m", 1, "call_b", "read", ["{\"p\":1}"])
        .with_chat_reasoning(["think ", "hard"])
        .with_extra_tool_call(0, "call_a", "read", "{\"p\":0}");
    let message = &script.to_non_streaming_json()["choices"][0];
    assert_eq!(message["finish_reason"], "tool_calls");
    assert_eq!(message["message"]["reasoning_content"], "think hard");
    let calls: Vec<_> = message["message"]["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| {
            (
                call["id"].as_str().unwrap(),
                call["function"]["arguments"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(calls, [("call_a", "{\"p\":0}"), ("call_b", "{\"p\":1}")]);
}

// Given: a script without the additions / When: rendered / Then: output has no reasoning field.
#[test]
fn scripts_without_chat_reasoning_render_as_before() {
    let script = ScriptedResponse::text_stream("c1", "m", ["hi"]);
    assert!(!script.body().contains("reasoning"));
    assert!(
        script.to_non_streaming_json()["choices"][0]["message"]
            .get("reasoning_content")
            .is_none()
    );
}

// Given: a script with Chat-only reasoning / When: rendered as Responses / Then: it panics rather
// than silently dropping what the test meant to put on the wire.
#[test]
#[should_panic(expected = "Chat Completions only")]
fn responses_rendering_of_chat_reasoning_panics() {
    let _ = ScriptedResponse::text_stream("c1", "m", ["hi"])
        .with_chat_reasoning(["x"])
        .responses_frames();
}
