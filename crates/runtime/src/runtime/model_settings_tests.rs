use super::*;
use crate::compaction::policy::resolve_window;

#[tokio::test]
async fn reload_between_capture_and_resolution_keeps_policy_and_metadata_together() {
    let bus = Arc::new(EventBus::new(16));
    let model = Arc::new(crate::compose::UnconfiguredModel);
    let mut config = config::Config::default();
    let mut entry = config::ModelEntryConfig::enabled("fixture-model");
    entry.metadata_source = Some(config::MetadataSource::Manual);
    entry.context_window = Some(200_000);
    config.providers.insert(
        "local".into(),
        config::ProviderProfileConfig {
            models: vec![entry],
            ..Default::default()
        },
    );
    let cache = Arc::new(providers::CodexCatalogCache::default());
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model)
        .with_model_resolution_and_catalog_cache(
            &config,
            None,
            Some(test_support::model_catalog_dir()),
            cache.clone(),
        );
    let mut captured = loop_shared(&Arc::downgrade(&runtime.shared), None).unwrap();

    config.providers.get_mut("local").unwrap().models[0].context_window = Some(400_000);
    config.compaction.threshold = 0.5;
    runtime.reload_model_settings(&config);
    let mut current = loop_shared(&Arc::downgrade(&runtime.shared), None).unwrap();

    // Resolve only after publication: neither the old pending resolution nor
    // its policy may be substituted with the new generation.
    captured.resolve_compaction().await;
    current.resolve_compaction().await;
    assert_eq!(
        resolve_window(&captured.compaction, "local/fixture-model", None),
        (200_000, event_bus::WindowSource::Override)
    );
    assert_eq!(captured.compaction.threshold, 0.75);
    assert_eq!(
        resolve_window(&current.compaction, "local/fixture-model", None),
        (400_000, event_bus::WindowSource::Override)
    );
    assert_eq!(current.compaction.threshold, 0.5);
    assert!(Arc::ptr_eq(&cache, &runtime.codex_catalog_cache().unwrap()));
}

fn window_fixture() -> (AgentRuntime, config::Config) {
    let bus = Arc::new(EventBus::new(16));
    let model = Arc::new(crate::compose::UnconfiguredModel);
    let mut config = config::Config::default();
    let mut entry = config::ModelEntryConfig::enabled("fixture-model");
    entry.metadata_source = Some(config::MetadataSource::Manual);
    entry.context_window = Some(200_000);
    config.providers.insert(
        "local".into(),
        config::ProviderProfileConfig {
            models: vec![entry],
            ..Default::default()
        },
    );
    config.compaction.threshold = 0.6;
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model)
        .with_model_resolution_and_catalog_cache(
            &config,
            None,
            Some(test_support::model_catalog_dir()),
            Arc::new(providers::CodexCatalogCache::default()),
        );
    (runtime, config)
}

// Given: a runtime whose settings were not resolved yet / When: a run's window is stated
// Then: nothing is looked up, so the window is unknown, and the policy is still said
#[tokio::test]
async fn a_window_that_needs_a_lookup_not_made_yet_is_unknown() {
    use crate::base_context::RunWindowSource;
    let (runtime, _) = window_fixture();
    let run = RunId::new(7);

    let before = runtime.run_context_window(run, Some("local/fixture-model"));
    assert_eq!(before.window, None);
    assert!(before.compaction_enabled);
    assert_eq!(before.threshold, 0.6);
    assert_eq!(runtime.run_context_window(run, None).window, None);

    let mut shared = loop_shared(&Arc::downgrade(&runtime.shared), None).unwrap();
    shared.resolve_compaction().await;

    let after = runtime.run_context_window(run, Some("local/fixture-model"));
    assert_eq!(after.window, Some((200_000, RunWindowSource::Override)));
    let other = runtime.run_context_window(run, Some("local/other-model"));
    assert_eq!(other.window, Some((200_000, RunWindowSource::Default)));
    assert_eq!(runtime.run_context_window(run, None).window, None);
}

// Given: compaction turned off in the settings / Then: the policy says so
#[tokio::test]
async fn the_window_policy_says_when_compaction_is_off() {
    let (runtime, mut config) = window_fixture();
    config.compaction.enabled = false;
    runtime.reload_model_settings(&config);
    let window = runtime.run_context_window(RunId::new(7), None);
    assert!(!window.compaction_enabled);
}
