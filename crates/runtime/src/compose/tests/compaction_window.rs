use super::*;

fn routed_model_with_catalog_window(
    default_model: &str,
    route_model: Option<&str>,
    context_window: u64,
    reply: ChatResponse,
) -> RoutedModel {
    let (mut model, _) = routed_model(Ok(reply), default_model, route_model);
    let selected = route_model.unwrap_or(default_model);
    let mut catalog = ModelCatalog::new();
    catalog.merge_discovered(vec![selected.to_string()]);
    let mut entry = catalog
        .get(selected)
        .expect("discovered fixture model")
        .clone();
    entry.context_window = context_window;
    entry.capabilities.tool_calling = true;
    catalog.merge_models_dev(vec![entry]);
    model.router = Router::new(
        vec![model.providers["local"].profile.clone()],
        &RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: BTreeMap::from([(
                "worker".into(),
                vec![RouteCandidateConfig {
                    profile: "local".into(),
                    model: route_model.map(ToString::to_string),
                    auto: false,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }],
            )]),
        },
        catalog,
    )
    .expect("valid fixture route");
    model.tool_router = model
        .router
        .clone()
        .requiring_capability(Capability::ToolCalling);
    model
}

#[test]
fn selected_catalog_window_uses_routed_model_not_profile_default() {
    // Given: the route selects a different model than the profile default.
    let model = routed_model_with_catalog_window(
        "fixture-default",
        Some("fixture-selected"),
        96_000,
        response(),
    );
    // When: looking up the exact selected identity through AgentModel.
    let selected = model.selected_model(Role::Worker, None);
    let window = model.catalog_context_window(&selected);
    // Then: the selected model's real catalog window is used.
    assert_eq!(selected, "local/fixture-selected");
    assert_eq!(window, Some(96_000));
}

#[test]
fn discovered_placeholder_has_no_catalog_window() {
    // Given: discovery only supplies an identity, not a known window.
    let (model, _) = routed_model(Ok(response()), "unknown-model", None);
    // When: looking up its selected identity.
    let window = model.catalog_context_window(&model.selected_model(Role::Worker, None));
    // Then: the zero-sized placeholder does not cause immediate compaction.
    assert_eq!(window, None);
}

#[test]
fn switchable_model_forwards_catalog_window() {
    // Given: the production adapter behind the live-reload wrapper.
    let routed = routed_model_with_catalog_window("fixture-model", None, 96_000, response());
    let model = SwitchableModel::new(Arc::new(routed));
    // When: querying the selected model through the wrapper.
    let window = model.catalog_context_window(&model.selected_model(Role::Worker, None));
    // Then: the catalog is not hidden by the wrapper's default implementation.
    assert_eq!(window, Some(96_000));
}

#[tokio::test]
async fn automatic_compaction_records_catalog_window_through_live_runtime() {
    // Given: a real routed runtime with a 32K catalog and default 200K config.
    let mut reply = response();
    reply.message.content = vec![ContentBlock::Text {
        text: "history ".repeat(16_000),
    }];
    let routed = routed_model_with_catalog_window("fixture-model", None, 32_000, reply);
    let bus = Arc::new(EventBus::new(128));
    let mut receiver = bus.subscribe();
    let executor = Arc::new(tools::ToolExecutor::with_standard_tools(
        bus.clone(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    ));
    let review_dir = tempfile::tempdir().unwrap();
    let review_config = storage::StorageConfig {
        db_path: review_dir.path().join("review.db"),
        ..Default::default()
    };
    let review_storage = storage::Storage::open(review_config.clone()).unwrap();
    let review_store = crate::RunStore::open(&review_config, review_storage.handle()).unwrap();
    let runtime = AgentRuntime::new(
        bus,
        executor,
        Arc::new(SwitchableModel::new(Arc::new(routed))),
    )
    .with_run_store(review_store)
    .with_compaction(config::CompactionConfig {
        summarizer: config::SummarizerKind::Structural,
        keep_recent_tokens: 1,
        ..config::CompactionConfig::default()
    });
    let run = runtime.delegate_background(
        Role::Worker,
        "retain the goal".into(),
        crate::RunConfig {
            interactive: true,
            ..crate::RunConfig::default()
        },
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !runtime
            .inspect_agent(run)
            .is_ok_and(|agent| agent.phase == crate::AgentRunPhase::Waiting)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // When: opening the next automatic-compaction boundary.
    runtime.send_message(run, "continue".into()).unwrap();
    runtime.wait(run).await.unwrap();
    // Then: both trigger and compaction use the real 32K catalog window.
    let compacted = receiver
        .drain_pending_snapshot()
        .into_iter()
        .find_map(|event| match event.kind {
            event_bus::EventKind::Compaction(
                event @ event_bus::CompactionEvent::Compacted { .. },
            ) => Some(event),
            _ => None,
        })
        .expect("committed compaction before run termination");
    let event_bus::CompactionEvent::Compacted {
        context_window_tokens,
        window_source,
        estimated_tokens_before,
        ..
    } = compacted
    else {
        panic!("expected completed compaction");
    };
    assert_eq!(context_window_tokens, 32_000);
    assert_eq!(window_source, event_bus::WindowSource::Catalog);
    assert!((24_000..150_000).contains(&estimated_tokens_before));
}

const CURSOR_MODEL: &str = "claude-opus-5-5-high";

/// A fresh models.dev cache that gives `anthropic/claude-opus-5-5` the window `window`.
fn models_dev_cache(window: u64) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let data = serde_json::json!({"fetched_at": now, "api": {
        "anthropic": {"models": {"claude-opus-5-5": {"id": "claude-opus-5-5",
            "limit": {"context": window, "output": 64_000}}}},
    }});
    std::fs::write(dir.path().join("models-dev.json"), data.to_string()).unwrap();
    dir
}

fn cursor_config() -> config::Config {
    config::Config {
        providers: BTreeMap::from([(
            "local".to_owned(),
            config::ProviderProfileConfig {
                provider_type: config::ProviderTypeConfig::Cursor,
                models: vec![config::ModelEntryConfig::enabled(CURSOR_MODEL)],
                ..Default::default()
            },
        )]),
        ..Default::default()
    }
}

/// A model on a Cursor profile whose model models.dev puts at 1M but Cursor's docs at
/// 300K, built the way a composition does, with nothing loaded yet.
fn cursor_model(cache: Option<&tempfile::TempDir>) -> RoutedModel {
    let config = cursor_config();
    let (mut model, _) = routed_model(Ok(response()), CURSOR_MODEL, None);
    model.provider_configs = config.providers.clone();
    model.configured_windows = configured_windows(&config);
    model.metadata_catalog_dir = cache.map(|cache| cache.path().to_owned());
    model
}

/// A summary input estimated between the docs window and the models.dev window.
fn summary_input() -> Vec<Message> {
    let history = vec![Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: "history ".repeat(200_000),
        }],
    }];
    let needed = crate::compaction::estimator::estimate_tokens(&history);
    assert!((300_000..1_000_000).contains(&needed), "{needed}");
    history
}

async fn summarize(
    model: &RoutedModel,
    messages: &[Message],
) -> Result<ChatResponse, RuntimeError> {
    model
        .complete(
            &AgentInvocationContext {
                attempts: None,
                run_id: "run".into(),
                purpose: event_bus::RequestPurpose::Compaction,
                ..Default::default()
            },
            Role::Worker,
            messages,
            &[],
        )
        .await
}

fn cursor_route() -> routing::ResolvedRoute {
    routing::ResolvedRoute {
        profile: "local".into(),
        model_id: CURSOR_MODEL.into(),
        attributes: Default::default(),
    }
}

#[tokio::test]
async fn summary_loads_models_dev_before_choosing_candidates() {
    // Given: nothing has loaded models.dev yet (a restored conversation summarizing
    // first), and the cache on disk puts the model at 1M.
    let cache = models_dev_cache(1_000_000);
    let model = cursor_model(Some(&cache));
    assert!(model.metadata_catalog.get().is_none());
    // When/Then: the summary reads the cache before filtering, so the 300K docs figure
    // never excludes the only candidate, and the configured windows hold neither.
    assert!(model.configured_windows.is_empty());
    assert_eq!(summarize(&model, &summary_input()).await, Ok(response()));
    assert_eq!(model.context_window(&cursor_route()), Some(1_000_000));
}

#[tokio::test]
async fn summary_loads_models_dev_after_a_published_generation_and_admission() {
    // Given: the generation is published (as a recovery does) and the run is admitted,
    // which pins that generation without touching the shared models.dev cell.
    let cache = models_dev_cache(1_000_000);
    let model = cursor_model(Some(&cache));
    let published = Arc::new(
        catalog::ModelCatalog::load_or_refresh(cache.path())
            .await
            .unwrap(),
    );
    model.publish_model_catalog(published);
    model
        .admit(
            &AgentInvocationContext {
                run_id: "run".into(),
                ..Default::default()
            },
            Role::Worker,
        )
        .await
        .unwrap();
    assert!(model.metadata_catalog.get().is_none());
    // When/Then: the summary still sizes candidates from models.dev.
    assert_eq!(summarize(&model, &summary_input()).await, Ok(response()));
}

#[tokio::test]
async fn summary_falls_back_to_cursor_docs_only_without_models_dev() {
    // Given: models.dev is known to be unavailable.
    let mut model = cursor_model(None);
    model.metadata_catalog = tokio::sync::OnceCell::new_with(Some(None));
    // When/Then: Cursor's 300K docs window backs it up, and the candidate is too small.
    assert_eq!(model.context_window(&cursor_route()), Some(300_000));
    assert!(summarize(&model, &summary_input()).await.is_err());
}

/// Publishes the request of an agent turn on the Cursor route (which never loads models.dev
/// for an output limit) and returns the snapshot it left for a side question.
async fn btw_snapshot_after_agent_turn(
    model: &RoutedModel,
    messages: &[Message],
) -> Arc<crate::btw::BtwSnapshot> {
    let registry = crate::btw::BtwRegistry::default();
    let run = crate::RunId::new(1);
    model
        .complete(
            &AgentInvocationContext {
                attempts: None,
                run_id: run.to_string(),
                purpose: event_bus::RequestPurpose::Agent,
                btw: Some(registry.publisher(run, crate::idle_compaction::system_clock())),
                ..Default::default()
            },
            Role::Worker,
            messages,
            &[],
        )
        .await
        .unwrap();
    registry.snapshot(run).unwrap()
}

#[tokio::test]
async fn btw_snapshot_sizes_side_questions_with_models_dev_loaded_after_the_request() {
    // Given: nothing has loaded models.dev yet, the route reads no catalog for an output
    // limit, and the cache on disk puts the model at 1M while Cursor's docs say 300K.
    let cache = models_dev_cache(1_000_000);
    let mut model = cursor_model(Some(&cache));
    model
        .providers
        .get_mut("local")
        .unwrap()
        .profile
        .api_protocol = model::ApiProtocol::CursorAgent;
    assert!(model.metadata_catalog.get().is_none());
    // When: an agent turn publishes its request for side questions.
    let snapshot = btw_snapshot_after_agent_turn(&model, &summary_input()).await;
    // Then: the snapshot is sized by the models.dev window, so a question that fits 1M
    // is not refused as too large (it would be at the docs window).
    assert_eq!(snapshot.ask("what now?").await.unwrap().text, "done");
    // And: only the local cache was read; the shared cell that image-input decisions and
    // output limits rely on stays untouched.
    assert!(model.metadata_catalog.get().is_none());
}

#[tokio::test]
async fn btw_snapshot_does_not_wait_on_models_dev_without_a_local_cache() {
    // Given: nothing has loaded models.dev and there is no cache on disk, where loading it
    // would have to fetch from the network.
    let empty = tempfile::tempdir().unwrap();
    let mut model = cursor_model(Some(&empty));
    model
        .providers
        .get_mut("local")
        .unwrap()
        .profile
        .api_protocol = model::ApiProtocol::CursorAgent;
    // When: an agent turn publishes its request for side questions.
    let snapshot = btw_snapshot_after_agent_turn(&model, &summary_input()).await;
    // Then: the turn completed without loading models.dev or taking its refresh lock, and
    // Cursor's 300K docs window sizes the question (too large for it).
    assert!(model.metadata_catalog.get().is_none());
    assert!(!empty.path().join("models-dev.lock").exists());
    assert!(matches!(
        snapshot.ask("what now?").await,
        Err(crate::btw::BtwError::ContextTooLarge)
    ));
}
