use super::*;
use crate::compaction::policy::{CompactionSettings, resolve_window};
use config::{Config, MetadataSource, ModelEntryConfig, ModelPresetConfig, ProviderProfileConfig};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

const MODEL: &str = "deepseek-v4-flash-0731";

async fn catalog_fixture() -> catalog::ModelCatalog {
    let dir = tempfile::tempdir().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let data = serde_json::json!({"fetched_at": now, "api": {
        "deepseek": {"models": {MODEL: {"id": MODEL,
            "limit": {"context": 64000, "output": 8000}}}}
    }});
    std::fs::write(dir.path().join("models-dev.json"), data.to_string()).unwrap();
    catalog::ModelCatalog::load_or_refresh(dir.path())
        .await
        .unwrap()
}

fn presets() -> BTreeMap<String, ModelPresetConfig> {
    BTreeMap::from([(
        "small".into(),
        ModelPresetConfig {
            context_window: Some(32000),
            max_output_tokens: Some(4000),
            ..ModelPresetConfig::default()
        },
    )])
}

#[tokio::test]
async fn manual_override_beats_preset_and_catalog() {
    let catalog = catalog_fixture().await;
    let mut entry = ModelEntryConfig::enabled(MODEL);
    entry.context_window = Some(16000);
    entry.preset = Some("small".into());

    let resolved =
        resolve_model_metadata(&entry, &presets(), Some(&catalog), Some("deepseek"), None);

    assert_eq!(resolved.context_window, Some(16000));
    assert_eq!(resolved.origin, MetadataOrigin::Manual);
    assert_eq!(resolved.max_output_tokens, Some(4000));
}

#[tokio::test]
async fn preset_beats_catalog() {
    let catalog = catalog_fixture().await;
    let mut entry = ModelEntryConfig::enabled(MODEL);
    entry.preset = Some("small".into());

    let resolved = resolve_model_metadata(&entry, &presets(), Some(&catalog), None, None);

    assert_eq!(resolved.context_window, Some(32000));
    assert_eq!(resolved.origin, MetadataOrigin::Preset);
}

#[tokio::test]
async fn catalog_used_when_no_preset() {
    let catalog = catalog_fixture().await;
    let entry = ModelEntryConfig::enabled(MODEL);

    let resolved =
        resolve_model_metadata(&entry, &presets(), Some(&catalog), Some("deepseek"), None);

    assert_eq!(resolved.context_window, Some(64000));
    assert_eq!(resolved.max_output_tokens, Some(8000));
    assert_eq!(resolved.origin, MetadataOrigin::Catalog);
}

#[test]
fn no_source_returns_none_and_falls_back_to_default() {
    let entry = ModelEntryConfig::enabled(MODEL);

    let resolved = resolve_model_metadata(&entry, &BTreeMap::new(), None, None, None);

    assert_eq!(resolved.context_window, None);
    assert_eq!(resolved.max_output_tokens, None);
    assert_eq!(resolved.origin, MetadataOrigin::Default);
}

fn configured(entry: ModelEntryConfig) -> Config {
    Config {
        providers: BTreeMap::from([(
            "custom-profile".into(),
            ProviderProfileConfig {
                models: vec![entry],
                default_model: MODEL.into(),
                ..ProviderProfileConfig::default()
            },
        )]),
        model_presets: presets(),
        ..Config::default()
    }
}

#[tokio::test]
async fn compaction_window_uses_resolved_metadata() {
    let catalog = catalog_fixture().await;
    let config = configured(ModelEntryConfig::enabled(MODEL));
    let mut settings = CompactionSettings::default();
    settings.model_overrides.insert(MODEL.into(), 100000);

    apply_model_windows(&config, Some(&catalog), &BTreeMap::new(), &mut settings);

    assert_eq!(resolve_window(&settings, MODEL, None).0, 100000);
    assert_eq!(
        resolve_window(&settings, &format!("custom-profile/{MODEL}"), None).0,
        64000
    );
    assert_eq!(resolve_window(&settings, "unknown", None).0, 200000);
}

#[tokio::test]
async fn catalog_fetch_failure_keeps_existing_behavior() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let catalog = load_catalog(file.path()).await;
    let config = configured(ModelEntryConfig::enabled(MODEL));
    let mut settings = CompactionSettings::default();
    settings.model_overrides.insert(MODEL.into(), 48000);

    apply_model_windows(&config, catalog.as_ref(), &BTreeMap::new(), &mut settings);

    assert!(catalog.is_none());
    assert_eq!(resolve_window(&settings, MODEL, None).0, 48000);
    assert_eq!(resolve_window(&settings, "unknown", None).0, 200000);
}

#[tokio::test]
async fn explicit_sources_auto_resolve_catalog() {
    let catalog = catalog_fixture().await;
    for source in [MetadataSource::Manual, MetadataSource::ProviderDefault] {
        let mut entry = ModelEntryConfig::enabled(MODEL);
        entry.metadata_source = Some(source);

        let resolved = resolve_model_metadata(&entry, &presets(), Some(&catalog), None, None);

        assert_eq!(resolved.context_window, Some(64000));
        assert_eq!(resolved.origin, MetadataOrigin::Catalog);
    }
}

#[path = "auto_catalog_tests.rs"]
mod auto_catalog_tests;

async fn limits_catalog(api: serde_json::Value) -> catalog::ModelCatalog {
    let dir = tempfile::tempdir().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let data = serde_json::json!({"fetched_at": now, "api": api});
    std::fs::write(dir.path().join("models-dev.json"), data.to_string()).unwrap();
    catalog::ModelCatalog::load_or_refresh(dir.path())
        .await
        .unwrap()
}

#[tokio::test]
async fn kimi_subscription_entry_resolves_via_slug_candidates_to_1m() {
    // Given: subscription の両 slug が同じ上限を持ち、profile 名とは異なる。
    let catalog = limits_catalog(serde_json::json!({
        "kimi-code-plan-global": {"models": {"k3": {"id": "k3",
            "limit": {"context": 1_048_576, "output": 65_536}}}},
        "kimi-code-plan-cn": {"models": {"k3": {"id": "k3",
            "limit": {"context": 1_048_576, "output": 65_536}}}}
    }))
    .await;
    let config: Config = serde_json::from_value(serde_json::json!({
        "providers": {"kimi": {"type": "kimi-subscription", "models": ["k3"]}}
    }))
    .unwrap();
    let mut settings = CompactionSettings::default();

    // When: profile のモデル上限を適用する。
    apply_model_windows(&config, Some(&catalog), &BTreeMap::new(), &mut settings);

    // Then: bare ID と compaction 用の profile/model の両方に 1M を設定する。
    assert_eq!(settings.catalog_windows.get("k3"), Some(&1_048_576));
    assert_eq!(settings.catalog_windows.get("kimi/k3"), Some(&1_048_576));
}

#[tokio::test]
async fn metadata_ref_selects_catalog_model_without_changing_entry_id() {
    let catalog = catalog_fixture().await;
    let mut entry = ModelEntryConfig::enabled("local-alias");
    entry.metadata_source = Some(MetadataSource::ModelsDev);
    entry.metadata_ref = Some(format!("deepseek/{MODEL}"));

    let resolved = resolve_model_metadata(&entry, &presets(), Some(&catalog), None, None);

    assert_eq!(resolved.context_window, Some(64000));
    assert_eq!(entry.id, "local-alias");
}

#[tokio::test]
async fn provider_window_beats_catalog_but_not_manual_or_compaction_override() {
    let catalog = limits_catalog(serde_json::json!({
        "openai": {"models": {"gpt-a": {"id": "gpt-a",
            "limit": {"context": 1_050_000, "output": 128_000}}}}
    }))
    .await;
    let mut config: Config = serde_json::from_value(serde_json::json!({
        "providers": {"codex": {"type": "openai-codex", "models": [
            {"id": "gpt-a"}, {"id": "gpt-b", "context_window": 40000}
        ], "default_model": "gpt-a"}}
    }))
    .unwrap();
    let provider_windows = BTreeMap::from([
        ("codex/gpt-a".to_owned(), 272_000),
        ("codex/gpt-b".to_owned(), 272_000),
    ]);
    let mut settings = CompactionSettings::default();
    settings
        .model_overrides
        .insert("codex/gpt-a".into(), 300_000);
    apply_model_windows(&config, Some(&catalog), &provider_windows, &mut settings);
    assert_eq!(settings.model_overrides["codex/gpt-a"], 300_000);
    assert_eq!(settings.model_overrides["codex/gpt-b"], 40_000);
    let mut settings = CompactionSettings::default();
    apply_model_windows(&config, Some(&catalog), &provider_windows, &mut settings);
    assert_eq!(settings.catalog_windows["codex/gpt-a"], 272_000);
    assert_eq!(
        resolve_window(&settings, "codex/gpt-a", None),
        (272_000, event_bus::WindowSource::Catalog)
    );
    config.providers.get_mut("codex").unwrap().models[0].context_window = Some(500_000);
    let mut settings = CompactionSettings::default();
    apply_model_windows(&config, Some(&catalog), &provider_windows, &mut settings);
    assert_eq!(settings.model_overrides["codex/gpt-a"], 500_000);
}

#[tokio::test]
async fn codex_models_response_supplies_runtime_window_by_real_slug() {
    use sandbox::CredentialStore;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("authorization", "Bearer test-access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "models": [{"slug": "gpt-6-astra", "context_window": 272000,
                "max_context_window": 872000, "service_tiers": [{"id": "priority"}] }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(sandbox::FileCredentialStore::open(dir.path()).unwrap());
    let record = mock_openai::codex_auth::siwc_record(
        "test-access",
        "unused",
        "test-account",
        mock_openai::codex_auth::FAR_FUTURE_EXP,
    );
    store
        .set("test-key", &sandbox::Secret::from(record.to_string()))
        .unwrap();
    let mut config = Config::default();
    config.providers.insert(
        "codex".into(),
        ProviderProfileConfig {
            provider_type: config::ProviderTypeConfig::OpenAiCodex,
            base_url: server.uri(),
            credential: config::CredentialRefConfig::Keyring {
                service: "test".into(),
                account: "test-key".into(),
            },
            models: vec![ModelEntryConfig::enabled("gpt-6-astra")],
            default_model: "gpt-6-astra".into(),
            ..Default::default()
        },
    );
    let store: std::sync::Arc<dyn CredentialStore> = store;
    let windows = load_codex_windows(
        &config,
        &store,
        &providers::CodexCatalogCache::new(),
        &server.uri(),
    )
    .await;
    assert_eq!(windows["codex/gpt-6-astra"], 272_000);
    let mut settings = CompactionSettings::default();
    apply_model_windows(&config, None, &windows, &mut settings);
    assert_eq!(settings.catalog_windows["codex/gpt-6-astra"], 272_000);
}

#[tokio::test]
async fn image_input_follows_catalog_modalities_and_skips_unlisted_models() {
    let dir = tempfile::tempdir().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let data = serde_json::json!({"fetched_at": now, "api": {"deepseek": {"models": {
        "vision-model": {"id": "vision-model", "modalities": {"input": ["text", "image"], "output": ["text"]}},
        "text-model": {"id": "text-model", "modalities": {"input": ["text"], "output": ["text"]}},
        "unlisted-modalities": {"id": "unlisted-modalities"}
    }}}});
    std::fs::write(dir.path().join("models-dev.json"), data.to_string()).unwrap();
    let catalog = catalog::ModelCatalog::load_or_refresh(dir.path())
        .await
        .unwrap();
    let profile = ProviderProfileConfig {
        models: [
            "vision-model",
            "text-model",
            "unlisted-modalities",
            "unknown-model",
        ]
        .into_iter()
        .map(ModelEntryConfig::enabled)
        .collect(),
        ..ProviderProfileConfig::default()
    };

    let models = image_input_models(&BTreeMap::from([("deepseek".into(), profile)]), &catalog);

    assert_eq!(
        models,
        BTreeMap::from([
            ("deepseek/text-model".into(), false),
            ("deepseek/vision-model".into(), true),
        ])
    );
}

#[tokio::test]
async fn image_input_of_applies_the_setting_that_the_history_projection_ignores() {
    use config::model_capabilities::{Source, Support};

    let dir = tempfile::tempdir().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let data = serde_json::json!({"fetched_at": now, "api": {"deepseek": {"models": {
        "vision-model": {"id": "vision-model", "modalities": {"input": ["text", "image"], "output": ["text"]}},
        "text-model": {"id": "text-model", "modalities": {"input": ["text"], "output": ["text"]}},
        "empty-modalities": {"id": "empty-modalities", "modalities": {"input": [], "output": ["text"]}}
    }}}});
    std::fs::write(dir.path().join("models-dev.json"), data.to_string()).unwrap();
    let catalog = catalog::ModelCatalog::load_or_refresh(dir.path())
        .await
        .unwrap();
    let entry = |id: &str, image_input| ModelEntryConfig {
        image_input,
        ..ModelEntryConfig::enabled(id)
    };
    let of = |entry: &ModelEntryConfig, catalog| {
        let resolved = image_input_of(entry, Some("deepseek"), None, catalog);
        (resolved.support, resolved.source)
    };
    let models_dev = Some(Source::ModelsDev);
    let setting = Some(Source::Config);

    for (id, image_input, expected) in [
        ("vision-model", None, (Support::Supported, models_dev)),
        ("text-model", None, (Support::Unsupported, models_dev)),
        ("empty-modalities", None, (Support::Unknown, None)),
        ("unknown-model", None, (Support::Unknown, None)),
        ("vision-model", Some(false), (Support::Unsupported, setting)),
        ("text-model", Some(true), (Support::Supported, setting)),
    ] {
        assert_eq!(
            of(&entry(id, image_input), Some(&catalog)),
            expected,
            "{id} {image_input:?}"
        );
    }
    assert_eq!(
        of(&entry("vision-model", None), None),
        (Support::Unknown, None)
    );
    assert_eq!(
        of(&entry("vision-model", Some(false)), None),
        (Support::Unsupported, setting)
    );

    let profile = ProviderProfileConfig {
        models: vec![
            entry("vision-model", Some(false)),
            entry("text-model", Some(true)),
            entry("unknown-model", Some(true)),
        ],
        ..ProviderProfileConfig::default()
    };
    assert_eq!(
        image_input_models(&BTreeMap::from([("deepseek".into(), profile)]), &catalog),
        BTreeMap::from([
            ("deepseek/text-model".into(), false),
            ("deepseek/vision-model".into(), true),
        ])
    );
}

#[tokio::test]
async fn cursor_limits_come_from_the_catalog_then_the_docs_table() {
    // Given: a catalog that knows the public API models but not Cursor's IDs.
    let dir = tempfile::tempdir().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let data = serde_json::json!({"fetched_at": now, "api": {
        "anthropic": {"models": {"claude-opus-5-5": {"id": "claude-opus-5-5",
            "limit": {"context": 1000000, "output": 64000}}}},
        "openai": {"models": {"gpt-5": {"id": "gpt-5",
            "limit": {"context": 400000, "output": 128000}}}},
        "reseller": {"models": {"claude-opus-5-5": {"id": "claude-opus-5-5",
            "limit": {"context": 200000, "output": 32000}}}},
    }});
    std::fs::write(dir.path().join("models-dev.json"), data.to_string()).unwrap();
    let catalog = catalog::ModelCatalog::load_or_refresh(dir.path())
        .await
        .unwrap();
    let cursor = Some(config::ProviderTypeConfig::Cursor);
    let resolve = |entry: &ModelEntryConfig, provider_type| {
        let resolved = resolve_model_metadata(
            entry,
            &BTreeMap::new(),
            Some(&catalog),
            Some("cursor"),
            provider_type,
        );
        (resolved.context_window, resolved.origin)
    };

    // When/Then: the catalog's API model wins over the docs table, which only backs up
    // models the catalog lacks, and a manual window or explicit reference still wins.
    assert_eq!(
        resolve(&ModelEntryConfig::enabled("composer-2.5-fast"), cursor),
        (Some(200_000), MetadataOrigin::ProviderDocs)
    );
    assert_eq!(
        resolve(&ModelEntryConfig::enabled("claude-opus-5-5-high"), cursor),
        (Some(1_000_000), MetadataOrigin::ApiEquivalent)
    );
    assert_eq!(
        resolve(&ModelEntryConfig::enabled("claude-opus-5-5"), cursor),
        (Some(1_000_000), MetadataOrigin::ApiEquivalent)
    );
    assert_eq!(
        resolve(&ModelEntryConfig::enabled("claude-fable-5-1-high"), cursor),
        (Some(300_000), MetadataOrigin::ProviderDocs)
    );
    // Without a catalog the docs table is all there is.
    let without_catalog = resolve_model_metadata(
        &ModelEntryConfig::enabled("claude-opus-5-5-high"),
        &BTreeMap::new(),
        None,
        Some("cursor"),
        cursor,
    );
    assert_eq!(
        (without_catalog.context_window, without_catalog.origin),
        (Some(300_000), MetadataOrigin::ProviderDocs)
    );
    assert_eq!(
        resolve(&ModelEntryConfig::enabled("gpt-5-high"), cursor),
        (Some(400_000), MetadataOrigin::ApiEquivalent)
    );
    assert_eq!(
        resolve(&ModelEntryConfig::enabled("mystery-high"), cursor),
        (None, MetadataOrigin::Default)
    );
    let mut referenced = ModelEntryConfig::enabled("claude-opus-5-5-high");
    referenced.metadata_ref = Some("anthropic/claude-opus-5-5".into());
    assert_eq!(
        resolve(&referenced, cursor),
        (Some(1_000_000), MetadataOrigin::Catalog)
    );
    let mut manual = ModelEntryConfig::enabled("composer-2.5");
    manual.context_window = Some(123);
    assert_eq!(
        resolve(&manual, cursor),
        (Some(123), MetadataOrigin::Manual)
    );
    // Other providers never use Cursor's table.
    assert_eq!(
        resolve(&ModelEntryConfig::enabled("composer-2.5"), None),
        (None, MetadataOrigin::Default)
    );
}

#[tokio::test]
async fn cursor_alias_spellings_rank_after_every_exact_id() {
    // Given: the exact base ID and an alias spelling of the full ID both exist.
    let dir = tempfile::tempdir().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let data = serde_json::json!({"fetched_at": now, "api": {
        "openai": {"models": {
            "gpt-5-5": {"id": "gpt-5-5", "limit": {"context": 111, "output": 1}},
            "gpt-5.5-high": {"id": "gpt-5.5-high", "limit": {"context": 222, "output": 2}},
            "gpt-5.6": {"id": "gpt-5.6", "limit": {"context": 333, "output": 3}},
        }},
    }});
    std::fs::write(dir.path().join("models-dev.json"), data.to_string()).unwrap();
    let catalog = catalog::ModelCatalog::load_or_refresh(dir.path())
        .await
        .unwrap();
    let find = |id: &str| {
        resolve_catalog_match(
            &ModelEntryConfig::enabled(id),
            &catalog,
            Some("cursor"),
            Some(config::ProviderTypeConfig::Cursor),
        )
        .map(|(model, kind)| (model.context_window, kind))
    };

    // When/Then: the exact base wins over the alias of the full ID; an alias alone still
    // resolves, as API-equivalent; the sent ID is only looked up, never rewritten.
    assert_eq!(
        find("gpt-5-5-high"),
        Some((Some(111), CatalogMatch::ApiEquivalent))
    );
    assert_eq!(
        find("gpt-5-6-low"),
        Some((Some(333), CatalogMatch::ApiEquivalent))
    );
    assert_eq!(find("gpt-5.6"), Some((Some(333), CatalogMatch::Direct)));
}

/// Frozen copy of the image input map as it was before the capability table (#1992).
fn legacy_image_input_models(
    providers: &BTreeMap<String, ProviderProfileConfig>,
    catalog: &catalog::ModelCatalog,
) -> BTreeMap<String, bool> {
    let mut models = BTreeMap::new();
    for (name, profile) in providers {
        for entry in profile.models.iter().filter(|entry| entry.enabled) {
            let Some(metadata) =
                resolve_catalog_entry(entry, catalog, Some(name), Some(profile.provider_type))
            else {
                continue;
            };
            if metadata.modalities.input.is_empty() {
                continue;
            }
            models.insert(
                format!("{name}/{}", entry.id),
                metadata
                    .modalities
                    .input
                    .iter()
                    .any(|input| input == "image"),
            );
        }
    }
    models
}

#[tokio::test]
async fn image_input_maps_are_those_of_the_frozen_rule() {
    let deepseek = r#"{"deepseek": {"models": {
        "vision-model": {"id": "vision-model", "modalities": {"input": ["text", "image"], "output": ["text"]}},
        "text-model": {"id": "text-model", "modalities": {"input": ["text"], "output": ["text"]}},
        "unlisted-modalities": {"id": "unlisted-modalities"}
    }}}"#;
    // Every corpus ID, one disabled entry and one entry naming another catalog model.
    let mut entries: Vec<_> = crate::model_id_corpus::model_ids()
        .into_iter()
        .map(ModelEntryConfig::enabled)
        .collect();
    entries.push(ModelEntryConfig {
        enabled: false,
        ..ModelEntryConfig::enabled("gpt-4o")
    });
    entries.push(ModelEntryConfig {
        metadata_ref: Some("openai/gpt-4o".into()),
        ..ModelEntryConfig::enabled("referring-model")
    });
    let mut compared = 0;

    for api in [
        include_str!("../../../catalog/src/fixture.json"),
        include_str!("../compose/tests/image_input_catalog.json"),
        deepseek,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let api: serde_json::Value = serde_json::from_str(api).unwrap();
        let data = serde_json::json!({"fetched_at": now, "api": api});
        std::fs::write(dir.path().join("models-dev.json"), data.to_string()).unwrap();
        let catalog = catalog::ModelCatalog::load_or_refresh(dir.path())
            .await
            .unwrap();

        for provider_type in [
            config::ProviderTypeConfig::Anthropic,
            config::ProviderTypeConfig::AnthropicSubscription,
            config::ProviderTypeConfig::OpenAi,
            config::ProviderTypeConfig::OpenAiCodex,
            config::ProviderTypeConfig::GithubCopilot,
            config::ProviderTypeConfig::Openrouter,
            config::ProviderTypeConfig::OpenAiCompatible,
            config::ProviderTypeConfig::KimiSubscription,
            config::ProviderTypeConfig::Cursor,
            config::ProviderTypeConfig::OpenCodeGo,
            config::ProviderTypeConfig::Neuralwatt,
        ] {
            let profile = ProviderProfileConfig {
                provider_type,
                models: entries.clone(),
                ..ProviderProfileConfig::default()
            };
            let providers = BTreeMap::from([
                ("deepseek".to_owned(), profile.clone()),
                ("local".to_owned(), profile.clone()),
                ("openai".to_owned(), profile),
            ]);
            let models = image_input_models(&providers, &catalog);
            compared += models.len();

            assert_eq!(
                models,
                legacy_image_input_models(&providers, &catalog),
                "{provider_type:?}"
            );
        }
    }
    assert!(compared > 0, "the catalogs must decide at least one model");
}
