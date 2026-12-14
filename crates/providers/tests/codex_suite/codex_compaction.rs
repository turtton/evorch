#[path = "../support/codex.rs"]
mod codex_support;
#[path = "../support/codex_contract.rs"]
mod contract_support;
#[path = "../support/codex_compaction_timeouts.rs"]
mod timeout_tests;

use codex_support::{client, request};
use contract_support::{CodexBodyMatcher, CodexIdMatcher, seeded_store};
use providers::{Compactor, ContentBlock, ProviderClient, Usage};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SUCCESS: &str = "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\"}}\n\n\
data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"opaque+/=\"}}\n\n\
data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":42,\"output_tokens\":7,\"input_tokens_details\":{\"cached_tokens\":30}}}}\n\n";

#[tokio::test]
async fn compact_uses_responses_auth_and_returns_opaque_state_and_usage() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer access-tok-1"))
        .and(header("originator", "evorch"))
        .and(header("accept", "text/event-stream"))
        .and(CodexBodyMatcher)
        .and(CodexIdMatcher)
        .respond_with(ResponseTemplate::new(200).set_body_raw(SUCCESS, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let client = client(&server, seeded_store());
    let mut request = request();
    request.observation = Some(providers::ObservationContext {
        run_id: "01JZ0RUN000000000000000001".to_owned(),
        ..Default::default()
    });
    let scope = client
        .resolve_responses_scope(&providers::ProviderAuth::new(""), &request)
        .await
        .unwrap()
        .expect("a Codex scope");
    let origin = providers::CompactionOrigin::from_scope(&scope);
    request.messages[0].content.push(ContentBlock::Compaction {
        encrypted_content: "previous".into(),
        origin: Some(origin.clone()),
    });
    let result = client.compactor().unwrap().compact(&request).await.unwrap();
    assert_eq!(result.encrypted_content, "opaque+/=");
    assert_eq!(
        result.origin.as_ref(),
        Some(&origin),
        "the blob is stamped with the endpoint and account that produced it"
    );
    assert_eq!(
        result.usage,
        Usage {
            context_tokens: None,
            input_tokens: 42,
            output_tokens: 7,
            cache_read_tokens: 30,
            cache_write_tokens: 0,
            reasoning_tokens: None,
        }
    );
    let received = codex_support::response_requests(&server).await;
    assert!(!received[0].headers.contains_key("openai-beta"));
    // A compaction of a run keeps the value that run's ordinary turns carry.
    let session =
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b"01JZ0RUN000000000000000001").to_string();
    assert_eq!(received[0].headers["session-id"], session.as_str());
    assert_eq!(received[0].headers["thread-id"], session.as_str());
    let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    let mut expected =
        serde_json::to_value(providers::wire::codex::to_wire_compaction_request(&request)).unwrap();
    expected["prompt_cache_key"] = json!(session);
    assert_eq!(body, expected);
    // Compaction keeps the ordinary request's `include` (Codex CLI 0.166.0).
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(
        body["input"][1],
        json!({"type":"compaction", "encrypted_content":"previous"})
    );
    assert_eq!(body["input"][2], json!({"type":"compaction_trigger"}));
}

#[tokio::test]
async fn compact_rejects_http_errors_missing_blob_and_premature_eof() {
    for (status, body) in [
        (503, "unavailable"),
        (
            200,
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        ),
        (
            200,
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"opaque\"}}\n\n",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_raw(body, "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
        assert!(
            client(&server, seeded_store())
                .compact(&request())
                .await
                .is_err()
        );
    }
}

// Given: a history carrying a compaction blob with no origin, one from another endpoint and one
// from another account, and one produced here
// When: a request is sent or compacted
// Then: the first three are refused as a scope change before any inference HTTP (the blob never
// reaches the wire), and the last is sent byte for byte
#[tokio::test]
async fn a_compaction_blob_replays_only_under_its_own_endpoint_and_account() {
    use providers::{ChatRequest, CompactionOrigin, ProviderAuth, ProviderError, ResponsesAccount};
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SUCCESS, "text/event-stream"))
        .mount(&server)
        .await;
    let client = client(&server, seeded_store());
    let auth = ProviderAuth::new("");
    let base = request();
    let scope = client
        .resolve_responses_scope(&auth, &base)
        .await
        .unwrap()
        .expect("a Codex scope");
    let own = CompactionOrigin::from_scope(&scope);
    let mut other_endpoint = own.clone();
    other_endpoint.endpoint_fingerprint.push('x');
    let mut other_account = own.clone();
    other_account.account = ResponsesAccount::Codex {
        identity: "siwc:someone-else".into(),
    };
    let with = |origin: Option<CompactionOrigin>| -> ChatRequest {
        let mut request = base.clone();
        request.messages[0].content.push(ContentBlock::Compaction {
            encrypted_content: "blob-secret-bytes".into(),
            origin,
        });
        request
    };

    for refused in [None, Some(other_endpoint), Some(other_account)] {
        let request = with(refused.clone());
        let sent = client.send(&auth, &request).await.unwrap_err();
        assert!(
            matches!(sent, ProviderError::ResponsesScopeChanged { .. }),
            "{refused:?}: {sent:?}"
        );
        let compacted = client
            .compactor()
            .unwrap()
            .compact(&request)
            .await
            .unwrap_err();
        assert!(matches!(
            compacted,
            ProviderError::ResponsesScopeChanged { .. }
        ));
    }
    assert!(
        codex_support::response_requests(&server).await.is_empty(),
        "a refused blob causes no inference HTTP"
    );

    client.send(&auth, &with(Some(own))).await.unwrap();
    let sent = codex_support::response_requests(&server).await;
    assert_eq!(sent.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert!(
        body["input"]
            .as_array()
            .unwrap()
            .contains(&json!({"type": "compaction", "encrypted_content": "blob-secret-bytes"}))
    );
}
