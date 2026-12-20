//! The bundled Worker supplement for the confirmed DeepSeek v4.1 Flash IDs:
//! effective-model selection, chain fallback, and the frozen table across reloads.

use super::*;
use config::ChainEntryConfig;
use model::{CatalogCapabilities, CatalogEntry, ProviderType};

const DEEPSEEK: &str = "accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast";
const OTHER: &str = "claude-opus-4-6";
const SUPPLEMENT_PRESET: &str = "role-worker-deepseek-v4p1-flash";
const SUPPLEMENT_HEAD: &str = "When available, prefer `grep`";

fn entry(model: &str, tool_calling: bool) -> CatalogEntry {
    CatalogEntry {
        model_id: model.into(),
        provider: ProviderType::OpenAiCompatible,
        context_window: 1_000_000,
        max_output_tokens: 16_384,
        capabilities: CatalogCapabilities {
            tool_calling,
            reasoning: false,
            prompt_cache: true,
        },
        price: None,
        availability: model::Availability::Available,
        source: model::CatalogSource::ModelsDev,
        attributes_confirmed: true,
    }
}

fn system(request: &Value) -> &str {
    request["messages"][0]["content"].as_str().unwrap()
}

fn preview_system(report: &runtime::base_context::BaseContextReport) -> String {
    report
        .sections
        .iter()
        .filter(|section| section.kind.in_system_message())
        .map(|section| section.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn chat_schema(schema: &Value) -> Value {
    let mut schema = schema.clone();
    if let Some(object) = schema.as_object_mut() {
        for keyword in ["oneOf", "allOf", "anyOf", "not"] {
            object.remove(keyword);
        }
    }
    schema
}

/// The first member is confirmed `ToolCalling=Unsupported`, so the effective model
/// with tools is the second member. The supplement follows that target only.
async fn effective_target_selects_the_supplement(first: &str, second: &str, expected: usize) {
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![ScriptedResponse::text_stream("reply", second, ["done"])],
        vec![first.into(), second.into()],
    );
    let config = Config::load_standalone_text(&format!(
        r#"
        [providers.local]
        type = "openai-compatible"
        base_url = "{}"
        api_key_env = "{KEY_ENV}"
        models = [{{id = "{first}", enabled = true}}, {{id = "{second}", enabled = true}}]
        default_model = "{first}"
        [[routing.routes.first]]
        profile = "local"
        model = "{first}"
        [[routing.routes.second]]
        profile = "local"
        model = "{second}"
        [agents.worker]
        models = [{{ route = "first" }}, {{ route = "second" }}]
        [model_tool_descriptions.local."{first}"]
        working_note_read = "DeepSeek entry description"
        "#,
        mock.base_url()
    ))
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let credentials =
        Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
    let env = Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")]));
    let mut catalog = model::ModelCatalog::new();
    catalog.merge_models_dev(vec![entry(first, false), entry(second, true)]);
    let routed = runtime::compose::compose_routed_model(
        &config,
        routing::ComposeDeps {
            credential_store: credentials.clone(),
            env: env.clone(),
            event_bus: Some(bus.clone()),
            catalog,
            factory: Default::default(),
        },
        Some(test_support::model_catalog_dir()),
    )
    .unwrap();
    let live = Arc::new(runtime::compose::SwitchableModel::new(routed));
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(Arc::new(Read)).unwrap();
    let runtime = compose_runtime(RuntimeComposition {
        config: &config,
        bus: bus.clone(),
        executor: Arc::new(executor),
        credential_store: credentials,
        env,
        model_source: ModelSource::Fixed(live),
        workspace: None,
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(directory.path().to_owned()),
    })
    .unwrap()
    .runtime;
    let review = support::ReviewStorage::new();
    review.attach(&runtime);
    let preview = runtime
        .preview_base_context(runtime::base_context::BaseContextRequest::new(Role::Worker))
        .await
        .unwrap();
    assert_eq!(preview.selected_model, format!("local/{second}"));
    assert_eq!(
        preview_system(&preview).matches(SUPPLEMENT_HEAD).count(),
        expected,
        "preview supplement count"
    );
    let run = runtime.delegate_background(
        Role::Worker,
        "Use the effective model".into(),
        RunConfig::default(),
    );
    assert_eq!(runtime.wait(run).await, Ok(AgentRunPhase::Done));
    let wire = chat_requests(&mock);
    assert_eq!(wire.len(), 1);
    assert_eq!(wire[0]["model"], second, "the first member is not sent");
    assert_eq!(system(&wire[0]), preview_system(&preview));
    assert_eq!(system(&wire[0]).matches(SUPPLEMENT_HEAD).count(), expected);
    let mut projected = preview
        .tools
        .iter()
        .map(|tool| {
            json!({"type": "function", "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": chat_schema(&tool.input_schema),
            }})
        })
        .collect::<Vec<_>>();
    projected.sort_by_key(|tool| tool["function"]["name"].as_str().unwrap().to_owned());
    assert_eq!(wire[0]["tools"], json!(projected));
    let description = |name: &str| {
        wire[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == name)
            .unwrap()["function"]["description"]
            .clone()
    };
    assert_eq!(
        description("working_note_read"),
        "DeepSeek entry description",
        "the explicit description override is still selected at run start"
    );
}

#[tokio::test]
async fn effective_fireworks_target_gets_the_supplement_once_and_matches_preview() {
    effective_target_selects_the_supplement(OTHER, DEEPSEEK, 1).await;
}

#[tokio::test]
async fn unsupported_fireworks_first_member_is_skipped_without_its_supplement() {
    effective_target_selects_the_supplement_second_other().await;
}

async fn effective_target_selects_the_supplement_second_other() {
    effective_target_selects_the_supplement(DEEPSEEK, OTHER, 0).await;
}

/// Chain fallback in both directions: the supplement is part of the model-dependent
/// System slot, so only that slot changes at the switch boundary and the new prefix is
/// reused on the following turn.
async fn fallback_switches_the_supplement(
    primary: &str,
    fallback: &str,
    expected_supplement: bool,
) {
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            read(primary, 0),
            ScriptedResponse::text_stream("reply-1", primary, ["first complete"]),
            ScriptedResponse::text_stream("reply-2", primary, ["second complete"]),
            ScriptedResponse::text_stream("reply-3", fallback, ["after switch"]),
            ScriptedResponse::text_stream("reply-4", fallback, ["follow up"]),
        ],
        vec![primary.into(), fallback.into()],
    );
    let config = Config::load_standalone_text(&format!(
        r#"
        [providers.local]
        type = "openai"
        base_url = "{}"
        api_key_env = "{KEY_ENV}"
        models = [{{id = "{primary}", enabled = true}}, {{id = "{fallback}", enabled = true}}]
        default_model = "{primary}"
        [[routing.routes.primary]]
        profile = "local"
        model = "{primary}"
        [[routing.routes.fallback]]
        profile = "local"
        model = "{fallback}"
        [agents.worker]
        models = [{{ route = "primary" }}, {{ route = "fallback" }}]
        [compaction]
        context_window_tokens = 1000000
        threshold = 0.9
        summarizer = "structural"
        "#,
        mock.base_url()
    ))
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let mut events = bus.subscribe();
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(Arc::new(Read)).unwrap();
    let runtime = compose_runtime(RuntimeComposition {
        config: &config,
        bus: bus.clone(),
        executor: Arc::new(executor),
        credential_store: Arc::new(
            FileCredentialStore::open(directory.path().join("credentials")).unwrap(),
        ),
        env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
        model_source: ModelSource::Configured,
        workspace: None,
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(directory.path().to_owned()),
    })
    .unwrap()
    .runtime;
    let review = support::ReviewStorage::new();
    review.attach(&runtime);
    let authority = || RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let run = runtime
        .delegate_chat(
            "supplement-fallback",
            Role::Worker,
            "first turn".into(),
            authority(),
        )
        .unwrap();
    let mut usage = through_turn(&mut events, run).await;
    runtime.send_message(run, "second turn".into()).unwrap();
    usage.extend(through_turn(&mut events, run).await);
    assert_eq!(
        responses_requests(&mock)[2]["instructions"]
            .as_str()
            .unwrap()
            .matches(SUPPLEMENT_HEAD)
            .count(),
        usize::from(expected_supplement)
    );

    mock.fail_responses(
        0,
        3,
        mock_openai::HttpFailure {
            status: "503 Service Unavailable",
            headers: Vec::new(),
            body: json!({"error": {"message": "scripted outage"}}),
        },
    );
    runtime
        .send_message(run, "third turn falls back".into())
        .unwrap();
    usage.extend(through_turn(&mut events, run).await);
    runtime.send_message(run, "fourth turn".into()).unwrap();
    usage.extend(through_turn(&mut events, run).await);
    runtime.cancel(run).unwrap();
    runtime.wait(run).await.unwrap();

    let wire: Vec<Value> = mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/responses")
        .map(|request| request.body)
        .collect();
    // Three answered primary requests, three rejected primary attempts, two fallback requests.
    assert_eq!(wire.len(), 8);
    for request in &wire[..6] {
        assert_eq!(request["model"], primary);
    }
    for request in &wire[6..] {
        assert_eq!(request["model"], fallback);
    }
    for pair in wire[..3].windows(2) {
        assert_append_only(CacheProtocol::Codex, &pair[0], &pair[1]).unwrap();
    }
    let mut expected = wire[2].clone();
    expected["model"] = json!(fallback);
    let old = wire[2]["instructions"].as_str().unwrap();
    let supplement = format!(
        "\n\n{}",
        config::PresetStore::resolve(SUPPLEMENT_PRESET, None)
            .unwrap()
            .trim_end()
    );
    let new = if expected_supplement {
        old.replacen(&supplement, "", 1)
    } else {
        format!("{old}{supplement}")
    };
    if expected_supplement {
        assert_eq!(old.matches(SUPPLEMENT_HEAD).count(), 1);
        assert_eq!(new.matches(SUPPLEMENT_HEAD).count(), 0);
    } else {
        assert_eq!(old.matches(SUPPLEMENT_HEAD).count(), 0);
        assert_eq!(new.matches(SUPPLEMENT_HEAD).count(), 1);
    }
    expected["instructions"] = json!(new);
    assert_append_only(CacheProtocol::Codex, &expected, &wire[6]).unwrap();
    assert_append_only(CacheProtocol::Codex, &wire[6], &wire[7]).unwrap();
    assert_eq!(
        wire[2]["tools"], wire[6]["tools"],
        "tools are unchanged at the switch"
    );
    // usage: [primary turn1 req1, req2, turn2 req3, fallback req4, req5]
    assert_eq!(usage.len(), 5, "{usage:?}");
    assert!(
        usage[2].1 >= usage[1].0,
        "ordinary turn reuses the prefix: {usage:?}"
    );
    assert!(
        usage[4].1 >= usage[3].0,
        "the switched prefix is reused: {usage:?}"
    );
}

async fn through_turn(
    events: &mut event_bus::EventReceiver,
    run: runtime::RunId,
) -> Vec<(u64, u64)> {
    let mut usage = Vec::new();
    loop {
        let event = events.recv().await.unwrap();
        match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                purpose: Some(event_bus::RequestPurpose::Agent),
                ..
            }) => usage.push((*input_tokens, *cache_read_tokens)),
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) if run_id == &run.to_string() => {
                assert!(
                    !matches!(
                        to,
                        AgentRunPhase::Error | AgentRunPhase::Stopped | AgentRunPhase::Done
                    ),
                    "{reason:?}"
                );
                if *to == AgentRunPhase::Waiting {
                    return usage;
                }
            }
            _ => {}
        }
    }
}

fn responses_requests(mock: &StreamingMockOpenAi) -> Vec<Value> {
    mock.recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/responses")
        .map(|request| request.body)
        .collect()
}

async fn wait_turn(events: &mut event_bus::EventReceiver, run: runtime::RunId) {
    loop {
        let event = events.recv().await.unwrap();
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
            if *to == AgentRunPhase::Waiting {
                return;
            }
        }
    }
}

#[tokio::test]
async fn fallback_from_fireworks_removes_the_supplement_and_reuses_the_new_prefix() {
    fallback_switches_the_supplement(DEEPSEEK, OTHER, true).await;
}

#[tokio::test]
async fn fallback_to_fireworks_adds_the_supplement_and_reuses_the_new_prefix() {
    fallback_switches_the_supplement(OTHER, DEEPSEEK, false).await;
}

/// A saved run keeps the frozen supplement after the preset body changes and reloads
/// the chain away and back; a new run reads the new body.
#[tokio::test]
async fn frozen_supplement_survives_body_edits_and_chain_reloads() {
    let models = [DEEPSEEK, DEEPSEEK, OTHER, DEEPSEEK, DEEPSEEK];
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        models
            .iter()
            .enumerate()
            .map(|(i, model)| ScriptedResponse::text_stream(&format!("reply-{i}"), model, ["done"]))
            .collect(),
        vec![DEEPSEEK.into(), OTHER.into()],
    );
    let config = Config::load_standalone_text(&format!(
        r#"
        [providers.local]
        type = "openai-compatible"
        base_url = "{}"
        api_key_env = "{KEY_ENV}"
        models = [{{id = "{DEEPSEEK}", enabled = true}}, {{id = "{OTHER}", enabled = true}}]
        default_model = "{DEEPSEEK}"
        [[routing.routes.deepseek]]
        profile = "local"
        model = "{DEEPSEEK}"
        [[routing.routes.other]]
        profile = "local"
        model = "{OTHER}"
        [agents.worker]
        models = [{{ route = "deepseek" }}]
        "#,
        mock.base_url()
    ))
    .unwrap();
    let directory = tempfile::tempdir().unwrap_or_else(|_| tempfile::tempdir().unwrap());
    let presets = directory.path().join("presets");
    std::fs::create_dir(&presets).unwrap();
    std::fs::write(
        presets.join(format!("{SUPPLEMENT_PRESET}.md")),
        "SUPPLEMENT V1\n",
    )
    .unwrap();
    let credentials =
        Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
    let env = Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")]));
    let bus = Arc::new(EventBus::new(1024));
    let mut events = bus.subscribe();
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
    let live = Arc::new(runtime::compose::SwitchableModel::new(build(&config)));
    let runtime = compose_runtime(RuntimeComposition {
        config: &config,
        bus: bus.clone(),
        executor: Arc::new(ToolExecutor::new(bus.clone())),
        credential_store: credentials.clone(),
        env: env.clone(),
        model_source: ModelSource::Fixed(live.clone()),
        workspace: None,
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(directory.path().to_owned()),
    })
    .unwrap()
    .runtime;
    let review = support::ReviewStorage::new();
    review.attach(&runtime);
    let run = runtime
        .delegate_chat(
            "frozen-supplement",
            Role::Worker,
            "Start on the supplement".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    wait_turn(&mut events, run).await;

    std::fs::write(
        presets.join(format!("{SUPPLEMENT_PRESET}.md")),
        "SUPPLEMENT V2\n",
    )
    .unwrap();
    live.replace(build(&config));
    runtime
        .send_message(run, "After the body edit".into())
        .unwrap();
    wait_turn(&mut events, run).await;

    let mut only_other = config.clone();
    only_other.agents.worker.base.models = vec![ChainEntryConfig::route("other")];
    live.replace(build(&only_other));
    runtime
        .send_message(run, "Reload to another model".into())
        .unwrap();
    wait_turn(&mut events, run).await;

    live.replace(build(&config));
    runtime.send_message(run, "Reload back".into()).unwrap();
    wait_turn(&mut events, run).await;

    let fresh = runtime
        .delegate_chat(
            "fresh-supplement",
            Role::Worker,
            "Start fresh".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    wait_turn(&mut events, fresh).await;

    let wire = chat_requests(&mock);
    assert_eq!(wire.len(), models.len());
    for (request, model) in wire.iter().zip(models) {
        assert_eq!(request["model"], model);
    }
    for index in [0, 1] {
        let text = system(&wire[index]);
        assert_eq!(text.matches("SUPPLEMENT V1").count(), 1, "request {index}");
        assert!(!text.contains("SUPPLEMENT V2"));
    }
    let switched = system(&wire[2]);
    assert!(!switched.contains("SUPPLEMENT V1"));
    assert!(!switched.contains("SUPPLEMENT V2"));
    let mut expected = wire[1].clone();
    expected["model"] = json!(OTHER);
    expected["messages"][0]["content"] = json!(switched);
    assert_append_only(CacheProtocol::OpenAi, &expected, &wire[2]).unwrap();
    let back = system(&wire[3]);
    assert_eq!(back.matches("SUPPLEMENT V1").count(), 1);
    assert!(!back.contains("SUPPLEMENT V2"));
    let mut expected = wire[2].clone();
    expected["model"] = json!(DEEPSEEK);
    expected["messages"][0]["content"] = json!(back);
    assert_append_only(CacheProtocol::OpenAi, &expected, &wire[3]).unwrap();
    assert_eq!(wire[3]["tools"], wire[0]["tools"]);
    assert_eq!(system(&wire[4]).matches("SUPPLEMENT V2").count(), 1);
    assert!(!system(&wire[4]).contains("SUPPLEMENT V1"));
    assert_eq!(mock.remaining_scripts(), 0);
}

/// A run whose start candidates could not use the default freezes nothing; a later
/// reload that makes the confirmed model eligible does not add the supplement.
#[tokio::test]
async fn reload_making_the_confirmed_model_eligible_does_not_add_the_supplement() {
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::text_stream("reply-0", OTHER, ["done"]),
            ScriptedResponse::text_stream("reply-1", OTHER, ["done"]),
            ScriptedResponse::text_stream("reply-2", DEEPSEEK, ["done"]),
        ],
        vec![DEEPSEEK.into(), OTHER.into()],
    );
    let config = Config::load_standalone_text(&format!(
        r#"
        [providers.local]
        type = "openai-compatible"
        base_url = "{}"
        api_key_env = "{KEY_ENV}"
        models = [{{id = "{DEEPSEEK}", enabled = true}}, {{id = "{OTHER}", enabled = true}}]
        default_model = "{DEEPSEEK}"
        [[routing.routes.deepseek]]
        profile = "local"
        model = "{DEEPSEEK}"
        [[routing.routes.other]]
        profile = "local"
        model = "{OTHER}"
        [agents.worker]
        models = [{{ route = "other" }}]
        "#,
        mock.base_url()
    ))
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let credentials =
        Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
    let env = Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")]));
    let bus = Arc::new(EventBus::new(1024));
    let mut events = bus.subscribe();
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
    let live = Arc::new(runtime::compose::SwitchableModel::new(build(&config)));
    let runtime = compose_runtime(RuntimeComposition {
        config: &config,
        bus: bus.clone(),
        executor: Arc::new(ToolExecutor::new(bus.clone())),
        credential_store: credentials.clone(),
        env: env.clone(),
        model_source: ModelSource::Fixed(live.clone()),
        workspace: None,
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(directory.path().to_owned()),
    })
    .unwrap()
    .runtime;
    let review = support::ReviewStorage::new();
    review.attach(&runtime);
    let run = runtime
        .delegate_chat(
            "reload-eligible",
            Role::Worker,
            "Start on another model".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    wait_turn(&mut events, run).await;
    let mut eligible = config.clone();
    eligible.agents.worker.base.models = vec![ChainEntryConfig::route("deepseek")];
    live.replace(build(&eligible));
    runtime
        .send_message(run, "Reload to the confirmed model".into())
        .unwrap();
    wait_turn(&mut events, run).await;
    runtime.send_message(run, "Stay on it".into()).unwrap();
    wait_turn(&mut events, run).await;
    let wire = chat_requests(&mock);
    assert_eq!(wire.len(), 3);
    for request in &wire {
        assert!(!system(request).contains(SUPPLEMENT_HEAD));
    }
    assert_eq!(wire[2]["model"], DEEPSEEK);
    assert_eq!(system(&wire[2]), system(&wire[1]));
    assert_eq!(mock.remaining_scripts(), 0);
}
