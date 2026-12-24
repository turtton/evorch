use super::*;

#[tokio::test]
async fn switchable_model_delegates_to_replaced_model() {
    // Given
    let (first, first_requests) = routed_model(Ok(response()), "first", None);
    let (second, second_requests) = routed_model(Ok(response()), "second", None);
    let model = SwitchableModel::new(Arc::new(first));
    // When
    model.replace(Arc::new(second));
    let result = model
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
                run_id: "switch".into(),
                model_preference: None,
                purpose: Default::default(),
                cache_observation: None,
            },
            Role::Worker,
            &[],
            &[],
        )
        .await;
    // Then
    assert_eq!(result, Ok(response()));
    assert!(first_requests.lock().unwrap().is_empty());
    assert_eq!(second_requests.lock().unwrap()[0].model, "second");
    assert_eq!(model.selected_model(Role::Worker, None), "local/second");
}

#[tokio::test]
async fn unconfigured_model_reports_settings_guidance() {
    // Given
    let model = UnconfiguredModel;
    // When
    let result = model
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
                run_id: "empty".into(),
                model_preference: None,
                purpose: Default::default(),
                cache_observation: None,
            },
            Role::Worker,
            &[],
            &[],
        )
        .await;
    // Then
    assert_eq!(
        result,
        Err(RuntimeError::Model {
            reason: "no provider configured — open Settings".into()
        })
    );
    assert_eq!(
        model.selected_model(Role::Worker, None),
        "unresolved:worker"
    );
}

#[test]
fn compose_routed_model_matches_compose_runtime_output() {
    // Given
    let config = config::Config {
        providers: BTreeMap::from([(
            "local".into(),
            config::ProviderProfileConfig {
                stop_at_quota_used_percent: None,
                stop_below_balance_usd: None,
                management_credential: None,
                provider_type: config::ProviderTypeConfig::OpenAiCompatible,
                api_protocol: config::ApiProtocolConfig::OpenAiCompletions,
                base_url: "https://example.test/v1".into(),
                credential: config::CredentialRefConfig::Env {
                    var: "TEST_KEY".into(),
                },
                models: vec![config::ModelEntryConfig::enabled("live")],
                excluded_models: vec![],
                default_model: "live".into(),
                edit_tool: None,
                show_quota: None,
                backend: None,
                sdk_live: None,
                sdk_fallback: None,
                max_concurrent_requests: None,
                supports_fast: false,
            },
        )]),
        routing: RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: ["worker", "orchestrator"]
                .into_iter()
                .map(|logical| {
                    (
                        logical.into(),
                        vec![RouteCandidateConfig {
                            profile: "local".into(),
                            model: None,
                            auto: false,
                            daybreak: Default::default(),
                            speed: Default::default(),
                        }],
                    )
                })
                .collect(),
        },
        ..config::Config::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn CredentialStore> =
        Arc::new(sandbox::credential::FileCredentialStore::open(dir.path()).unwrap());
    let bus = Arc::new(EventBus::new(32));
    let env: Arc<dyn routing::EnvLookup> =
        Arc::new(routing::MapEnv::from_iter([("TEST_KEY", "test-secret")]));
    let deps = ComposeDeps {
        credential_store: store.clone(),
        event_bus: Some(bus.clone()),
        env: env.clone(),
        catalog: ModelCatalog::new(),
        factory: FactoryOptions::default(),
    };
    // When
    let model =
        compose_routed_model(&config, deps, Some(test_support::model_catalog_dir())).unwrap();
    let runtime = compose_runtime(RuntimeComposition {
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(dir.path().join("empty-user-config")),
        config: &config,
        executor: Arc::new(ToolExecutor::new(bus.clone())),
        bus,
        credential_store: store,
        env,
        model_source: ModelSource::Configured,
        workspace: None,
    })
    .unwrap();
    // Then: the same role identities used by runtime composition are preserved.
    assert_eq!(model.selected_model(Role::Worker, None), "local/live");
    assert_eq!(model.selected_model(Role::Orchestrator, None), "local/live");
    assert_eq!(
        model.providers.keys().cloned().collect::<Vec<_>>(),
        ["local"]
    );
    assert_eq!(
        runtime.model_identity,
        ModelIdentity::Routed {
            profiles: vec!["local".into()],
            selected: routed_roles()
                .into_iter()
                .map(|role| (role_key(role).into(), model.selected_model(role, None)))
                .collect(),
        }
    );
}
