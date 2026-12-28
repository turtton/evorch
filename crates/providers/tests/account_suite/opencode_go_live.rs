//! Live check that OpenCode Go accepts DeepSeek's `reasoning_content` on a tool-loop replay.
//! Every test here is `#[ignore]`: it talks to the live API with a real key and costs a few
//! tokens. Never run in CI; run it by hand after the change that records the replay marker:
//!
//! ```text
//! EVORCH_LIVE_OPENCODE_GO_KEY=... \
//!   cargo test -p providers --test account_suite -- --ignored --nocapture --test-threads=1 opencode_go_live::
//! ```
//!
//! At most three requests are sent in one run (one when a first attempt has to be repeated, the
//! third is then skipped). Output is `[PASS]`/`[FAIL]`/`[INFO]` lines only: the key, response
//! bodies and model output are never printed.

use std::time::Duration;

use providers::provider::openai_compatible::OpenAiCompatibleClient;
use providers::{
    ChatRequest, ContentBlock, Message, ProviderAuth, ProviderClient, ProviderError, Role,
    ToolResultContent, ToolSpec,
};
use serde_json::json;

const KEY_ENV: &str = "EVORCH_LIVE_OPENCODE_GO_KEY";
const MODEL: &str = "deepseek-v4.1-flash";
const MAX_REQUESTS: usize = 3;

fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

fn request(messages: Vec<Message>) -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: MODEL.into(),
        messages,
        tools: vec![ToolSpec {
            name: "echo".into(),
            description: "Returns the text it is given.".into(),
            description_overridden: false,
            input_schema: json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
                "additionalProperties": false,
            }),
            codex_nullable_closed_v1: false,
        }],
        temperature: None,
        max_tokens: Some(2048),
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    }
}

fn status(result: &Result<providers::ChatResponse, ProviderError>) -> String {
    match result {
        Ok(_) => "accepted (200)".into(),
        Err(ProviderError::Http { status, .. }) => format!("refused (HTTP {status})"),
        Err(ProviderError::RateLimited { .. }) => "refused (HTTP 429)".into(),
        Err(_) => "failed without an HTTP status".into(),
    }
}

#[tokio::test]
#[ignore = "talks to the live OpenCode Go API; see the module comment"]
async fn deepseek_accepts_its_own_reasoning_content_on_a_tool_loop_replay() {
    let Ok(key) = std::env::var(KEY_ENV) else {
        println!("[FAIL] {KEY_ENV} is not set");
        panic!("{KEY_ENV} is not set");
    };
    let auth = ProviderAuth::new(key);
    let client = OpenAiCompatibleClient::opencode_go(
        config::types::provider::OPENCODE_GO_DEFAULT_BASE_URL,
        Duration::from_secs(120),
        None,
    )
    .unwrap();
    let mut sent = 0usize;

    let first = request(vec![user(
        "Call the echo tool once with the text \"ping\". Do not answer in words.",
    )]);
    let mut response = None;
    for attempt in 1..=2 {
        sent += 1;
        let result = client.send(&auth, &first).await;
        println!("[INFO] request {sent} (generate): {}", status(&result));
        let Ok(candidate) = result else { continue };
        let message = &candidate.message;
        let marked = message.content.iter().any(|block| {
            matches!(block, ContentBlock::Reasoning { replay: Some(marker), .. }
                if marker.model == MODEL && marker.decision == config::ReasoningReplay::Preserve)
        });
        let call = message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
        if marked && call {
            println!(
                "[PASS] the response holds a reasoning marked `{{{MODEL}, preserve}}` and a tool call"
            );
            response = Some(candidate);
            break;
        }
        println!("[INFO] attempt {attempt}: reasoning marked: {marked}, tool call: {call}");
    }
    let Some(response) = response else {
        println!("[FAIL] no response with a marked reasoning and a tool call");
        panic!("no usable first response");
    };

    let call_id = response
        .message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .unwrap();
    let mut history = vec![
        user("Call the echo tool once with the text \"ping\". Do not answer in words."),
        response.message.clone(),
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: call_id,
                content: vec![ToolResultContent::Text {
                    text: "ping".into(),
                }],
                is_error: false,
            }],
        },
    ];

    sent += 1;
    let replay = client.send(&auth, &request(history.clone())).await;
    let accepted = replay.is_ok();
    println!(
        "[{}] request {sent} (replay with reasoning_content): {}",
        if accepted { "PASS" } else { "FAIL" },
        status(&replay)
    );

    if sent < MAX_REQUESTS {
        for message in &mut history {
            message
                .content
                .retain(|block| !matches!(block, ContentBlock::Reasoning { .. }));
        }
        sent += 1;
        let reference = client.send(&auth, &request(history)).await;
        println!(
            "[INFO] request {sent} (same replay without reasoning_content): {}",
            status(&reference)
        );
    }
    assert!(sent <= MAX_REQUESTS);
    assert!(accepted, "the replay with reasoning_content was refused");
}
