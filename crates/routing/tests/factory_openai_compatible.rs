//! factory の OpenAI 互換 client 構築契約を検証します。

use std::sync::Arc;

use providers::{ChatRequest, ContentBlock, Message, ProviderAuth, Role};
use routing::factory::{FactoryOptions, build_provider_client};
use routing::{CredentialRef, ProviderProfile, RoutingError};
use sandbox::credential::{CredentialStore, FileCredentialStore};
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PROFILE: &str = "local";
const MODEL: &str = "local-model";

fn profile(
    provider_type: model::ProviderType,
    api_protocol: model::ApiProtocol,
    credential: CredentialRef,
) -> ProviderProfile {
    ProviderProfile {
        name: PROFILE.to_string(),
        provider_type,
        api_protocol,
        base_url: "https://example.test".to_string(),
        credential,
        models: vec![MODEL.to_string()],
        default_model: MODEL.to_string(),
        reasoning_replay: Default::default(),
        edit_tool: Default::default(),
        new_run_backend: None,
        backend_explicit: false,
        sdk_setup: None,
    }
}

fn env_credential() -> CredentialRef {
    CredentialRef::Env {
        var: "LOCAL_API_KEY".to_string(),
    }
}

fn credential_store() -> (tempfile::TempDir, Arc<dyn CredentialStore>) {
    let directory = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let store = FileCredentialStore::open(directory.path()).expect("資格情報ストアを開ける");
    (directory, Arc::new(store))
}

fn request() -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: MODEL.to_string(),
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "Hello".to_string(),
            }],
        }],
        tools: Vec::new(),
        temperature: None,
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    }
}

// Given: OpenAI互換プロファイルとAPIキー / When: factoryで構築したclientからsend / Then: Chat Completions endpointへBearer認証で送信する
#[tokio::test]
async fn factory_builds_openai_compatible_client() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer test-api-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hello"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (_directory, store) = credential_store();
    let mut profile = profile(
        model::ProviderType::OpenAiCompatible,
        model::ApiProtocol::OpenAiCompletions,
        env_credential(),
    );
    profile.base_url = server.uri();

    let client = build_provider_client(&profile, store, None, &FactoryOptions::default())
        .expect("OpenAI互換clientを構築できる");
    let response = client
        .send(&ProviderAuth::new("test-api-key"), &request())
        .await
        .expect("送信に成功する");

    assert_eq!(response.message.content.len(), 1);
}

// Given: OpenAI互換typeと非対応protocol / When: factoryで構築 / Then: InvalidProfileを返す
#[test]
fn factory_rejects_wrong_protocol_for_openai_compatible() {
    let (_directory, store) = credential_store();
    let profile = profile(
        model::ProviderType::OpenAiCompatible,
        model::ApiProtocol::OpenAiResponses,
        env_credential(),
    );

    let error = build_provider_client(&profile, store, None, &FactoryOptions::default())
        .err()
        .expect("非対応protocolを拒否する");

    assert!(matches!(error, RoutingError::InvalidProfile { .. }));
}

// Given: keyring認証参照を持つOpenAI互換プロファイル / When: factory clientで送信 / Then: profileのbase URL・Chat Completions protocol・モデルを使いBearer認証を転送する
#[tokio::test]
async fn factory_builds_openai_compatible_client_from_keyring_profile() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer keyring-api-key"))
        .and(body_partial_json(serde_json::json!({"model": MODEL})))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-keyring",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hello"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (_directory, store) = credential_store();
    let mut profile = profile(
        model::ProviderType::OpenAiCompatible,
        model::ApiProtocol::OpenAiCompletions,
        CredentialRef::Keyring {
            service: "evorch".to_string(),
            account: PROFILE.to_string(),
        },
    );
    profile.base_url = server.uri();

    let client = build_provider_client(&profile, store, None, &FactoryOptions::default())
        .expect("OpenAI互換clientを構築できる");
    client
        .send(&ProviderAuth::new("keyring-api-key"), &request())
        .await
        .expect("keyringプロファイルのclientが送信できる");
}

// Given: AnthropicをOpenAI protocolで設定 / When: factoryで構築 / Then: 混在protocolを拒否する
#[test]
fn factory_rejects_wrong_protocol_for_anthropic() {
    let (_directory, store) = credential_store();
    let profile = profile(
        model::ProviderType::Anthropic,
        model::ApiProtocol::OpenAiCompletions,
        env_credential(),
    );

    let error = build_provider_client(&profile, store, None, &FactoryOptions::default())
        .err()
        .expect("Claude は Anthropic Messages を要求する");

    assert!(matches!(error, RoutingError::InvalidProfile { .. }));
    assert!(error.to_string().contains("anthropic-messages"));
}

// Given: Kimi subscriptionプロファイル / When: factory clientで送信 / Then: Chat Completions protocolとプロファイルのbase URL・モデルを使う
#[tokio::test]
async fn kimi_subscription_builds_chat_completions_client() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer kimi-api-key"))
        .and(body_partial_json(serde_json::json!({"model": MODEL})))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-kimi",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hello"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (_directory, store) = credential_store();
    let mut kimi = profile(
        model::ProviderType::KimiSubscription,
        model::ApiProtocol::OpenAiCompletions,
        env_credential(),
    );
    kimi.base_url = server.uri();

    let client = build_provider_client(&kimi, store, None, &FactoryOptions::default())
        .expect("Kimi subscription clientを構築できる");
    client
        .send(&ProviderAuth::new("kimi-api-key"), &request())
        .await
        .expect("Kimi subscription clientが送信できる");
}

#[test]
fn kimi_subscription_rejects_non_completions_protocol() {
    // Given
    let (_directory, store) = credential_store();
    let kimi = profile(
        model::ProviderType::KimiSubscription,
        model::ApiProtocol::OpenAiResponses,
        env_credential(),
    );
    // When
    let Err(RoutingError::InvalidProfile { reason }) =
        build_provider_client(&kimi, store, None, &FactoryOptions::default())
    else {
        panic!("non-completions protocol must be rejected");
    };
    // Then
    assert!(reason.contains("kimi-subscription"));
}

// Given: OpenRouter プロファイル / When: factory client で送信 / Then: Chat Completions の汎用 client として
// profile の base URL・モデルへ Bearer 認証で送り、他の protocol は拒否する
#[tokio::test]
async fn openrouter_builds_chat_completions_client() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer router-api-key"))
        .and(body_partial_json(serde_json::json!({"model": MODEL})))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-openrouter",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hello"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (_directory, store) = credential_store();
    let mut router = profile(
        model::ProviderType::Openrouter,
        model::ApiProtocol::OpenAiCompletions,
        env_credential(),
    );
    router.base_url = server.uri();

    let client = build_provider_client(
        &router,
        Arc::clone(&store),
        None,
        &FactoryOptions::default(),
    )
    .expect("OpenRouter clientを構築できる");
    client
        .send(&ProviderAuth::new("router-api-key"), &request())
        .await
        .expect("OpenRouter clientが送信できる");

    let wrong = profile(
        model::ProviderType::Openrouter,
        model::ApiProtocol::AnthropicMessages,
        env_credential(),
    );
    let error = build_provider_client(&wrong, store, None, &FactoryOptions::default())
        .err()
        .expect("OpenRouter は Chat Completions だけを受け付ける");
    assert!(matches!(error, RoutingError::InvalidProfile { .. }));
}
