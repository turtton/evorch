use crate::support;

use std::sync::Arc;
use std::time::Duration;

use config::{Config, LoadOptions};
use event_bus::{AgentRunPhase, EventBus, EventKind, MessageEvent, ProviderEvent, ToolEvent};
use routing::MapEnv;
use runtime::{
    AgentInvocationContext, AgentModel, CompositionError, ModelPreference, ModelSource, Role,
    RunConfig, RuntimeComposition, compose_runtime,
};
use sandbox::DirectSandbox;
use sandbox::credential::{CredentialStore, FileCredentialStore};
use serde_json::json;
use tools::ToolExecutor;

use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use support::drain_events;

const KEY_ENV: &str = "EVORCH_TEST_KEY_COMPOSITION_E2E";
const KEY: &str = "composition-e2e-key";
const MODEL: &str = "gpt-4o";

#[tokio::test]
async fn preferred_unknown_model_preserves_tools_on_the_wire() {
    // Given: a discovered model selected explicitly through the real HTTP adapter.
    let directory = tempfile::tempdir().expect("project");
    let mock = StreamingMockOpenAi::spawn(vec![openai_text_response("done")]);
    let mut config = load_config(directory.path(), &mock.base_url());
    let profile = config.providers.get_mut("local").expect("profile");
    profile.default_model = "unknown".into();
    profile.models = vec![config::types::provider::ModelEntryConfig::enabled(
        "unknown",
    )];
    let model = runtime::compose::compose_routed_model(
        &config,
        routing::ComposeDeps {
            credential_store: credential_store(directory.path()),
            event_bus: None,
            env: Arc::new(MapEnv::from_iter([(KEY_ENV, KEY)])),
            catalog: model::ModelCatalog::new(),
            factory: routing::factory::FactoryOptions::default(),
        },
        Some(test_support::model_catalog_dir()),
    )
    .expect("composition");
    // When: sending through the streaming provider surface with tools requested.
    model
        .complete_streaming(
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
                run_id: "wire".into(),
                model_preference: Some(ModelPreference {
                    profile: "local".into(),
                    model: None,
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }),
                purpose: Default::default(),
                cache_observation: None,
            },
            Role::Worker,
            &[],
            &[providers::ToolSpec {
                description_overridden: false,
                codex_nullable_closed_v1: false,
                name: "read".into(),
                description: String::new(),
                input_schema: json!({"type": "object"}),
            }],
            &EventBus::new(32),
        )
        .await
        .expect("text-only completion");
    // Then: the serialized provider request preserves the requested tool.
    let recorded = mock.recorded_requests();
    assert_eq!(recorded[0].path, "/v1/models");
    let requests: Vec<_> = recorded
        .iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .collect();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["model"], "unknown");
    assert_eq!(requests[0].body["tools"][0]["function"]["name"], "read");
}

fn openai_tool_response(id: &str, name: &str, arguments: serde_json::Value) -> ScriptedResponse {
    ScriptedResponse::tool_call(id, MODEL, 0, id, name, [arguments.to_string()]).with_usage(1, 1)
}

fn openai_text_response(text: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream("text", MODEL, [text]).with_usage(1, 1)
}

fn load_config(root: &std::path::Path, base_url: &str) -> Config {
    std::fs::create_dir_all(root.join(config::PROJECT_CONFIG_DIR)).expect("config directory");
    std::fs::write(
        config::project_main_config_path(root),
        format!(
            r#"[providers.local]
type = "openai-compatible"
base_url = "{base_url}"
api_key_env = "{KEY_ENV}"
models = ["{MODEL}"]
default_model = "{MODEL}"
[[routing.routes.worker]]
profile = "local"
[[routing.routes.orchestrator]]
profile = "local"
"#
        ),
    )
    .expect("write config");
    Config::load(&LoadOptions {
        project_dir: Some(root.to_path_buf()),
        user_config_dir: Some(root.join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..LoadOptions::default()
    })
    .expect("load config")
}

fn credential_store(root: &std::path::Path) -> Arc<dyn CredentialStore> {
    Arc::new(FileCredentialStore::open(root.join("credentials")).expect("credential store"))
}

fn composition<'a>(
    config: &'a Config,
    bus: Arc<EventBus>,
    root: &std::path::Path,
    env: MapEnv,
) -> RuntimeComposition<'a> {
    let executor = Arc::new(ToolExecutor::with_standard_tools(
        Arc::clone(&bus),
        Arc::new(DirectSandbox::new_unchecked()),
    ));
    RuntimeComposition {
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(root.join("empty-user-config")),
        config,
        bus,
        executor,
        credential_store: credential_store(root),
        env: Arc::new(env),
        model_source: ModelSource::Configured,
        workspace: None,
    }
}

// Given: sugar provider config、MapEnv credential、4 応答の local OpenAI mock
// When: Orchestrator が blocking delegate で Worker を起動し Worker が edit する
// Then: 両 run、result、provider/tool events、disk、全 wire request が同じ composition を通る
// catalog 接続後は各 provider request の messages[0] が system role、ユーザープロンプトは messages[1]。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_runtime_runs_blocking_delegate_and_worker_edit_end_to_end() {
    let directory = tempfile::tempdir().expect("project directory");
    let edited = directory.path().join("worker-output.txt");
    let mock = StreamingMockOpenAi::spawn_with_models(
        vec![
            openai_tool_response(
                "delegate-1",
                "delegate",
                json!({"target": {"role": "worker"}, "prompt": "WORKER-EDIT" }),
            ),
            openai_tool_response(
                "edit-1",
                "write",
                json!({ "path": edited, "content": "written by worker" }),
            ),
            openai_text_response("worker final text"),
            openai_text_response("orchestrator final text"),
        ],
        mock_openai::WriteMode::default(),
        vec![MODEL.into()],
    );
    let config = load_config(directory.path(), &mock.base_url());
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let composed = compose_runtime(composition(
        &config,
        Arc::clone(&bus),
        directory.path(),
        MapEnv::from_iter([(KEY_ENV, KEY)]),
    ))
    .expect("configured runtime");

    let root = composed.runtime.delegate_background(
        Role::Orchestrator,
        "ORCHESTRATOR-DELEGATE".to_string(),
        RunConfig::default(),
    );
    let root_phase = tokio::time::timeout(Duration::from_secs(30), composed.runtime.wait(root))
        .await
        .expect("root timeout")
        .expect("root exists");

    assert_eq!(root_phase, AgentRunPhase::Done);
    let agents = composed.runtime.list_agents();
    let worker = agents
        .iter()
        .find(|agent| agent.role_name == Role::Worker.name())
        .expect("worker run");
    assert_eq!(worker.phase, AgentRunPhase::Done);
    assert_eq!(
        composed.runtime.run_result(worker.run_id),
        Ok(Some("worker final text".to_string()))
    );
    assert_eq!(
        std::fs::read_to_string(&edited).expect("edited file"),
        "written by worker"
    );

    let drained = drain_events(&mut events).await;
    assert!(drained.iter().any(|event| matches!(
        &event.kind,
        EventKind::Provider(ProviderEvent::RequestCompleted { profile, .. })
            if profile.as_deref() == Some("local")
    )));
    assert!(drained.iter().any(|event| matches!(
        &event.kind,
        EventKind::Tool(ToolEvent::ToolCompleted { tool_name, is_error: false, .. })
            if tool_name == "write"
    )));
    let message_deltas = drained
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Message(MessageEvent::MessageDelta { delta, run_id }) => {
                Some((delta.as_str(), run_id.clone()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        message_deltas.contains(&("worker final text", Some(worker.run_id.to_string()))),
        "worker attribution missing: {message_deltas:?}"
    );
    assert!(message_deltas.contains(&("orchestrator final text", Some(root.to_string()))));

    let recorded = mock.recorded_requests();
    assert_eq!(recorded[0].path, "/v1/models");
    let requests: Vec<_> = recorded
        .iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .collect();
    assert_eq!(requests.len(), 4);
    let initial_prompts = requests
        .iter()
        .map(|request| {
            assert_eq!(request.body["messages"][0]["role"], "system");
            request.body["messages"][1]["content"].as_str()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        initial_prompts,
        [
            Some("ORCHESTRATOR-DELEGATE"),
            Some("WORKER-EDIT"),
            Some("WORKER-EDIT"),
            Some("ORCHESTRATOR-DELEGATE")
        ]
    );
    for request in requests {
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer composition-e2e-key")
        );
        assert_eq!(request.body["model"], MODEL);
        assert!(request.stream);
        assert_eq!(request.body["stream"], true);
    }
}

// Given: 同じ sugar provider config と credential を含まない MapEnv
// When: configured runtime を compose する
// Then: run 開始前に MissingCredential で失敗し mock request は 0 件のまま
#[test]
fn configured_runtime_fails_before_run_when_credential_is_missing() {
    let directory = tempfile::tempdir().expect("project directory");
    let mock = StreamingMockOpenAi::spawn(Vec::new());
    let config = load_config(directory.path(), &mock.base_url());
    let bus = Arc::new(EventBus::new(32));

    let error = match compose_runtime(composition(
        &config,
        bus,
        directory.path(),
        MapEnv::default(),
    )) {
        Ok(_) => panic!("missing credential must fail"),
        Err(error) => error,
    };

    assert!(matches!(
        error,
        CompositionError::Routing(routing::RoutingError::MissingCredential { profile, var })
            if profile == "local" && var == KEY_ENV
    ));
    assert!(mock.recorded_requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_worker_model_carries_two_chat_turns_without_routes() {
    let directory = tempfile::tempdir().unwrap();
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            openai_text_response("What would you like to try?"),
            openai_text_response("Let's start with an example."),
        ],
        vec![MODEL.into()],
    );
    let mut config = load_config(directory.path(), &mock.base_url());
    config.routing.routes.clear();
    let bus = Arc::new(EventBus::new(128));
    let composed = compose_runtime(composition(
        &config,
        bus.clone(),
        directory.path(),
        MapEnv::from_iter([(KEY_ENV, KEY)]),
    ))
    .unwrap();
    let mut events = bus.subscribe();
    let runtime = &composed.runtime;
    let storage = support::ReviewStorage::new();
    storage.attach(runtime);
    let run = runtime
        .delegate_chat(
            "explicit-model-chat",
            Role::Worker,
            "Help me set up evorch".into(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                model_preference: Some(ModelPreference {
                    profile: "local".into(),
                    model: Some(MODEL.into()),
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }),
                ..Default::default()
            },
        )
        .unwrap();
    for turn in 0..2 {
        loop {
            let event = tokio::select! {
                result = runtime.wait(run) => panic!("conversation ended before turn {turn}: {result:?}"),
                event = events.recv() => event.unwrap(),
            };
            if let EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) = event.kind
                && run_id == run.to_string()
            {
                if to == AgentRunPhase::Waiting {
                    break;
                }
                assert!(
                    !matches!(
                        to,
                        AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                    ),
                    "{to:?}: {reason:?}"
                );
            }
        }
        if turn == 0 {
            runtime.send_message(run, "A short example".into()).unwrap();
        }
    }
    runtime.cancel(run).unwrap();
    runtime.wait(run).await.unwrap();
    let requests: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .map(|request| request.body)
        .collect();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|body| body["model"] == MODEL));
    let first = requests[0]["messages"].as_array().unwrap();
    let second = requests[1]["messages"].as_array().unwrap();
    assert!(second.starts_with(first));
    assert_eq!(
        second[first.len()]["content"],
        "What would you like to try?"
    );
    assert_eq!(second[first.len() + 1]["content"], "A short example");
}
