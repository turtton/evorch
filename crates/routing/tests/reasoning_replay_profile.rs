//! A model entry's `reasoning_replay` reaches every Chat Completions client the factory builds.

use std::collections::BTreeMap;
use std::sync::Arc;

use config::{Config, ProviderProfileConfig, ReasoningReplay};
use model::ModelCatalog;
use providers::{ChatRequest, ContentBlock, Message, ReplayMarker, Role};
use routing::factory::FactoryOptions;
use routing::{ComposeDeps, MapEnv, compose_providers};
use sandbox::credential::{CredentialStore, FileCredentialStore};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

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

async fn reasoning_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(".*/chat/completions$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "c",
            "choices": [{"index": 0, "message": {
                "role": "assistant", "content": "ok", "reasoning_content": "thought"
            }, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })))
        .mount(&server)
        .await;
    server
}

// Given: a model entry with a `reasoning_replay` for each Chat Completions provider type
// When: composed through the factory and asked for reasoning
// Then: the profile carries the override and the client marks that model's reasoning with it,
// while an unlisted model keeps its built-in decision.
#[tokio::test]
async fn every_chat_completions_builder_passes_the_override_to_its_client() {
    for (kind, env_var) in [
        ("openai-compatible", "COMPAT_KEY"),
        ("opencode-go", "OPENCODE_API_KEY"),
        ("neuralwatt", "NEURALWATT_API_KEY"),
    ] {
        let server = reasoning_server().await;
        let mut profile = serde_json::json!({
            "type": kind,
            "base_url": server.uri(),
            "models": [
                {"id": "deepseek-v4-pro", "enabled": true, "reasoning_replay": "omit"},
                {"id": "other-model", "enabled": true, "reasoning_replay": "preserve"},
                "kimi-k3"
            ],
            "default_model": "deepseek-v4-pro"
        });
        if kind == "openai-compatible" {
            profile["api_key_env"] = env_var.into();
        }
        let profile: ProviderProfileConfig = serde_json::from_value(profile).expect("profile");
        let config = Config {
            providers: BTreeMap::from([("gateway".to_owned(), profile)]),
            ..Config::default()
        };
        let directory = tempfile::tempdir().expect("temp dir");
        let store: Arc<dyn CredentialStore> =
            Arc::new(FileCredentialStore::open(directory.path()).expect("credential store"));
        let composed = compose_providers(
            &config,
            ComposeDeps {
                credential_store: store,
                event_bus: None,
                env: Arc::new(MapEnv::from_iter([(env_var, "key")])),
                catalog: ModelCatalog::new(),
                factory: FactoryOptions::default(),
            },
        )
        .expect("composes");
        let provider = &composed.providers["gateway"];
        assert_eq!(
            provider.profile.reasoning_replay,
            BTreeMap::from([
                ("deepseek-v4-pro".to_owned(), ReasoningReplay::Omit),
                ("other-model".to_owned(), ReasoningReplay::Preserve),
            ]),
            "{kind}"
        );

        for (model, decision) in [
            ("deepseek-v4-pro", ReasoningReplay::Omit),
            ("other-model", ReasoningReplay::Preserve),
            ("kimi-k3", ReasoningReplay::Preserve),
            ("unlisted", ReasoningReplay::Omit),
        ] {
            let response = provider
                .client
                .send(&provider.auth, &request(model))
                .await
                .expect("chat completes against the mock");
            assert_eq!(
                response.message.content[0],
                ContentBlock::Reasoning {
                    text: "thought".into(),
                    replay: Some(ReplayMarker {
                        model: model.into(),
                        decision,
                    }),
                },
                "{kind} {model}"
            );
        }
    }
}
