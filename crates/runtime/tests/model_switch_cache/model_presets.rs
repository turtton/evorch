use super::*;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const A: &str = "claude-opus-4-6";
const B: &str = "gemini-3.1-pro";
const OLD_A: &str = "A original route instructions";
const OLD_B: &str = "Gemini instructions already frozen";
const NEW_A: &str = "A instructions for newly started runs";
const BASE_A: &str = "Claude family baseline, frozen";
const BASE_B: &str = "Gemini family baseline, frozen";

fn system(request: &Value) -> &str {
    request["messages"][0]["content"].as_str().unwrap()
}

async fn wait_turn(
    events: &mut event_bus::EventReceiver,
    run: runtime::RunId,
) -> Vec<event_bus::Event> {
    let mut collected = Vec::new();
    loop {
        let event = events.recv().await.unwrap();
        let mut done = false;
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = &event.kind
            && run_id == &run.to_string()
        {
            assert!(
                !matches!(
                    to,
                    AgentRunPhase::Error | AgentRunPhase::Stopped | AgentRunPhase::Done
                ),
                "{reason:?}"
            );
        }
        if let EventKind::Lifecycle(LifecycleEvent::TurnCompleted { run_id, .. }) = &event.kind {
            done = run_id == &run.to_string();
        }
        collected.push(event);
        if done {
            return collected;
        }
    }
}

#[tokio::test]
async fn reload_retargets_only_at_wire_boundaries_using_the_start_generation() {
    let models = [A, A, B, B, A, A, A, A];
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        models
            .iter()
            .enumerate()
            .map(|(i, model)| ScriptedResponse::text_stream(&format!("reply-{i}"), model, ["done"]))
            .collect(),
        vec![A.into(), B.into()],
    );
    let config = Config::load_standalone_text(&format!(
        r#"
        [providers.local]
        type = "openai-compatible"
        base_url = "{}"
        api_key_env = "{KEY_ENV}"
        models = [{{id = "{A}", enabled = true}}, {{id = "{B}", enabled = true}}]
        default_model = "{A}"
        [routing.routes]
        a = [{{ profile = "local", model = "{A}" }}]
        [agents.worker]
        models = [{{ route = "a", preset = "preset-a" }}]
        family_presets = {{ gemini = "preset-gemini" }}
    "#,
        mock.base_url()
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let presets = dir.path().join("presets");
    std::fs::create_dir(&presets).unwrap();
    std::fs::write(presets.join("preset-a.md"), OLD_A).unwrap();
    std::fs::write(presets.join("preset-gemini.md"), OLD_B).unwrap();
    std::fs::write(presets.join("family-claude.md"), BASE_A).unwrap();
    std::fs::write(presets.join("family-gemini.md"), BASE_B).unwrap();
    let credentials = Arc::new(FileCredentialStore::open(dir.path().join("credentials")).unwrap());
    let env = Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")]));
    let bus = Arc::new(EventBus::new(1024));
    let mut events = bus.subscribe();
    let model = |config: &Config| {
        runtime::compose::compose_routed_model(
            config,
            routing::ComposeDeps {
                credential_store: credentials.clone(),
                env: env.clone(),
                event_bus: Some(bus.clone()),
                catalog: model::ModelCatalog::new(),
                factory: Default::default(),
            },
            Some(test_support::model_catalog_dir()),
        )
        .unwrap()
    };
    let live = Arc::new(runtime::compose::SwitchableModel::new(model(&config)));
    let storage_config = storage::StorageConfig {
        db_path: dir.path().join("model-presets.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let runtime = compose_runtime(RuntimeComposition {
        config: &config,
        bus: bus.clone(),
        executor: Arc::new(ToolExecutor::new(bus.clone())),
        credential_store: credentials.clone(),
        env: env.clone(),
        model_source: ModelSource::Fixed(live.clone()),
        workspace: None,
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(dir.path().to_owned()),
    })
    .unwrap()
    .runtime
    .with_run_store(runtime::RunStore::open(&storage_config, storage.handle()).unwrap());
    let authority = RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let preview = runtime
        .preview_base_context(runtime::base_context::BaseContextRequest::new(Role::Worker))
        .await
        .unwrap();
    let preview_system = preview
        .sections
        .iter()
        .filter(|s| s.kind.in_system_message())
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(preview.sections.iter().any(|s| matches!(
        &s.source,
        runtime::base_context::ContextSource::ModelPreset { name, selection: runtime::ModelPresetSource::Entry, user_override: true }
        if name == "preset-a"
    )));
    let run = runtime
        .delegate_chat(
            "preset-source",
            Role::Worker,
            "Start".into(),
            authority.clone(),
        )
        .unwrap();
    let first_turn = wait_turn(&mut events, run).await;
    assert_eq!(system(&chat_requests(&mock)[0]), preview_system);

    std::fs::write(presets.join("preset-a.md"), NEW_A).unwrap();
    std::fs::remove_file(presets.join("preset-gemini.md")).unwrap();
    std::fs::write(presets.join("new-entry.md"), "Only for a new run on Gemini").unwrap();
    let mut edited = config.clone();
    edited.agents.worker.base.family_presets.clear();
    edited.routing.routes.insert(
        "b".into(),
        vec![config::RouteCandidateConfig {
            profile: "local".into(),
            model: Some(B.into()),
            ..Default::default()
        }],
    );
    let b = config::ChainEntryConfig {
        preset: Some("new-entry".into()),
        ..config::ChainEntryConfig::route("b")
    };
    edited.agents.worker.base.models.insert(0, b.clone());
    live.replace(model(&edited));
    runtime
        .send_message(run, "Reloaded, same pin".into())
        .unwrap();
    wait_turn(&mut events, run).await;

    edited.agents.worker.base.models = vec![b];
    live.replace(model(&edited));
    runtime
        .send_message(run, "Switch to an unknown target".into())
        .unwrap();
    let cold = wait_turn(&mut events, run).await;
    runtime.send_message(run, "Reuse Gemini".into()).unwrap();
    let warm = wait_turn(&mut events, run).await;

    edited
        .agents
        .worker
        .base
        .models
        .clone_from(&config.agents.worker.base.models);
    live.replace(model(&edited));
    let boundary = |events: &[event_bus::Event]| {
        events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::Lifecycle(LifecycleEvent::TurnCompleted {
                    run_id,
                    context_len,
                }) if run_id == &run.to_string() => Some(*context_len),
                _ => None,
            })
            .unwrap()
    };
    for (thread, context_len) in [
        ("fork-before-fallback", boundary(&first_turn)),
        ("fork-after-fallback", boundary(&warm)),
    ] {
        let fork = runtime
            .delegate_chat_seeded(
                thread,
                Role::Worker,
                "Forked".into(),
                authority.clone(),
                Some(runtime::ChatForkSeed {
                    source_run_id: run.to_string(),
                    context_len,
                }),
            )
            .unwrap();
        wait_turn(&mut events, fork).await;
    }
    runtime.send_message(run, "Return to A".into()).unwrap();
    wait_turn(&mut events, run).await;
    let new = runtime
        .delegate_chat(
            "fresh-preset",
            Role::Worker,
            "Start fresh".into(),
            authority,
        )
        .unwrap();
    wait_turn(&mut events, new).await;

    let wire = chat_requests(&mock);
    assert_eq!(wire.len(), models.len());
    for (request, model) in wire.iter().zip(models) {
        assert_eq!(request["model"], model);
    }
    assert_append_only(CacheProtocol::OpenAi, &wire[0], &wire[1]).unwrap();
    // The move to B changes the model, so its first request may be rebuilt (AGENTS.md
    // "Role-chain model switch"); its System uses B's texts frozen at run start, not the
    // reloaded ones, and the new prefix is reused.
    let switched = system(&wire[2]);
    for frozen in [BASE_B, OLD_B] {
        assert_eq!(switched.matches(frozen).count(), 1, "{switched}");
    }
    for absent in [BASE_A, OLD_A, NEW_A, "Only for a new run on Gemini"] {
        assert!(!switched.contains(absent), "{switched}");
    }
    assert_append_only(CacheProtocol::OpenAi, &wire[2], &wire[3]).unwrap();
    for request in &wire[4..6] {
        assert_eq!(system(&wire[0]), system(request));
    }
    // Returning to A is another model switch: A's texts frozen at run start come back.
    let returned = system(&wire[6]);
    for frozen in [BASE_A, OLD_A] {
        assert_eq!(returned.matches(frozen).count(), 1, "{returned}");
    }
    for absent in [BASE_B, OLD_B, NEW_A] {
        assert!(!returned.contains(absent), "{returned}");
    }
    assert_eq!(system(&wire[7]), system(&wire[0]).replacen(OLD_A, NEW_A, 1));
    let usage = |events: &[event_bus::Event]| {
        events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    input_tokens,
                    cache_read_tokens,
                    purpose: Some(event_bus::RequestPurpose::Agent),
                    ..
                }) => Some((*input_tokens, *cache_read_tokens)),
                _ => None,
            })
            .unwrap()
    };
    assert!(usage(&warm).1 >= usage(&cold).0);

    // A previously valid catalog must not hide a newly missing required file.
    std::fs::remove_file(presets.join("preset-a.md")).unwrap();
    let invalid = runtime.delegate_background(
        Role::Worker,
        "Must not be sent".into(),
        RunConfig::default(),
    );
    loop {
        let event = events.recv().await.unwrap();
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = event.kind
            && run_id == invalid.to_string()
            && matches!(
                to,
                AgentRunPhase::Error | AgentRunPhase::Stopped | AgentRunPhase::Done
            )
        {
            assert_eq!(to, AgentRunPhase::Error);
            assert!(reason.unwrap().contains("agents.worker.models[0].preset"));
            assert_eq!(chat_requests(&mock).len(), models.len());
            break;
        }
    }
}

#[tokio::test]
async fn credential_in_unselected_preset_rejects_before_persisting_or_sending() {
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(Vec::new(), vec![A.into()]);
    let config = Config::load_standalone_text(&format!(
        r#"
        [providers.local]
        type = "openai-compatible"
        base_url = "{}"
        api_key_env = "{KEY_ENV}"
        models = ["{A}", "{B}"]
        default_model = "{A}"
        [routing.routes]
        first = [{{ profile = "local", model = "{A}" }}]
        reserve = [{{ profile = "local", model = "{B}" }}]
        [agents.worker]
        models = [{{ route = "first" }}, {{ route = "reserve", preset = "reserve" }}]
        "#,
        mock.base_url()
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let presets = dir.path().join("presets");
    std::fs::create_dir(&presets).unwrap();
    let synthetic_credential = ["sk", "-", &"a".repeat(48)].concat();
    let body = format!("Fallback only. Credential: {synthetic_credential}");
    std::fs::write(presets.join("reserve.md"), &body).unwrap();
    let storage_config = storage::StorageConfig {
        db_path: dir.path().join("model-presets.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let runtime = compose_runtime(RuntimeComposition {
        config: &config,
        bus: bus.clone(),
        executor: Arc::new(ToolExecutor::new(bus.clone())),
        credential_store: Arc::new(
            FileCredentialStore::open(dir.path().join("credentials")).unwrap(),
        ),
        env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
        model_source: ModelSource::Configured,
        workspace: None,
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(dir.path().to_owned()),
    })
    .unwrap()
    .runtime
    .with_run_store(runtime::RunStore::open(&storage_config, storage.handle()).unwrap());
    let run = runtime.delegate_background(
        Role::Worker,
        "Must not be sent".into(),
        RunConfig::default(),
    );
    let (phase, reason) = loop {
        let event = events.recv().await.unwrap();
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = event.kind
            && run_id == run.to_string()
            && matches!(
                to,
                AgentRunPhase::Error | AgentRunPhase::Stopped | AgentRunPhase::Done
            )
        {
            break (to, reason);
        }
    };
    assert_eq!(phase, AgentRunPhase::Error);
    let reason = reason.unwrap();
    assert!(reason.contains("frozen model presets contain secret material"));
    assert!(!reason.contains(&synthetic_credential));
    assert!(!reason.contains("Fallback only."));
    assert!(chat_requests(&mock).is_empty());
    if let Some(record) = runtime
        .with_storage_reader(|db| db.run_context(&run.to_string()))
        .unwrap()
        .unwrap()
    {
        // Terminal error bookkeeping may save a descriptor, but never the
        // rejected table or its content.
        assert!(!record.config_json.contains("model_system"));
        assert!(!record.config_json.contains(&synthetic_credential));
        assert!(!record.config_json.contains("Fallback only."));
    }
}

#[tokio::test]
async fn anthropic_system_transitions_to_responses_instructions_then_reuses_prefix() {
    const GPT: &str = "gpt-6.2-sol";
    let claude = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": [{"id": A}], "has_more": false})),
        )
        .mount(&claude)
        .await;
    let sse = [
        json!({"type":"message_start","message":{"id":"msg-a","type":"message","role":"assistant","model":A,"content":[],"usage":{"input_tokens":100,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Done on Claude"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ].iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect::<String>();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .expect(1)
        .mount(&claude)
        .await;
    let responses = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        ["one", "two"]
            .into_iter()
            .map(|id| ScriptedResponse::text_stream(id, GPT, ["Done on GPT"]))
            .collect(),
        vec![GPT.into()],
    );
    let cfg = Config::load_standalone_text(&format!(
        r#"
        [providers.claude]
        type = "anthropic"
        base_url = "{}"
        api_key_env = "{KEY_ENV}"
        models = [{{id = "{A}", enabled = true}}]
        default_model = "{A}"
        [providers.gpt]
        type = "openai"
        base_url = "{}"
        api_key_env = "{KEY_ENV}"
        edit_tool = "edit"
        models = [{{id = "{GPT}", enabled = true}}]
        default_model = "{GPT}"
        [routing.routes]
        a = [{{ profile = "claude" }}]
        b = [{{ profile = "gpt" }}]
        [agents.worker]
        models = [{{ route = "a" }}]
    "#,
        claude.uri(),
        responses.base_url()
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let presets = dir.path().join("presets");
    std::fs::create_dir(&presets).unwrap();
    std::fs::write(presets.join("family-claude.md"), BASE_A).unwrap();
    std::fs::write(presets.join("family-gpt.md"), "GPT family baseline, frozen").unwrap();
    let storage_config = storage::StorageConfig {
        db_path: dir.path().join("cross-protocol.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let credentials = Arc::new(FileCredentialStore::open(dir.path().join("credentials")).unwrap());
    let env = Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")]));
    let build = |cfg: &Config| {
        runtime::compose::compose_routed_model(
            cfg,
            routing::ComposeDeps {
                credential_store: credentials.clone(),
                env: env.clone(),
                event_bus: Some(bus.clone()),
                catalog: model::ModelCatalog::new(),
                factory: Default::default(),
            },
            Some(test_support::model_catalog_dir()),
        )
        .unwrap()
    };
    let live = Arc::new(runtime::compose::SwitchableModel::new(build(&cfg)));
    let runtime = compose_runtime(RuntimeComposition {
        config: &cfg,
        bus: bus.clone(),
        executor: Arc::new(ToolExecutor::new(bus.clone())),
        credential_store: credentials.clone(),
        env: env.clone(),
        model_source: ModelSource::Fixed(live.clone()),
        workspace: None,
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(dir.path().to_owned()),
    })
    .unwrap()
    .runtime
    .with_run_store(runtime::RunStore::open(&storage_config, storage.handle()).unwrap());
    let run = runtime
        .delegate_chat(
            "cross-protocol",
            Role::Worker,
            "Start on Claude".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    wait_turn(&mut events, run).await;
    let mut cfg = cfg;
    cfg.agents.worker.base.models = vec![config::ChainEntryConfig::route("b")];
    live.replace(build(&cfg));
    runtime.send_message(run, "Switch to GPT".into()).unwrap();
    let first = wait_turn(&mut events, run).await;
    runtime
        .send_message(run, "Continue with GPT".into())
        .unwrap();
    let next = wait_turn(&mut events, run).await;

    let claude_requests = claude.received_requests().await.unwrap();
    let first_claude = claude_requests
        .iter()
        .find(|request| request.url.path() == "/v1/messages")
        .unwrap();
    let wire: Value = serde_json::from_slice(&first_claude.body).unwrap();
    let old_system = wire["system"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["text"].as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n\n");
    assert_eq!(old_system.matches(BASE_A).count(), 1);
    let wire: Vec<Value> = responses
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/responses")
        .map(|request| request.body)
        .collect();
    assert_eq!(wire.len(), 2);
    // Another provider and model: the first GPT request may be rebuilt (AGENTS.md "Role-chain
    // model switch"); it carries the GPT family baseline frozen at run start, not Claude's.
    let instructions = wire[0]["instructions"].as_str().unwrap();
    assert_eq!(
        instructions.matches("GPT family baseline, frozen").count(),
        1
    );
    assert!(!instructions.contains(BASE_A));
    assert_append_only(CacheProtocol::Codex, &wire[0], &wire[1]).unwrap();
    let usage = |events: &[event_bus::Event]| {
        events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    input_tokens,
                    cache_read_tokens,
                    model,
                    ..
                }) if model == GPT => Some((*input_tokens, *cache_read_tokens)),
                _ => None,
            })
            .unwrap()
    };
    assert!(usage(&first).0 > 0);
    assert!(usage(&next).1 >= usage(&first).0);
}
