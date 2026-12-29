//! Routing to another model of a profile changes only `model` in the HTTP payload: the input, the
//! ordered tools and the generation settings are serialized as before.
use std::{collections::BTreeMap, sync::Arc, time::Duration};

use mock_openai::{ScriptedResponse, StreamingMockOpenAi, WriteMode};
use model::{ApiProtocol, ModelCatalog, ProviderType};
use providers::provider::openai_compatible::OpenAiCompatibleClient;
use providers::{ContentBlock, Message, ProviderAuth, ToolSpec};
use routing::{ComposedProvider, ComposedProviders, CredentialRef, ProviderProfile, Router};
use runtime::{AgentInvocationContext, AgentModel, ModelPreference, Role, RoutedModel};
use serde_json::json;

#[tokio::test]
async fn routing_to_another_model_changes_only_the_model_of_the_http_payload() {
    let server = StreamingMockOpenAi::spawn_with_models(
        vec![
            ScriptedResponse::text_stream("a", "model-a", ["done"]),
            ScriptedResponse::text_stream("b", "model-b", ["done"]),
        ],
        WriteMode::default(),
        vec!["model-a".into(), "model-b".into()],
    );
    let profile = ProviderProfile {
        name: "local".into(),
        provider_type: ProviderType::OpenAiCompatible,
        api_protocol: ApiProtocol::OpenAiCompletions,
        base_url: server.base_url(),
        credential: CredentialRef::Env {
            var: "TEST_KEY".into(),
        },
        models: vec!["model-a".into(), "model-b".into()],
        default_model: "model-a".into(),
        reasoning_replay: Default::default(),
        edit_tool: Default::default(),
        new_run_backend: None,
        backend_explicit: false,
        sdk_setup: None,
    };
    let routed_to = |candidate: &str| {
        let mut catalog = ModelCatalog::new();
        catalog.merge_discovered(vec!["model-a".into(), "model-b".into()]);
        let router = Router::new(
            vec![profile.clone()],
            &config::RoutingConfig {
                cooldown: Default::default(),
                fallback: Default::default(),
                routes: BTreeMap::from([(
                    "worker".into(),
                    vec![config::RouteCandidateConfig {
                        profile: "local".into(),
                        model: Some(candidate.into()),
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    }],
                )]),
            },
            catalog,
        )
        .unwrap();
        let client =
            OpenAiCompatibleClient::new(server.base_url(), "local", Duration::from_secs(30), None)
                .unwrap();
        let mut agents = config::AgentsConfig::default();
        agents.worker.base.generation = config::GenerationOverridesConfig {
            temperature: Some(0.25),
            max_tokens: Some(321),
        };
        RoutedModel::new(
            ComposedProviders {
                router,
                providers: BTreeMap::from([(
                    "local".into(),
                    ComposedProvider {
                        profile: profile.clone(),
                        client: Arc::new(client),
                        auth: ProviderAuth::new("test-key"),
                        subscription: None,
                    },
                )]),
            },
            agents,
        )
    };
    let messages = vec![Message {
        role: providers::Role::User,
        content: vec![ContentBlock::Text {
            text: "fixed delegation input".into(),
        }],
    }];
    let tools = vec![ToolSpec {
        description_overridden: false,
        codex_nullable_closed_v1: false,
        name: "read".into(),
        description: "fixed tool".into(),
        input_schema: json!({"type":"object"}),
    }];
    for candidate in ["model-a", "model-b"] {
        routed_to(candidate)
            .complete(
                &AgentInvocationContext::default(),
                Role::Worker,
                &messages,
                &tools,
            )
            .await
            .unwrap();
    }
    // An explicit choice of a model the profile does not serve is refused before any request.
    let unconfigured = AgentInvocationContext {
        model_preference: Some(ModelPreference {
            profile: "local".into(),
            model: Some("not-configured".into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        ..Default::default()
    };
    assert!(
        routed_to("model-a")
            .complete(&unconfigured, Role::Worker, &messages, &tools)
            .await
            .is_err()
    );
    let recorded = server.recorded_requests();
    let requests: Vec<_> = recorded
        .iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body["model"], json!("model-a"));
    let mut expected = requests[0].body.clone();
    expected["model"] = json!("model-b");
    assert_eq!(
        requests[1].body, expected,
        "serialized input, tools/order and generation remain unchanged"
    );
    assert_eq!(expected["temperature"], json!(0.25));
    assert_eq!(expected["max_tokens"], json!(321));
}
