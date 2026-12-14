use std::{collections::BTreeMap, sync::Arc, time::Duration};

use mock_openai::{ScriptedResponse, StreamingMockOpenAi, WriteMode};
use model::{ApiProtocol, ModelCatalog, ProviderType};
use providers::{ProviderAuth, ToolSpec, provider::openai_compatible::OpenAiCompatibleClient};
use routing::{ComposedProvider, ComposedProviders, CredentialRef, ProviderProfile, Router};
use runtime::{AgentInvocationContext, AgentModel, ModelPreference, Role, RoutedModel};
use serde_json::json;

#[tokio::test]
async fn tools_reach_wire_when_preferred_model_is_absent_from_catalog() {
    // Given: an unknown model explicitly selected on a tool-capable HTTP provider.
    let catalog = ModelCatalog::new();
    assert!(catalog.get("custom-tool-model").is_none());
    let server = StreamingMockOpenAi::spawn_with_models(
        vec![ScriptedResponse::text_stream(
            "reply",
            "custom-tool-model",
            ["done"],
        )],
        WriteMode::default(),
        vec!["custom-tool-model".into()],
    );
    let profile = ProviderProfile {
        name: "local".into(),
        provider_type: ProviderType::OpenAiCompatible,
        api_protocol: ApiProtocol::OpenAiCompletions,
        base_url: server.base_url(),
        credential: CredentialRef::Env {
            var: "TEST_KEY".into(),
        },
        models: vec!["custom-tool-model".into()],
        default_model: "custom-tool-model".into(),
        edit_tool: Default::default(),
        new_run_backend: None,
        backend_explicit: false,
        sdk_setup: None,
    };
    let router = Router::new(
        vec![profile.clone()],
        &config::RoutingConfig::default(),
        catalog,
    )
    .expect("valid router");
    let client =
        OpenAiCompatibleClient::new(server.base_url(), "local", Duration::from_secs(5), None)
            .expect("HTTP client");
    let model = RoutedModel::new(
        ComposedProviders {
            router,
            providers: BTreeMap::from([(
                "local".into(),
                ComposedProvider {
                    profile,
                    client: Arc::new(client),
                    auth: ProviderAuth::new("test-key"),
                    subscription: None,
                },
            )]),
        },
        config::AgentsConfig::default(),
    );

    // When: the real composition adapter sends a request with a tool definition.
    model
        .complete(
            &AgentInvocationContext {
                summary_stage: Default::default(),
                sdk_boundary: None,
                model_system_destination: None,
                review_basis: None,
                btw: None,
                attempts: None,
                turn: None,
                category: None,
                run_id: "unknown-tools".into(),
                model_preference: Some(ModelPreference {
                    profile: "local".into(),
                    model: Some("custom-tool-model".into()),
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }),
                purpose: Default::default(),
                cache_observation: None,
            },
            Role::Worker,
            &[],
            &[ToolSpec {
                description_overridden: false,
                codex_nullable_closed_v1: false,
                name: "read".into(),
                description: String::new(),
                input_schema: json!({"type": "object"}),
            }],
        )
        .await
        .expect("completion succeeds");

    // Then: tools survive catalog uncertainty all the way to the HTTP body.
    let recorded = server.recorded_requests();
    assert_eq!(recorded[0].method, "GET");
    assert_eq!(recorded[0].path, "/v1/models");
    let requests: Vec<_> = recorded
        .iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .collect();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty()),
        "catalog-unknown model must receive a non-empty tools array: {}",
        requests[0].body
    );
    assert_eq!(requests[0].body["tools"][0]["function"]["name"], "read");
}

/// The history the model saw on the turn after a call to `name` that nothing offers.
async fn observed_after_call(name: &str, input: serde_json::Value) -> Vec<providers::Message> {
    let bus = Arc::new(event_bus::EventBus::new(1024));
    let dir = tempfile::tempdir().unwrap();
    let config = config::Config::default();
    let executor = tools::ToolExecutor::new(bus.clone());
    let model = Arc::new(crate::support::ScriptedModel::new(
        [
            crate::support::tool_response("call-1", name, input),
            crate::support::text_response("done", providers::FinishReason::Stop),
        ]
        .into_iter()
        .map(Ok),
    ));
    let composed = runtime::compose_runtime(runtime::RuntimeComposition {
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(dir.path().join("empty-user-config")),
        config: &config,
        executor: Arc::new(executor),
        bus,
        credential_store: Arc::new(
            sandbox::credential::FileCredentialStore::open(dir.path()).unwrap(),
        ),
        env: Arc::new(routing::MapEnv::default()),
        model_source: runtime::ModelSource::Fixed(model.clone()),
        workspace: None,
    })
    .unwrap();
    let run = composed.runtime.delegate_background(
        Role::Worker,
        "unknown".into(),
        runtime::RunConfig::default(),
    );
    let phase = composed.runtime.wait(run).await.unwrap();
    assert_eq!(phase, event_bus::AgentRunPhase::Done);
    model.observed().await.remove(1)
}

// Given: no video tool is offered, so nothing declares the reserved names
// When: a provider returns an ordinary call named like a reserved video item
// Then: it is an unknown tool like any other: the run goes on and the next request carries
// the same ordinary call and result pair, apart from the name
#[tokio::test]
async fn a_call_named_like_a_reserved_video_item_is_an_ordinary_unknown_tool() {
    use providers::message::video::{METADATA_CALL, READ_CALL};
    let input = json!({"type": "video_read_call", "call_id": "call-1", "execution": "client"});
    let other = observed_after_call("mystery_tool", input.clone()).await;
    for name in [READ_CALL, METADATA_CALL] {
        let reserved = observed_after_call(name, input.clone()).await;
        let renamed = serde_json::to_string(&reserved)
            .unwrap()
            .replace(name, "mystery_tool");
        assert_eq!(renamed, serde_json::to_string(&other).unwrap(), "{name}");
        let result = reserved
            .iter()
            .flat_map(|message| &message.content)
            .find_map(|block| match block {
                providers::ContentBlock::ToolResult { is_error, .. } => Some(*is_error),
                _ => None,
            })
            .expect("the call is answered");
        assert!(result, "an unknown tool is answered with an error result");
    }
}
