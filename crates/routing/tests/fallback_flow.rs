//! ピン → 解決 → フォールバック → 再解決の一連の流れを公開 API 経由で検証します。

use model::{
    Availability, CatalogCapabilities, CatalogEntry, CatalogSource, LogicalModelId, ModelCatalog,
    ProviderType,
};
use routing::{FallbackCycle, FallbackStep, ProviderProfile, Router, SessionAffinity};

fn profile(name: &str, default_model: &str) -> ProviderProfile {
    let profile_config = config::ProviderProfileConfig {
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
        provider_type: config::ProviderTypeConfig::OpenAi,
        api_protocol: config::ApiProtocolConfig::OpenAiResponses,
        base_url: "https://api.example.test".to_string(),
        credential: config::CredentialRefConfig::Env {
            var: "API_KEY".to_string(),
        },
        models: vec![config::types::provider::ModelEntryConfig::enabled(
            default_model,
        )],
        excluded_models: Vec::new(),
        default_model: default_model.to_string(),
        edit_tool: None,
        show_quota: None,
        backend: None,
        sdk_live: None,
        sdk_fallback: None,
        max_concurrent_requests: None,
        supports_fast: false,
    };
    ProviderProfile::try_from((name, &profile_config)).expect("有効な設定は変換できる")
}

fn candidate(profile: &str) -> config::RouteCandidateConfig {
    config::RouteCandidateConfig {
        profile: profile.to_string(),
        model: None,
        auto: false,
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

fn catalog_entry(model_id: &str) -> CatalogEntry {
    CatalogEntry {
        model_id: model_id.to_string(),
        provider: ProviderType::OpenAi,
        context_window: 64_000,
        max_output_tokens: 8_000,
        capabilities: CatalogCapabilities {
            tool_calling: true,
            reasoning: false,
            prompt_cache: false,
        },
        price: None,
        availability: Availability::Available,
        source: CatalogSource::ModelsDev,
        attributes_confirmed: true,
    }
}

fn catalog(model_ids: &[&str]) -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    for model_id in model_ids {
        catalog.merge_models_dev(vec![catalog_entry(model_id)]);
    }
    catalog
}

// Given: 2 候補 (primary, secondary) を宣言順に持つルーティング構成とピンなしセッション
// When: 解決してピンされたプロファイルを失敗扱いでフォールバックし、成功した次候補をピンして再度解決する
// Then: 次候補が返り、再解決は再ピンされたフォールバック先を返す
#[test]
fn fallback_after_pin_resolve_roundtrip() {
    let profiles = vec![
        profile("primary", "model-a"),
        profile("secondary", "model-b"),
    ];
    let routing = config::RoutingConfig {
        cooldown: Default::default(),
        fallback: Default::default(),
        routes: [(
            "summary".to_string(),
            vec![candidate("primary"), candidate("secondary")],
        )]
        .into_iter()
        .collect(),
    };
    let catalog = catalog(&["model-a", "model-b"]);
    let router =
        Router::new(profiles, &routing, catalog).expect("有効な構成で Router を構築できる");
    let mut affinity = SessionAffinity::default();

    let resolved = router
        .resolve(&mut affinity, "session-1", &LogicalModelId::from("summary"))
        .expect("宣言順先頭の候補へ解決できる");
    assert_eq!(resolved.profile, "primary");
    assert_eq!(
        affinity
            .pinned("session-1", "summary")
            .map(|pin| (pin.profile.as_str(), pin.model.as_str())),
        Some(("primary", "model-a")),
        "解決勝者がピンされる"
    );

    let chain = router
        .chain("summary", &[config::ChainEntryConfig::route("summary")])
        .expect("chain");
    let mut cycle = FallbackCycle::new(&chain, 0);
    cycle.record_failure(0, true, None);
    let FallbackStep::Try(position) = cycle.next(&router, &chain, std::time::Duration::ZERO) else {
        panic!("失敗プロファイルの次候補へフォールバックできる");
    };
    assert_eq!(chain.member(position).target.profile, "secondary");
    routing::pin(&mut affinity, "session-1", &chain, position);

    let resolved_again = router
        .resolve(&mut affinity, "session-1", &LogicalModelId::from("summary"))
        .expect("再ピンされたプロファイルで解決できる");
    assert_eq!(resolved_again.profile, "secondary");
    assert_eq!(resolved_again.model_id, "model-b");
}
