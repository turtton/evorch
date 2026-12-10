use super::*;
use crate::support::SingleQuestion as _;
use config::{ChainEntryConfig, types::provider::ModelEntryConfig};
use runtime::{AgentModel, RoutePinRecord};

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
                [json!({"title":"Which scope?","questions":[{"heading":"Which scope?","body":"Which scope?","blocking":false}]}).to_string()],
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
    // A quota rule on the first candidate: it is stopped later, once the Reviewer has chosen it.
    config
        .providers
        .get_mut("opposing")
        .unwrap()
        .stop_at_quota_used_percent = Some(90);
    review_models(
        &mut config,
        vec![
            ChainEntryConfig {
                when_unavailable: config::ChainWhenUnavailable::NextPool,
                ..ChainEntryConfig::with_effort("opposing", "medium")
            },
            ChainEntryConfig::with_effort("reviewer", "low"),
        ],
    );
    let capacity = runtime::ProviderCapacity::from_config(&config);
    let project_model = runtime::compose::compose_routed_model_shared(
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
        capacity.clone(),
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
    // The quota now stops the profile the Reviewer works on. A run that has sent keeps its member
    // and its input prefix whatever a quota says.
    let (version, _) = capacity.applied_stop_profiles();
    assert!(capacity.replace_quota_stops(
        version,
        [("opposing".to_owned(), "quota 92% ≥ 90%".to_owned())].into()
    ));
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

fn overlap_diagnostics(events: &[Event]) -> Vec<&event_bus::DiagnosticEvent> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Diagnostic(diagnostic)
                if diagnostic.code == event_bus::event::diagnostic_codes::REVIEW_ROUTE_OVERLAP =>
            {
                Some(diagnostic)
            }
            _ => None,
        })
        .collect()
}

/// Runs Orchestrator -> wide Worker -> final Reviewer where the Worker's `wide` chain is
/// [`worker`, `reviewer`], the `wide` review chain is `candidates`, and the `opposing`
/// route (when a candidate names it) is served by a mock of its own that answers the review.
/// Returns the events, the main mock's wires and the opposing mock's wires.
async fn run_final_review(
    candidates: Vec<ChainEntryConfig>,
) -> (Vec<Event>, Vec<Value>, Vec<Value>) {
    let opposing = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![ScriptedResponse::text_stream(
            "verdict",
            OPPOSING_MODEL,
            ["Reviewed by the opposing route"],
        )],
        vec![OPPOSING_MODEL.into()],
    );
    let uses_opposing = candidates.iter().any(|entry| entry.route == "opposing");
    let mut script = vec![worker(), text_response("Implementation complete"), review()];
    if !uses_opposing {
        script.push(text_response("Reviewed by the shared route"));
    }
    script.push(text_response("Recorded results"));
    let mut h = harness_with_wire(
        Wire::ChatCompletions,
        script,
        1_000_000,
        Arc::new(BulkRead),
        vec![],
        None,
        0.9,
        |cfg| {
            opposing_route(cfg, &opposing);
            let wide = cfg
                .agents
                .worker
                .categories
                .entry("wide".into())
                .or_default();
            wide.models = vec![
                ChainEntryConfig::route("worker"),
                ChainEntryConfig::route("reviewer"),
            ];
            review_models(cfg, candidates);
        },
    );
    let parent = h.runtime.delegate_background(
        Role::Orchestrator,
        "Implement, then review".into(),
        RunConfig::default(),
    );
    let events = through_phase(&mut h.receiver, parent, AgentRunPhase::Done).await;
    assert_eq!(h.mock.remaining_scripts(), 0);
    let opposing_wires = opposing
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .map(|request| request.body)
        .collect();
    (events, chat_requests(&h), opposing_wires)
}

// Given: a wide Worker chain [worker, reviewer] and a final-review chain that is only [reviewer]
// When: the Worker finishes and the final Reviewer is delegated with review_of
// Then: the review runs on the configured route and effort instead of being refused, the caller
//       gets exactly one Warning naming the route, and the parent's wire stays append-only
#[tokio::test]
async fn a_review_route_shared_with_the_worker_chain_still_runs_and_warns_once() {
    let (events, wires, opposing) =
        run_final_review(vec![ChainEntryConfig::with_effort("reviewer", "medium")]).await;

    assert!(opposing.is_empty());
    assert_eq!(wires.len(), 5);
    assert_eq!(wires[3]["model"], MODEL);
    assert_eq!(wires[3]["reasoning_effort"], "medium");
    assert!(wires[3].to_string().contains("Review the implementation"));
    let warnings = overlap_diagnostics(&events);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].severity, event_bus::DiagnosticSeverity::Warning);
    assert_eq!(warnings[0].run_id.as_deref(), Some("run-1"));
    assert!(warnings[0].detail.contains("`reviewer`"));
    assert!(warnings[0].detail.contains("wide"));
    assert!(
        warnings[0]
            .detail
            .contains("agents.worker.categories.wide.review_models")
    );
    assert!(
        !wires
            .iter()
            .any(|wire| wire.to_string().contains("ReviewRouteOverlap"))
    );
    assert_append_only(CacheProtocol::OpenAi, &wires[0], &wires[2]).unwrap();
    assert_append_only(CacheProtocol::OpenAi, &wires[2], &wires[4]).unwrap();
}

// Given: a final-review chain [opposing, reviewer] where only the second route is also in the
//        Worker chain
// When: the final Reviewer is delegated
// Then: the candidates keep their order, so the first one receives the review at its own
//       effort, and the overlap is still reported once
#[tokio::test]
async fn a_partly_shared_review_chain_keeps_its_order() {
    let (events, wires, opposing) = run_final_review(vec![
        ChainEntryConfig::with_effort("opposing", "low"),
        ChainEntryConfig::with_effort("reviewer", "medium"),
    ])
    .await;

    assert_eq!(wires.len(), 4);
    assert_eq!(opposing.len(), 1);
    assert_eq!(opposing[0]["model"], OPPOSING_MODEL);
    assert_eq!(opposing[0]["reasoning_effort"], "low");
    let warnings = overlap_diagnostics(&events);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].detail.contains("`reviewer`"));
    assert_append_only(CacheProtocol::OpenAi, &wires[0], &wires[2]).unwrap();
}

// Given: a final-review chain [opposing] that shares no route with the Worker chain
// When: the final Reviewer is delegated
// Then: no overlap diagnostic is emitted
#[tokio::test]
async fn a_distinct_review_route_emits_no_overlap_diagnostic() {
    let (events, wires, opposing) =
        run_final_review(vec![ChainEntryConfig::with_effort("opposing", "low")]).await;

    assert_eq!(wires.len(), 4);
    assert_eq!(opposing.len(), 1);
    assert!(overlap_diagnostics(&events).is_empty());
}
