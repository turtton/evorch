use providers::provider::anthropic::{AnthropicClient, AnthropicConfig};
use providers::{ChatRequest, ProviderAuth, ProviderClient};
use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request() -> ChatRequest {
    serde_json::from_value(json!({"model":"claude-sonnet-4-6", "messages":[
        {"role":"user","content":[{"type":"text","text":"Reply LOCAL_CAPTURE_OK."}]}
    ]}))
    .unwrap()
}

// Given: API キー経路の 400 / When: send / Then: 本文は生のまま分類に使われ、無関係な 400 は未対応と誤分類されない
#[tokio::test]
async fn api_key_path_keeps_raw_body_for_error_classification() {
    let cases = [
        (
            json!({"type":"error","error":{"type":"invalid_request_error",
                "message":"response_format json_schema is not supported by this model"}}),
            true,
        ),
        (
            json!({"type":"error","error":{"type":"invalid_request_error",
                "message":"messages.1.content.0.tool_use.input: Input should be an object"}}),
            false,
        ),
    ];
    for (body, unsupported) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(body.clone()))
            .mount(&server)
            .await;
        let client = AnthropicClient::new(AnthropicConfig {
            base_url: server.uri(),
            ..Default::default()
        })
        .unwrap();

        let error = client
            .send(&ProviderAuth::new("sk-api-key-0123"), &request())
            .await
            .unwrap_err();

        assert!(
            matches!(&error, providers::ProviderError::Http { status: 400, body: raw }
                if serde_json::from_str::<serde_json::Value>(raw).ok() == Some(body.clone())),
            "{error}"
        );
        assert_eq!(error.is_structured_output_unsupported(), unsupported);
    }
}
