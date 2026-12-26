//! factory の codex subscription client 構築契約を検証します。

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use providers::{
    ChatRequest, ContentBlock, FinishReason, Message, ProviderAuth, ProviderCapabilities, Role,
    Usage,
};
use routing::factory::{FactoryOptions, build_provider_client};
use routing::{CredentialRef, ProviderProfile, RoutingError};
use sandbox::credential::{CredentialStore, FileCredentialStore, Secret};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MODEL: &str = "gpt-5.1-codex";
const ACCOUNT: &str = "codex-personal";

/// codex 成功応答の最小 SSE 本文。
const SSE_SUCCESS: &str = r#"event: response.created
data: {"type":"response.created","response":{"id":"resp-1","status":"in_progress"}}

event: response.output_text.delta
data: {"type":"response.output_text.delta","item_id":"msg-1","content_index":0,"delta":"Hello"}

event: response.output_text.delta
data: {"type":"response.output_text.delta","item_id":"msg-1","content_index":0,"delta":" world"}

event: response.completed
data: {"type":"response.completed","response":{"id":"resp-1","status":"completed","usage":{"input_tokens":12,"output_tokens":2,"total_tokens":14}}}

data: [DONE]
"#;

/// 指定した種別・プロトコル・認証参照を持つプロファイルを生成する。
fn profile(
    provider_type: model::ProviderType,
    api_protocol: model::ApiProtocol,
    credential: CredentialRef,
) -> ProviderProfile {
    ProviderProfile {
        name: ACCOUNT.to_string(),
        provider_type,
        api_protocol,
        base_url: String::new(),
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

fn keyring_credential() -> CredentialRef {
    CredentialRef::Keyring {
        service: "evorch".to_string(),
        account: ACCOUNT.to_string(),
    }
}

/// 空のファイル資格情報ストアと、その寿命を担保する一時ディレクトリを返す。
fn temp_file_store() -> (tempfile::TempDir, Arc<dyn CredentialStore>) {
    let dir = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let store: Arc<dyn CredentialStore> =
        Arc::new(FileCredentialStore::open(dir.path()).expect("ストアを開ける"));
    (dir, store)
}

/// codex 契約テストで使用する最小リクエスト。
fn chat_request() -> ChatRequest {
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
        max_tokens: Some(123),
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    }
}

/// The stored text of a signed-in SIWC record issued by `issuer`.
fn record_json(issuer: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time is after epoch")
        .as_secs();
    json!({
        "issuer": issuer,
        "client_id": "issued-client",
        "subject": "user-1",
        "tokens": {
            "access_token": "access-tok-1",
            "refresh_token": "refresh-1",
            "scopes": ["openid", "offline_access", "resource.invoke", "chatgpt.tokens.use.direct"],
            "expires_at": now + 3_600,
        },
    })
    .to_string()
}

// Given: a codex profile whose base_url names the old ChatGPT backend, and a stored SIWC record
// When: the factory builds the client and it sends
// Then: the request goes to the code-level endpoint (not to the profile's base_url) with the
//       SIWC headers and none of the old ones, and the ignored base_url is reported once
#[tokio::test]
async fn factory_builds_codex_client_on_the_fixed_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer access-tok-1"))
        .and(header("originator", "evorch"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SSE_SUCCESS, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let profile_target = MockServer::start().await;

    let (_dir, store) = temp_file_store();
    store
        .set(ACCOUNT, &Secret::from(record_json(&server.uri())))
        .expect("record can be stored");

    let mut profile = profile(
        model::ProviderType::OpenAiCodex,
        model::ApiProtocol::OpenAiCodexResponses,
        keyring_credential(),
    );
    profile.base_url = format!("{}/backend-api/codex", profile_target.uri());
    let options = FactoryOptions {
        codex_catalog_cache: Some(Arc::new(providers::CodexCatalogCache::new())),
        auth_base_url_override: Some(server.uri()),
        codex_base_url_override: Some(server.uri()),
        ..FactoryOptions::default()
    };

    let bus = Arc::new(event_bus::EventBus::new(16));
    let mut events = bus.subscribe();
    let client = build_provider_client(&profile, store, Some(bus), &options)
        .expect("the factory builds a codex client");
    assert_eq!(
        client.capabilities(),
        ProviderCapabilities {
            streaming: true,
            tool_use: true,
            reasoning: true
        }
    );

    let response = client
        .send(&ProviderAuth::new(""), &chat_request())
        .await
        .expect("the send succeeds");
    assert_eq!(
        response.message.content,
        vec![ContentBlock::Text {
            text: "Hello world".to_string()
        }]
    );
    assert_eq!(
        response.usage,
        Usage {
            context_tokens: None,
            input_tokens: 12,
            output_tokens: 2,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: None,
        }
    );
    assert_eq!(response.finish_reason, FinishReason::Stop);

    let received: Vec<_> = server
        .received_requests()
        .await
        .expect("recorded")
        .into_iter()
        .filter(|request| request.url.path() == "/responses")
        .collect();
    assert_eq!(received.len(), 1);
    for old in [
        "chatgpt-account-id",
        "version",
        "session-id",
        "thread-id",
        "x-codex-internal-responses-lite",
    ] {
        assert!(
            !received[0].headers.contains_key(old),
            "the old header {old} must not be sent"
        );
    }
    assert!(received[0].headers.contains_key("x-client-request-id"));
    assert_eq!(
        profile_target
            .received_requests()
            .await
            .expect("recorded")
            .len(),
        0,
        "the profile's base_url is never contacted"
    );

    let (mut observed, mut ignored) = (0, 0);
    while observed < 2 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
            .await
            .expect("events arrive")
            .expect("event bus remains open");
        match &event.kind {
            event_bus::EventKind::Provider(
                event_bus::ProviderEvent::RequestStarted {
                    profile: observed_profile,
                    ..
                }
                | event_bus::ProviderEvent::RequestCompleted {
                    profile: observed_profile,
                    ..
                },
            ) => {
                assert_eq!(observed_profile.as_deref(), Some(profile.name.as_str()));
                observed += 1;
            }
            event_bus::EventKind::Diagnostic(diagnostic)
                if diagnostic.code
                    == event_bus::event::diagnostic_codes::PROVIDER_CONFIG_IGNORED =>
            {
                ignored += 1;
                assert_eq!(
                    diagnostic.detail,
                    format!(
                        "base_url is ignored for openai-codex profile `{ACCOUNT}`: Codex requests always go to https://api.openai.com/v1. Remove base_url from this profile."
                    )
                );
            }
            _ => {}
        }
    }
    assert_eq!(
        ignored, 1,
        "the ignored base_url is reported once, at build time"
    );
}

// Given: the old ChatGPT backend URL as the profile base_url
// When: the client is built
// Then: the diagnostic names the old URL, and an empty or official base_url reports nothing
#[tokio::test]
async fn the_legacy_backend_url_gets_its_own_diagnostic_and_the_official_one_none() {
    let (_dir, store) = temp_file_store();
    let diagnostics = async |base_url: &str| {
        let mut profile = profile(
            model::ProviderType::OpenAiCodex,
            model::ApiProtocol::OpenAiCodexResponses,
            keyring_credential(),
        );
        profile.base_url = base_url.to_string();
        let bus = Arc::new(event_bus::EventBus::new(16));
        let mut events = bus.subscribe();
        build_provider_client(
            &profile,
            Arc::clone(&store),
            Some(bus),
            &FactoryOptions::default(),
        )
        .expect("builds");
        let mut seen = Vec::new();
        while let Ok(Ok(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(50), events.recv()).await
        {
            if let event_bus::EventKind::Diagnostic(diagnostic) = event.kind {
                seen.push(diagnostic.detail);
            }
        }
        seen
    };
    assert_eq!(
        diagnostics("https://chatgpt.com/backend-api/codex").await,
        vec![format!(
            "base_url is ignored for openai-codex profile `{ACCOUNT}`: the ChatGPT backend URL is no longer used. Requests go to https://api.openai.com/v1. Remove base_url from this profile."
        )]
    );
    assert!(diagnostics("").await.is_empty());
    assert!(diagnostics("https://api.openai.com/v1").await.is_empty());
}

// Given: no override / When: the endpoint constant is read / Then: it is the public API base
#[test]
fn the_default_codex_endpoint_is_the_public_api() {
    assert_eq!(
        providers::provider::codex::CODEX_API_BASE_URL,
        "https://api.openai.com/v1"
    );
    assert_eq!(
        providers::provider::codex::siwc::SIWC_AUTH_BASE_URL,
        "https://auth.openai.com"
    );
}

// Given: 環境変数参照の認証情報を持つ codex プロファイル
// When: build_provider_client を呼び出す
// Then: keyring 参照への是正を案内する InvalidProfile
#[test]
fn factory_rejects_env_credential_for_codex() {
    let (_dir, store) = temp_file_store();
    let profile = profile(
        model::ProviderType::OpenAiCodex,
        model::ApiProtocol::OpenAiCodexResponses,
        CredentialRef::Env {
            var: "EVORCH_CODEX_TOKEN".to_string(),
        },
    );

    let error = build_provider_client(&profile, store, None, &FactoryOptions::default())
        .err()
        .expect("codex は環境変数参照を拒否する");

    assert!(
        matches!(error, RoutingError::InvalidProfile { .. }),
        "actual: {error:?}"
    );
    assert!(error.to_string().contains("keyring"), "actual: {error}");
}

// Given: codex プロバイダと非 codex protocol の組み合わせ
// When: build_provider_client を呼び出す
// Then: protocol 是正を案内する InvalidProfile
#[test]
fn factory_rejects_protocol_mismatch() {
    let (_dir, store) = temp_file_store();
    let profile = profile(
        model::ProviderType::OpenAiCodex,
        model::ApiProtocol::OpenAiResponses,
        keyring_credential(),
    );

    let error = build_provider_client(&profile, store, None, &FactoryOptions::default())
        .err()
        .expect("codex は openai-responses を拒否する");

    assert!(
        matches!(error, RoutingError::InvalidProfile { .. }),
        "actual: {error:?}"
    );
    assert!(
        error.to_string().contains("openai-codex-responses"),
        "actual: {error}"
    );
}

// Given: 未実装の provider type
// When: build_provider_client を呼び出す
// Then: UnsupportedProviderType が設定識別子を保持する
#[test]
fn factory_returns_unsupported_for_unimplemented_types() {
    let label = "github-copilot";
    let (_dir, store) = temp_file_store();
    let profile = profile(
        model::ProviderType::GithubCopilot,
        model::ApiProtocol::AnthropicMessages,
        keyring_credential(),
    );

    let error = build_provider_client(&profile, store, None, &FactoryOptions::default())
        .err()
        .expect("未実装の provider を拒否する");

    assert_eq!(
        error,
        RoutingError::UnsupportedProviderType {
            provider_type: label.to_string()
        }
    );
    assert!(error.to_string().contains(label), "actual: {error}");
}
