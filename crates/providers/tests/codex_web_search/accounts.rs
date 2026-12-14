use providers::{HostedWebSearch, ProviderAuth, ProviderClient};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::support::*;

#[tokio::test]
async fn search_shares_chat_run_headers_endpoint_and_refresh() {
    let server = MockServer::start().await;
    let store = store("expired-access", "selected-account", 0);
    Mock::given(method("POST"))
        .and(path("/api/accounts/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token":"refreshed-access", "refresh_token":"refresh-new",
            "expires_in": 3600, "token_type": "Bearer"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer refreshed-access"))
        .and(header("originator", "evorch"))
        .and(header("accept", "text/event-stream"))
        .and(header(
            "user-agent",
            concat!("evorch/", env!("CARGO_PKG_VERSION")),
        ))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().unwrap();
            let body = if body["tools"][0]["type"] == "web_search" {
                success()
            } else {
                include_str!("../../fixtures/codex/responses_success.sse").into()
            };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .expect(2)
        .mount(&server)
        .await;
    let client = client(&server, store.clone(), None);
    let auth = ProviderAuth::new("must-not-be-used");
    let search_request = request();
    // The ordinary chat belongs to the same run as the search.
    let mut ordinary = chat_request();
    ordinary.observation = search_request.observation.clone();
    let (search, chat) = tokio::join!(
        client
            .hosted_web_search()
            .unwrap()
            .search(&auth, &search_request),
        client.send(&auth, &ordinary)
    );
    assert!(search.is_ok(), "{search:?}");
    assert!(chat.is_ok(), "{chat:?}");
    assert!(store.raw().unwrap().contains("refreshed-access"));
    // One refresh served the search and the chat that raced it.
    assert_eq!(store.writes(), 1);

    let requests = server.received_requests().await.unwrap();
    let responses: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path().ends_with("/responses"))
        .collect();
    assert_eq!(responses.len(), 2);
    let run_id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b"search-run").to_string();
    for response in responses {
        assert!(!response.headers.contains_key("openai-beta"));
        for name in [
            "chatgpt-account-id",
            "version",
            "x-openai-internal-codex-responses-lite",
        ] {
            assert!(!response.headers.contains_key(name), "{name}");
        }
        // The search and the chat of one run carry the same session headers.
        assert_eq!(response.headers["session-id"], run_id.as_str());
        assert_eq!(response.headers["thread-id"], run_id.as_str());
        assert!(response.headers.contains_key("x-client-request-id"));
        let body: Value = response.body_json().unwrap();
        if body["tools"][0]["type"] == "web_search" {
            assert_eq!(
                body["tools"],
                json!([{"type":"web_search","external_web_access":true}])
            );
            assert_eq!(body["model"], "selected-codex-model");
            assert_eq!(body["input"][0]["content"][0]["text"], search_request.query);
            assert_eq!(body["reasoning"]["effort"], "low");
            assert_eq!(body["include"], json!(["web_search_call.action.sources"]));
            assert_eq!(body["tool_choice"], "required");
            assert_eq!(body["store"], false);
            assert_eq!(body["stream"], true);
            assert!(body.get("observation").is_none());
            assert!(body.get("usage_sink").is_none());
        } else {
            assert_eq!(body["tool_choice"], "auto");
            let mut expected =
                serde_json::to_value(providers::wire::codex::to_wire_request(&ordinary)).unwrap();
            expected["prompt_cache_key"] = json!(run_id);
            assert_eq!(body, expected);
        }
    }
}

#[tokio::test]
async fn independent_clients_keep_selected_accounts_separate() {
    let server = MockServer::start().await;
    for account in ["one", "two"] {
        Mock::given(method("POST"))
            .and(header("authorization", format!("Bearer access-{account}")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(success(), "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
    }
    let one = client(&server, store("access-one", "one", u64::MAX), None);
    let two = client(&server, store("access-two", "two", u64::MAX), None);
    let auth = ProviderAuth::new("unused");
    let request = request();
    let (one, two) = tokio::join!(one.search(&auth, &request), two.search(&auth, &request));
    assert!(one.is_ok());
    assert!(two.is_ok());
}
