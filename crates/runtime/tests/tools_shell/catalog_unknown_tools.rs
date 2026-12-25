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
        reasoning_replay: Default::default(),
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
                video_history: Default::default(),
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

/// What one real run did after its model answered with a call to a tool nothing offers.
struct CallOutcome {
    phase: event_bus::AgentRunPhase,
    /// The reason the run's state change to its end carried.
    reason: Option<String>,
    tools_started: usize,
    /// The `messages` of every Chat Completions HTTP body the run sent.
    bodies: Vec<serde_json::Value>,
}

/// Runs one real run over the Chat Completions HTTP path (no declaration anywhere) whose model
/// answers with a call to `name` and then, if it is asked again, with a final text.
async fn run_after_call(name: &str) -> CallOutcome {
    let server = StreamingMockOpenAi::spawn_with_models(
        vec![
            ScriptedResponse::tool_call(
                "first",
                "unknown-model",
                0,
                "call-1",
                name,
                [r#"{"type":"video_read_call","execution":"client"}"#],
            ),
            ScriptedResponse::text_stream("second", "unknown-model", ["done"]),
        ],
        WriteMode::default(),
        vec!["unknown-model".into()],
    );
    let profile = ProviderProfile {
        name: "local".into(),
        provider_type: ProviderType::OpenAiCompatible,
        api_protocol: ApiProtocol::OpenAiCompletions,
        base_url: server.base_url(),
        credential: CredentialRef::Env {
            var: "TEST_KEY".into(),
        },
        models: vec!["unknown-model".into()],
        default_model: "unknown-model".into(),
        reasoning_replay: Default::default(),
        edit_tool: Default::default(),
        new_run_backend: None,
        backend_explicit: false,
        sdk_setup: None,
    };
    let router = Router::new(
        vec![profile.clone()],
        &config::RoutingConfig::default(),
        ModelCatalog::new(),
    )
    .expect("valid router");
    let client =
        OpenAiCompatibleClient::new(server.base_url(), "local", Duration::from_secs(5), None)
            .expect("HTTP client");
    let model = Arc::new(RoutedModel::new(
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
    ));

    let bus = Arc::new(event_bus::EventBus::new(1024));
    let mut events = bus.subscribe();
    let dir = tempfile::tempdir().unwrap();
    let config = config::Config::default();
    let composed = runtime::compose_runtime(runtime::RuntimeComposition {
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(dir.path().join("empty-user-config")),
        config: &config,
        executor: Arc::new(tools::ToolExecutor::new(bus.clone())),
        bus,
        credential_store: Arc::new(
            sandbox::credential::FileCredentialStore::open(dir.path()).unwrap(),
        ),
        env: Arc::new(routing::MapEnv::default()),
        model_source: runtime::ModelSource::Fixed(model),
        workspace: None,
    })
    .unwrap();
    let run = composed.runtime.delegate_background(
        Role::Worker,
        "unknown".into(),
        runtime::RunConfig {
            model_preference: Some(ModelPreference {
                profile: "local".into(),
                model: Some("unknown-model".into()),
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            }),
            ..Default::default()
        },
    );
    let phase = composed.runtime.wait(run).await.unwrap();
    let reason;
    let mut tools_started = 0;
    // The events up to the run's end are buffered for the subscription made before it ran.
    loop {
        match events.recv().await.unwrap().kind {
            event_bus::EventKind::Tool(event_bus::ToolEvent::ToolStarted { .. }) => {
                tools_started += 1;
            }
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                to,
                reason: why,
                ..
            }) if to == phase => {
                reason = why;
                break;
            }
            _ => {}
        }
    }
    let bodies = server
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .map(|request| request.body)
        .collect();
    CallOutcome {
        phase,
        reason,
        tools_started,
        bodies,
    }
}

/// The history the model saw on the turn after a call to `name` that nothing offers.
async fn follow_up_messages_after_call(name: &str) -> Vec<serde_json::Value> {
    let outcome = run_after_call(name).await;
    assert_eq!(outcome.phase, event_bus::AgentRunPhase::Done);
    assert_eq!(
        outcome.bodies.len(),
        2,
        "the run goes on after the unknown call"
    );
    assert!(
        outcome.bodies[1]
            .get("tools")
            .is_none_or(|tools| { !serde_json::to_string(tools).unwrap().contains("video_read") }),
        "nothing declares a video tool: {}",
        outcome.bodies[1]
    );
    outcome.bodies[1]["messages"].as_array().unwrap().clone()
}

/// The call, its id and its result of the follow-up body, with the tool name.
fn call_and_result(messages: &[serde_json::Value]) -> (String, String, String, String) {
    let call = messages
        .iter()
        .find_map(|message| message["tool_calls"].get(0))
        .expect("the follow-up body carries the call");
    let result = messages
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("the follow-up body carries the result");
    (
        call["function"]["name"].as_str().unwrap().to_owned(),
        call["id"].as_str().unwrap().to_owned(),
        result["tool_call_id"].as_str().unwrap().to_owned(),
        result["content"].as_str().unwrap().to_owned(),
    )
}

// Given: no video tool is offered, so nothing declares the reserved names
// When: a Chat Completions answer returns a call named like a reserved video item
// Then: an ordinary unknown tool still goes on with its result; a reserved name is refused
// before it joins the history: the run ends in the error state, nothing runs, no request
// follows, and the reason says why
#[tokio::test]
async fn a_call_named_like_a_reserved_video_item_is_refused_without_a_declaration() {
    use providers::message::video::{METADATA_CALL, READ_CALL};
    let other = call_and_result(&follow_up_messages_after_call("mystery_tool").await);
    assert_eq!(other.0, "mystery_tool");
    for name in [READ_CALL, METADATA_CALL] {
        let outcome = run_after_call(name).await;
        assert_eq!(outcome.phase, event_bus::AgentRunPhase::Error, "{name}");
        let reason = outcome.reason.expect("the error carries its reason");
        assert!(
            reason.starts_with("video_read: unauthorized call_id=call-1"),
            "{name}: {reason}"
        );
        assert_eq!(outcome.bodies.len(), 1, "{name}: no follow-up request");
        assert_eq!(outcome.tools_started, 0, "{name}: nothing ran");
    }
}
