//! OpenCode Go and Neuralwatt composed from configuration: the credential each one
//! reads, and that no other provider's key is ever sent to them.

use std::collections::BTreeMap;
use std::sync::Arc;

use config::{Config, ProviderProfileConfig};
use model::{ApiProtocol, ModelCatalog};
use providers::{ChatRequest, ContentBlock, Message, Role};
use routing::factory::FactoryOptions;
use routing::{ComposeDeps, MapEnv, ProviderProfile, RoutingError, compose_providers};
use sandbox::credential::{CredentialStore, FileCredentialStore, Secret};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ANTHROPIC_KEY: &str = "SENTINEL-ANTHROPIC-KEY";

fn config_for(kind: &str, fields: serde_json::Value) -> Config {
    let mut profile = serde_json::json!({ "type": kind });
    profile
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    let profile: ProviderProfileConfig = serde_json::from_value(profile).expect("profile parses");
    Config {
        providers: BTreeMap::from([("gateway".to_owned(), profile)]),
        ..Config::default()
    }
}

fn deps(env: MapEnv, store: Arc<dyn CredentialStore>) -> ComposeDeps {
    ComposeDeps {
        credential_store: store,
        event_bus: None,
        env: Arc::new(env),
        catalog: ModelCatalog::new(),
        factory: FactoryOptions::default(),
    }
}

fn store() -> (tempfile::TempDir, Arc<dyn CredentialStore>) {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = FileCredentialStore::open(directory.path()).expect("credential store");
    (directory, Arc::new(store))
}

fn request(model: &str) -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: model.to_owned(),
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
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

async fn mock() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(".*/chat/completions$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "c", "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .mount(&server)
        .await;
    server
}

const KINDS: [(&str, &str, &str, &str); 2] = [
    (
        "opencode-go",
        "OPENCODE_API_KEY",
        "kimi-k3",
        "/openai/v1/chat/completions",
    ),
    (
        "neuralwatt",
        "NEURALWATT_API_KEY",
        "nw-small",
        "/chat/completions",
    ),
];

#[tokio::test]
async fn a_minimal_profile_reads_only_its_own_environment_variable() {
    for (kind, env_var, model, route) in KINDS {
        // Given: only another provider's key is present
        let server = mock().await;
        let config = config_for(kind, serde_json::json!({"base_url": server.uri()}));
        let (_directory, store_) = store();
        let error = compose_providers(
            &config,
            deps(
                MapEnv::from_iter([("ANTHROPIC_API_KEY", ANTHROPIC_KEY)]),
                store_,
            ),
        )
        .expect_err("the foreign key is not a credential for this provider");
        // Then: composing fails on the provider's own variable and nothing is sent
        assert!(
            matches!(&error, RoutingError::MissingCredential { var, .. } if var == env_var),
            "{kind}: {error:?}"
        );
        assert!(!error.to_string().contains(ANTHROPIC_KEY));
        assert!(server.received_requests().await.unwrap().is_empty());

        // When: several providers' keys are present
        let (_directory, store_) = store();
        let composed = compose_providers(
            &config,
            deps(
                MapEnv::from_iter([
                    ("ANTHROPIC_API_KEY", ANTHROPIC_KEY),
                    ("OPENAI_API_KEY", "SENTINEL-OPENAI-KEY"),
                    (env_var, "fixture-own-key"),
                ]),
                store_,
            ),
        )
        .expect("composes");
        let provider = &composed.providers["gateway"];
        assert_eq!(provider.profile.default_model, model);
        assert_eq!(
            provider.profile.api_protocol,
            ApiProtocol::OpenAiCompletions
        );
        provider
            .client
            .send(&provider.auth, &request(model))
            .await
            .expect("chat completes against the mock");

        // Then: only the matching key reaches the provider, on the provider's route
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{kind}");
        assert!(
            requests[0].url.path().ends_with(route),
            "{kind}: {}",
            requests[0].url
        );
        assert_eq!(
            requests[0].headers.get("authorization").unwrap(),
            "Bearer fixture-own-key"
        );
    }
}

#[tokio::test]
async fn an_explicit_env_name_or_keyring_account_replaces_the_default() {
    for (kind, default_var, model, _) in KINDS {
        let server = mock().await;
        let (_directory, store_) = store();
        store_
            .set(
                "gateway-account",
                &Secret::from("fixture-keyring-key".to_owned()),
            )
            .unwrap();
        let by_keyring = config_for(
            kind,
            serde_json::json!({
                "base_url": server.uri(),
                "credential": {"type": "keyring", "service": "evorch", "account": "gateway-account"}
            }),
        );
        let composed = compose_providers(
            &by_keyring,
            deps(
                MapEnv::from_iter([(default_var, "ignored-default-env")]),
                store_,
            ),
        )
        .expect("composes from the keyring");
        let provider = &composed.providers["gateway"];
        provider
            .client
            .send(&provider.auth, &request(model))
            .await
            .unwrap();

        let (_directory, store_) = store();
        let by_env = config_for(
            kind,
            serde_json::json!({"base_url": server.uri(), "api_key_env": "MY_GATEWAY_KEY"}),
        );
        let composed = compose_providers(
            &by_env,
            deps(
                MapEnv::from_iter([
                    (default_var, "ignored-default-env"),
                    ("MY_GATEWAY_KEY", "fixture-named-key"),
                ]),
                store_,
            ),
        )
        .expect("composes from the named variable");
        let provider = &composed.providers["gateway"];
        provider
            .client
            .send(&provider.auth, &request(model))
            .await
            .unwrap();

        let keys: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                r.headers
                    .get("authorization")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            keys,
            ["Bearer fixture-keyring-key", "Bearer fixture-named-key"],
            "{kind}"
        );
    }
}

#[test]
fn another_protocol_is_refused_and_the_kind_is_never_guessed_from_names_or_urls() {
    for (kind, _, _, _) in KINDS {
        let config = config_for(
            kind,
            serde_json::json!({"api_protocol": "anthropic-messages"}),
        );
        let (_directory, store_) = store();
        let error = compose_providers(
            &config,
            deps(
                MapEnv::from_iter([("OPENCODE_API_KEY", "k"), ("NEURALWATT_API_KEY", "k")]),
                store_,
            ),
        )
        .expect_err("a foreign protocol is invalid for the kind");
        assert!(
            matches!(error, RoutingError::InvalidProfile { .. }),
            "{kind}: {error:?}"
        );
    }

    let lookalike: ProviderProfileConfig = serde_json::from_value(serde_json::json!({
        "type": "openai-compatible",
        "base_url": "https://api.neuralwatt.com/v1",
        "api_key_env": "K"
    }))
    .unwrap();
    let profile = ProviderProfile::try_from(("neuralwatt", &lookalike)).unwrap();
    assert_eq!(profile.provider_type, model::ProviderType::OpenAiCompatible);
}
