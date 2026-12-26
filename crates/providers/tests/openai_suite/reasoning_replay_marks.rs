//! The Chat Completions client marks the reasoning it generates with the generating model and the
//! decision in force then; the marker alone decides what later requests send.

use std::collections::BTreeMap;
use std::time::Duration;

use config::ReasoningReplay as Decision;
use futures_util::StreamExt;
use providers::provider::openai_compatible::OpenAiCompatibleClient;
use providers::{
    ChatRequest, ChatResponse, ContentBlock, Message, ProviderAuth, ProviderClient, ReplayMarker,
    Role, StreamEvent,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SSE: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think \"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hard\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"content\":\"answer\",\"tool_calls\":[",
    "{\"index\":0,\"id\":\"call1\",\"function\":{\"name\":\"read\",\"arguments\":\"{}\"}},",
    "{\"index\":1,\"id\":\"call2\",\"function\":{\"name\":\"read\",\"arguments\":\"{}\"}}",
    "]},\"finish_reason\":\"tool_calls\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":5}}\n\n",
    "data: [DONE]\n\n"
);

fn json_body() -> Value {
    json!({
        "choices": [{"message": {
            "role": "assistant",
            "content": "answer",
            "reasoning_content": "think hard",
            "tool_calls": [
                {"id": "call1", "type": "function", "function": {"name": "read", "arguments": "{}"}},
                {"id": "call2", "type": "function", "function": {"name": "read", "arguments": "{}"}}
            ]
        }, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 12, "completion_tokens": 5}
    })
}

fn request(model: &str, messages: Vec<Message>) -> ChatRequest {
    serde_json::from_value(json!({"model": model, "messages": messages})).unwrap()
}

fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

fn marker(model: &str, decision: Decision) -> ReplayMarker {
    ReplayMarker {
        model: model.into(),
        decision,
    }
}

fn client(server: &MockServer, overrides: &[(&str, Decision)]) -> OpenAiCompatibleClient {
    OpenAiCompatibleClient::new(server.uri(), "test", Duration::from_secs(5), None)
        .unwrap()
        .with_reasoning_replay(
            overrides
                .iter()
                .map(|(model, decision)| ((*model).to_owned(), *decision))
                .collect::<BTreeMap<_, _>>(),
        )
}

async fn complete(
    client: &OpenAiCompatibleClient,
    request: &ChatRequest,
    streaming: bool,
) -> ChatResponse {
    let auth = ProviderAuth::new("test");
    if !streaming {
        return client.send(&auth, request).await.unwrap();
    }
    let mut events = client.stream(&auth, request).await.unwrap();
    let mut completed = None;
    while let Some(event) = events.next().await {
        if let StreamEvent::Completed { response } = event.unwrap() {
            completed = Some(response);
        }
    }
    completed.expect("stream completes")
}

async fn serve(server: &MockServer) {
    for streaming in [false, true] {
        let template = if streaming {
            ResponseTemplate::new(200).set_body_raw(SSE, "text/event-stream")
        } else {
            ResponseTemplate::new(200).set_body_json(json_body())
        };
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(wiremock::matchers::body_partial_json(
                json!({"stream": streaming}),
            ))
            .respond_with(template)
            .mount(server)
            .await;
    }
}

fn reasoning_blocks(response: &ChatResponse) -> Vec<&ContentBlock> {
    response
        .message
        .content
        .iter()
        .filter(|block| matches!(block, ContentBlock::Reasoning { .. }))
        .collect()
}

// Given: a response from each kind of model / When: streamed and not / Then: the reasoning is marked
// with the request's model and the built-in decision, and the block order and tool calls are kept.
#[tokio::test]
async fn responses_are_marked_with_the_generating_model_and_built_in_decision() {
    let server = MockServer::start().await;
    serve(&server).await;
    let client = client(&server, &[]);
    for (model, decision) in [
        ("deepseek-v4-pro", Decision::Preserve),
        ("kimi-k3", Decision::Preserve),
        ("other-model", Decision::Omit),
    ] {
        for streaming in [false, true] {
            let response = complete(&client, &request(model, vec![user("q")]), streaming).await;
            let expected = ContentBlock::Reasoning {
                text: "think hard".into(),
                replay: Some(marker(model, decision)),
            };
            assert_eq!(
                reasoning_blocks(&response),
                [&expected],
                "{model} streaming={streaming}"
            );
            let kinds: Vec<_> = response
                .message
                .content
                .iter()
                .map(|block| match block {
                    ContentBlock::Reasoning { .. } => "reasoning",
                    ContentBlock::Text { .. } => "text",
                    ContentBlock::ToolUse { id, .. } => id.as_str(),
                    _ => "other",
                })
                .collect();
            assert_eq!(kinds, ["reasoning", "text", "call1", "call2"], "{model}");
        }
    }
}

// Given: per-model overrides / When: the client responds / Then: only the overridden model's mark
// changes, in both directions, and only for that exact model ID.
#[tokio::test]
async fn overrides_change_the_mark_of_the_overridden_model_only() {
    let server = MockServer::start().await;
    serve(&server).await;
    let client = client(
        &server,
        &[
            ("deepseek-v4-pro", Decision::Omit),
            ("other-model", Decision::Preserve),
        ],
    );
    for streaming in [false, true] {
        for (model, decision) in [
            ("deepseek-v4-pro", Decision::Omit),
            ("other-model", Decision::Preserve),
            ("kimi-k3", Decision::Preserve),
            ("deepseek-v4-flash", Decision::Preserve),
        ] {
            let response = complete(&client, &request(model, vec![user("q")]), streaming).await;
            assert_eq!(
                reasoning_blocks(&response),
                [&ContentBlock::Reasoning {
                    text: "think hard".into(),
                    replay: Some(marker(model, decision)),
                }],
                "{model} streaming={streaming}"
            );
        }
    }
}

async fn second_request_body(
    server: &MockServer,
    client: &OpenAiCompatibleClient,
    model: &str,
    first: &ChatResponse,
) -> Value {
    let mut messages = vec![user("q"), first.message.clone()];
    messages.push(user("next"));
    complete(client, &request(model, messages), false).await;
    let requests = server.received_requests().await.unwrap();
    serde_json::from_slice(&requests.last().unwrap().body).unwrap()
}

// Given: reasoning recorded under one decision / When: the setting changes or the history moves to
// another model / Then: the same model keeps the recorded decision and others follow the legacy rule.
#[tokio::test]
async fn recorded_decision_is_what_later_requests_send() {
    let server = MockServer::start().await;
    serve(&server).await;
    let first = complete(
        &client(&server, &[]),
        &request("deepseek-v4-pro", vec![user("q")]),
        true,
    )
    .await;

    // When: the same model is called again with its setting now `omit`
    let relaxed = client(&server, &[("deepseek-v4-pro", Decision::Omit)]);
    let body = second_request_body(&server, &relaxed, "deepseek-v4-pro", &first).await;
    // Then: the already recorded `preserve` still sends its reasoning
    assert_eq!(body["messages"][1]["reasoning_content"], "think hard");
    assert_eq!(body["messages"][1]["tool_calls"][1]["id"], "call2");

    // When: reasoning is generated while the setting is `omit`
    let omitted = complete(
        &relaxed,
        &request("deepseek-v4-pro", vec![user("q")]),
        false,
    )
    .await;
    let body =
        second_request_body(&server, &client(&server, &[]), "deepseek-v4-pro", &omitted).await;
    // Then: it is not sent even after the setting is removed
    assert!(body["messages"][1].get("reasoning_content").is_none());

    // When: the DeepSeek-generated history goes to a non-legacy model, and to a Kimi model
    let other = second_request_body(&server, &client(&server, &[]), "other-model", &first).await;
    let kimi = second_request_body(&server, &client(&server, &[]), "kimi-k3", &omitted).await;
    // Then: the non-legacy one gets none; Kimi gets foreign reasoning whatever its decision was
    assert!(other["messages"][1].get("reasoning_content").is_none());
    assert_eq!(kimi["messages"][1]["reasoning_content"], "think hard");
}
