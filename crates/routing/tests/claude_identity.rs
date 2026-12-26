use std::sync::Arc;

use providers::{ChatRequest, ProviderAuth};
use routing::factory::{FactoryOptions, build_provider_client};
use routing::{CredentialRef, ProviderProfile};
use sandbox::credential::{CredentialStore, FileCredentialStore};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn profile(base_url: String) -> ProviderProfile {
    ProviderProfile {
        name: "first-profile".into(),
        provider_type: model::ProviderType::Anthropic,
        api_protocol: model::ApiProtocol::AnthropicMessages,
        base_url,
        credential: CredentialRef::Keyring {
            service: "evorch".into(),
            account: "claude".into(),
        },
        models: vec!["claude-test".into()],
        default_model: "claude-test".into(),
        reasoning_replay: Default::default(),
        edit_tool: Default::default(),
        new_run_backend: None,
        backend_explicit: false,
        sdk_setup: None,
    }
}

fn request(run: &str) -> ChatRequest {
    serde_json::from_value(json!({"model":"claude-test","max_tokens":1024,
        "messages":[{"role":"user","content":[{"type":"text","text":"hello"}]}],
        "observation":{"run_id":run}}))
    .unwrap()
}

async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"role":"assistant",
            "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1}})),
        )
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn api_profile_never_sends_metadata() {
    let server = server().await;
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn CredentialStore> =
        Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
    let client = build_provider_client(
        &profile(server.uri()),
        store,
        None,
        &FactoryOptions::default(),
    )
    .unwrap();
    client
        .send(&ProviderAuth::new("api-key"), &request("api-run"))
        .await
        .unwrap();
    for request in server.received_requests().await.unwrap() {
        let body: Value = request.body_json().unwrap();
        assert!(body.get("metadata").is_none());
        assert!(!request.headers.contains_key("authorization"));
    }
}
