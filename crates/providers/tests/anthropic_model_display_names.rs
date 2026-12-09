use providers::provider::anthropic::{AnthropicClient, AnthropicConfig};
use providers::{ModelDisplayName, ProviderAuth, ProviderClient};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn api_model_discovery_returns_display_names_without_echoing_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("x-api-key", "api-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{
                "id": "claude-sonnet-4-20250514",
                "display_name": "Claude Sonnet 4"
            }, {
                "id": "private-model",
                "display_name": "Echoed api-token"
            }],
            "has_more": false
        })))
        .expect(2)
        .mount(&server)
        .await;

    let client = AnthropicClient::new(AnthropicConfig {
        base_url: format!("{}/v1", server.uri()),
        ..Default::default()
    })
    .unwrap();
    let models = client
        .list_models_with_display_names(&ProviderAuth::new("api-token"))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        models,
        [
            ModelDisplayName {
                id: "claude-sonnet-4-20250514".into(),
                display_name: Some("Claude Sonnet 4".into()),
            },
            ModelDisplayName {
                id: "private-model".into(),
                display_name: None,
            }
        ]
    );
    assert_eq!(
        client
            .list_models(&ProviderAuth::new("api-token"))
            .await
            .unwrap()
            .unwrap(),
        ["claude-sonnet-4-20250514", "private-model"]
    );
}

#[tokio::test]
async fn claude_subscription_discovery_does_not_expose_display_names() {
    let server = MockServer::start().await;
    let client = AnthropicClient::new(AnthropicConfig {
        base_url: format!("{}/v1", server.uri()),
        ..Default::default()
    })
    .unwrap()
    .with_claude_oauth()
    .unwrap();

    assert!(
        client
            .list_models_with_display_names(&ProviderAuth::new("subscription-token"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}
