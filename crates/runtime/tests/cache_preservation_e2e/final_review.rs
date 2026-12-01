use super::*;
use config::{ChainEntryConfig, types::provider::ModelEntryConfig};
use runtime::{AgentModel, RoutePinRecord, compose::compose_routed_model};

const OPPOSING_MODEL: &str = "opposing-model";

fn worker() -> ScriptedResponse {
    call(
        "implement",
        "delegate",
        json!({"target":{"role":"worker","category":"wide"},"prompt":"Implement it"}),
    )
}

fn review() -> ScriptedResponse {
    call(
        "final-review",
        "delegate",
        json!({"target":{"role":"reviewer"},"review_of":"run-2","prompt":"Review the implementation"}),
    )
}

fn opposing_route(config: &mut Config, mock: &StreamingMockOpenAi) {
    let mut profile = config.providers["local"].clone();
    profile.base_url = mock.base_url();
    profile.default_model = OPPOSING_MODEL.into();
    profile.models = vec![ModelEntryConfig::enabled(OPPOSING_MODEL)];
    config.providers.insert("opposing".into(), profile);
    let mut route = config.routing.routes["reviewer"].clone();
    route[0].profile = "opposing".into();
    config.routing.routes.insert("opposing".into(), route);
}

fn review_models(config: &mut Config, models: Vec<ChainEntryConfig>) {
    config
        .agents
        .worker
        .categories
        .entry("wide".into())
        .or_default()
        .review_models = models;
}

#[tokio::test]
async fn answering_a_completed_final_reviewer_preserves_its_model_and_wire_prefix() {
    let read = Arc::new(GatedRead {
        started: Notify::new(),
        release: Notify::new(),
        child_started: Notify::new(),
    });
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::tool_call(
                "question",
                OPPOSING_MODEL,
                0,
                "question",
                "ask_user",
                [json!({"questions":[{"title":"Which scope?","blocking":false}]}).to_string()],
            ),
            ScriptedResponse::text_stream(
                "verdict",
                OPPOSING_MODEL,
                ["Reviewed what was in scope"],
            ),
            ScriptedResponse::text_stream(
                "follow-up",
                OPPOSING_MODEL,
                ["Reviewed with the late answer"],
            ),
        ],
        vec![OPPOSING_MODEL.into()],
    );
    let mut h = harness_with_read(
        vec![
            worker(),
            text_response("Implementation complete"),
            review(),
            read_response(1),
        ],
        1_000_000,
        read.clone(),
    );
    let project = h._directory.path();
    let mut config = Config::load(&LoadOptions {
        project_dir: Some(project.into()),
        user_config_dir: Some(project.join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    opposing_route(&mut config, &mock);
    review_models(
        &mut config,
        vec![
            ChainEntryConfig::with_effort("opposing", "medium"),
            ChainEntryConfig::with_effort("reviewer", "low"),
        ],
    );
    let project_model = compose_routed_model(
        &config,
        routing::ComposeDeps {
            credential_store: Arc::new(
                FileCredentialStore::open(project.join("project-credentials")).unwrap(),
            ),
            env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
            event_bus: Some(h.runtime.event_bus()),
            catalog: model::ModelCatalog::new(),
            factory: Default::default(),
        },
        Some(test_support::model_catalog_dir()),
    )
    .unwrap();
    h.runtime = h.runtime.with_project_models(Arc::new({
        let project_model = project_model.clone();
        move |_| Some(project_model.clone())
    }));
    let disk = storage::StorageConfig {
        db_path: project.join("late-review.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(disk.clone()).unwrap();
    h.runtime = h
        .runtime
        .with_run_store(runtime::RunStore::open(&disk, storage.handle()).unwrap());
    let parent = h.runtime.delegate_background(
        Role::Orchestrator,
        "Coordinate implementation and review".into(),
        RunConfig {
            project_root: Some(project.into()),
            ..Default::default()
        },
    );
    let reviewer = RunId::new(3);
    read.child_started.notified().await;
    let mut events = through_phase(&mut h.receiver, reviewer, AgentRunPhase::Done).await;
    let question = h.runtime.user_answers(reviewer).unwrap().remove(0);
    assert!(!question.blocking);
    let rid = reviewer.to_string();
    let pins = project_model.route_pins(&rid);
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].profile, "opposing");
    // Make the in-memory pin disagree with the saved pin, so restoring it
    // against the runtime default instead of the project model fails the test.
    project_model.restore_route_pins(
        &rid,
        &[RoutePinRecord {
            chain: pins[0].chain.clone(),
            position: 1,
            profile: "local".into(),
            model: MODEL.into(),
            attributes: Default::default(),
        }],
    );
    assert_eq!(project_model.route_pins(&rid)[0].position, 1);
    h.runtime
        .answer_subagent_question(parent, &question.id, "Use scope A")
        .await
        .unwrap();
    events.extend(through_phase(&mut h.receiver, reviewer, AgentRunPhase::Done).await);
    assert_eq!(project_model.route_pins(&rid), pins);

    let wires: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .map(|request| request.body)
        .collect();
    assert_eq!(wires.len(), 3);
    assert_eq!(chat_requests(&h).len(), 4);
    for request in &wires {
        assert_eq!(request["model"], OPPOSING_MODEL);
        assert_eq!(request["reasoning_effort"], "medium");
    }
    assert_append_only(CacheProtocol::OpenAi, &wires[1], &wires[2]).unwrap();
    let wire = wires[2].to_string();
    assert_eq!(wire.matches("[parent-answer id=").count(), 1);
    assert!(wire.contains("Use scope A"));
    let usage = completed_requests(&events, reviewer);
    assert_eq!(usage.len(), 3);
    assert!(usage[1].0 > 0 && usage[2].1 >= usage[1].0, "{usage:?}");
    h.runtime.cancel(parent).unwrap();
    assert_eq!(h.runtime.wait(parent).await.unwrap(), AgentRunPhase::Error);
}

#[tokio::test]
async fn final_review_without_candidates_is_refused_before_spawning() {
    unavailable_candidates(false).await;
}

#[tokio::test]
async fn final_review_exhaustion_does_not_try_the_ordinary_reviewer_route() {
    unavailable_candidates(true).await;
}

async fn unavailable_candidates(configured: bool) {
    let unavailable = StreamingMockOpenAi::spawn_with_prompt_cache(vec![]);
    let mut h = harness_with_wire(
        Wire::ChatCompletions,
        vec![
            worker(),
            text_response("Implementation complete"),
            review(),
            call(
                "ordinary-review",
                "delegate",
                json!({"target":{"role":"reviewer"},"prompt":"Ordinary review"}),
            ),
            text_response("Ordinary verdict"),
            text_response("Recorded results"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        vec![],
        None,
        0.9,
        |cfg| {
            if configured {
                const OTHER_MODEL: &str = "other-unavailable-model";
                opposing_route(cfg, &unavailable);
                cfg.providers
                    .get_mut("opposing")
                    .unwrap()
                    .models
                    .push(ModelEntryConfig::enabled(OTHER_MODEL));
                let mut route = cfg.routing.routes["opposing"].clone();
                route[0].model = Some(OTHER_MODEL.into());
                cfg.routing.routes.insert("other-opposing".into(), route);
                review_models(
                    cfg,
                    vec![
                        ChainEntryConfig::with_effort("opposing", "medium"),
                        ChainEntryConfig::with_effort("other-opposing", "medium"),
                    ],
                );
            }
        },
    );
    let parent = h.runtime.delegate_background(
        Role::Orchestrator,
        "Compare both reviews".into(),
        RunConfig::default(),
    );
    let events = through_phase(&mut h.receiver, parent, AgentRunPhase::Done).await;
    let reviewers: Vec<_> = h
        .runtime
        .list_agents()
        .into_iter()
        .filter(|run| run.role_name == Role::Reviewer.name())
        .collect();
    let wires = chat_requests(&h);
    assert_eq!(wires.len(), 6);
    assert_eq!(wires[4]["model"], MODEL);
    assert!(wires[4].to_string().contains("Ordinary review"));
    assert_eq!(h.mock.remaining_scripts(), 0);
    let ordinary = reviewers
        .iter()
        .find(|run| run.phase == AgentRunPhase::Done)
        .unwrap();
    assert_eq!(completed_requests(&events, ordinary.run_id).len(), 1);
    if configured {
        let unavailable_requests = unavailable.recorded_requests();
        assert!(unavailable_requests.iter().any(|r| r.path == "/v1/models"));
        assert!(
            unavailable_requests
                .iter()
                .all(|r| r.path != "/v1/chat/completions")
        );
        assert!(
            wires[3]
                .to_string()
                .contains("final-review candidates exhausted")
        );
        assert!(events.iter().any(|event| matches!(
            &event.kind,
            EventKind::Diagnostic(diagnostic)
                if diagnostic.code == event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE
                    && diagnostic.run_id.as_deref() == Some("run-3")
                    && diagnostic.detail.contains("final-review candidates exhausted")
        )));
    } else {
        assert_eq!(reviewers.len(), 1);
        assert_eq!(ordinary.run_id, RunId::new(3));
        assert!(wires[3].to_string().contains("no final-review candidates"));
    }
}
