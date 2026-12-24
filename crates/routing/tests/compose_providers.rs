//! 設定からprovider群とRouterを一括構築する契約を検証します。

use std::collections::BTreeMap;
use std::sync::Arc;

use config::{
    ApiProtocolConfig, Config, CredentialRefConfig, LoadOptions, ProviderProfileConfig,
    ProviderTypeConfig, RoleBindingConfig, RouteCandidateConfig, RoutingConfig,
};
use model::{LogicalModelId, ModelCatalog};
use routing::factory::FactoryOptions;
use routing::{ComposeDeps, MapEnv, RoutingError, SessionAffinity, compose_providers};
use sandbox::credential::{CredentialStore, FileCredentialStore};

const PROFILE: &str = "local";
const MODEL: &str = "local-model";
const API_KEY: &str = "SENTINEL-API-KEY-79";
const API_KEY_ENV: &str = "LOCAL_API_KEY";

fn provider_config(provider_type: ProviderTypeConfig) -> ProviderProfileConfig {
    ProviderProfileConfig {
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
        provider_type,
        api_protocol: ApiProtocolConfig::OpenAiCompletions,
        base_url: "https://example.test/v1".to_string(),
        credential: CredentialRefConfig::Env {
            var: API_KEY_ENV.to_string(),
        },
        models: vec![config::types::provider::ModelEntryConfig::enabled(MODEL)],
        excluded_models: Vec::new(),
        default_model: MODEL.to_string(),
        edit_tool: None,
        show_quota: None,
        backend: None,
        sdk_live: None,
        sdk_fallback: None,
        max_concurrent_requests: None,
        supports_fast: false,
    }
}

fn config_with(provider_type: ProviderTypeConfig) -> Config {
    Config {
        providers: BTreeMap::from([(PROFILE.to_string(), provider_config(provider_type))]),
        ..Config::default()
    }
}

fn credential_store() -> Arc<dyn CredentialStore> {
    let directory = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    Arc::new(FileCredentialStore::open(directory.path()).expect("資格情報ストアを開ける"))
}

fn deps(env: MapEnv) -> ComposeDeps {
    ComposeDeps {
        credential_store: credential_store(),
        event_bus: None,
        env: Arc::new(env),
        catalog: ModelCatalog::new(),
        factory: FactoryOptions::default(),
    }
}

fn populated_env() -> MapEnv {
    MapEnv::from_iter([(API_KEY_ENV, API_KEY)])
}

// Given: 環境変数認証のproviderと未設定の環境 / When: compose / Then: profile名と変数名を持つMissingCredentialで全体を失敗させる
#[test]
fn compose_fails_when_environment_credential_is_missing() {
    let error = compose_providers(
        &config_with(ProviderTypeConfig::OpenAiCompatible),
        deps(MapEnv::default()),
    )
    .expect_err("未設定credentialを拒否する");

    assert_eq!(
        error,
        RoutingError::MissingCredential {
            profile: PROFILE.to_string(),
            var: API_KEY_ENV.to_string()
        }
    );
    assert!(!error.to_string().contains(API_KEY));
}

// Given: 空白だけの環境変数credential / When: compose / Then: EmptyCredentialで全体を失敗させる
#[test]
fn compose_fails_when_environment_credential_is_empty() {
    let error = compose_providers(
        &config_with(ProviderTypeConfig::OpenAiCompatible),
        deps(MapEnv::from_iter([(API_KEY_ENV, "  ")])),
    )
    .expect_err("空credentialを拒否する");

    assert_eq!(
        error,
        RoutingError::EmptyCredential {
            profile: PROFILE.to_string(),
            var: API_KEY_ENV.to_string()
        }
    );
}

// Given: 有効なproviderとworker用論理モデル / When: compose後にresolve / Then: 発見済みcatalogからdefault_modelへ解決する
#[test]
fn compose_builds_clients_and_router_with_discovered_models() {
    let mut config = config_with(ProviderTypeConfig::OpenAiCompatible);
    config.agents.worker = config::WorkerBindingConfig {
        base: RoleBindingConfig {
            models: vec![config::ChainEntryConfig::route("coding")],
            ..RoleBindingConfig::default()
        },
        ..config::WorkerBindingConfig::default()
    };
    config.routing.routes.insert(
        "coding".to_string(),
        vec![RouteCandidateConfig {
            profile: PROFILE.to_string(),
            model: None,
            auto: false,
            daybreak: Default::default(),
            speed: Default::default(),
        }],
    );
    let composed = compose_providers(&config, deps(populated_env())).expect("composeに成功する");
    let mut affinity = SessionAffinity::default();

    let resolved = composed
        .router
        .resolve(&mut affinity, "session-1", &LogicalModelId::from("coding"))
        .expect("worker論理モデルを解決できる");

    assert_eq!(resolved.profile, PROFILE);
    assert_eq!(resolved.model_id, MODEL);
    assert!(composed.provider(PROFILE).is_some());
    assert!(!composed.is_empty());
}

// Given: routing.routesが空 / When: compose後にresolve / Then: 起動を妨げず未設定のroleを拒否する
#[test]
fn compose_does_not_synthesize_default_role_routes() {
    let composed = compose_providers(
        &config_with(ProviderTypeConfig::OpenAiCompatible),
        deps(populated_env()),
    )
    .expect("空routeでもcomposeに成功する");

    let error = composed
        .router
        .resolve(
            &mut SessionAffinity::default(),
            "session-default",
            &LogicalModelId::from("orchestrator"),
        )
        .expect_err("default routeを合成しない");
    assert_eq!(
        error,
        RoutingError::UnknownLogicalModel("orchestrator".to_string())
    );
}

// Given: 有効なproviderと空route / When: role名や任意の名前を解決 / Then: 全てUnknownLogicalModelになる
#[test]
fn compose_with_empty_routes_rejects_role_and_arbitrary_names() {
    let mut config = config_with(ProviderTypeConfig::OpenAiCompatible);
    config.agents.worker.base.models = vec![config::ChainEntryConfig::route("coding")];
    let composed = compose_providers(&config, deps(populated_env()))
        .expect("agent bindingにrouteがなくてもcomposeに成功する");

    assert!(composed.provider(PROFILE).is_some());
    for logical in [
        "orchestrator",
        "explorer",
        "worker",
        "reviewer",
        "web_researcher",
        "planner",
        "advisor",
        "multimodal_looker",
        "coding",
        "arbitrary-model",
    ] {
        let error = composed
            .router
            .resolve(
                &mut SessionAffinity::default(),
                "session-empty",
                &LogicalModelId::from(logical),
            )
            .expect_err("未設定の論理モデルを拒否する");
        assert_eq!(
            error,
            RoutingError::UnknownLogicalModel(logical.to_string())
        );
    }
}

// Given: 明示的routeだけを持つ設定 / When: compose / Then: routeを合成せず指定内容をそのまま使う
#[test]
fn compose_respects_explicit_routes() {
    let mut config = config_with(ProviderTypeConfig::OpenAiCompatible);
    config.routing = RoutingConfig {
        cooldown: Default::default(),
        fallback: Default::default(),
        routes: BTreeMap::from([(
            "custom".to_string(),
            vec![RouteCandidateConfig {
                profile: PROFILE.to_string(),
                model: None,
                auto: false,
                daybreak: Default::default(),
                speed: Default::default(),
            }],
        )]),
    };
    let composed = compose_providers(&config, deps(populated_env())).expect("composeに成功する");
    let resolved = composed
        .router
        .resolve(
            &mut SessionAffinity::default(),
            "session-custom",
            &LogicalModelId::from("custom"),
        )
        .expect("明示的routeを解決できる");

    let error = composed
        .router
        .resolve(
            &mut SessionAffinity::default(),
            "session-explicit",
            &LogicalModelId::from("orchestrator"),
        )
        .expect_err("未指定routeは合成されない");

    assert_eq!(resolved.profile, PROFILE);
    assert_eq!(resolved.model_id, MODEL);
    assert_eq!(
        error,
        RoutingError::UnknownLogicalModel("orchestrator".to_string())
    );
}

// Given: providerが0件 / When: compose / Then: NoProvidersを返す
#[test]
fn compose_rejects_zero_providers() {
    let error = compose_providers(&Config::default(), deps(MapEnv::default()))
        .expect_err("provider無しを拒否する");

    assert_eq!(error, RoutingError::NoProviders);
}

// Given: map内に未対応github-copilot provider / When: compose / Then: 一件でも未対応なら全体を失敗させる
#[test]
fn compose_fails_closed_for_unsupported_provider_type() {
    let error = compose_providers(
        &config_with(ProviderTypeConfig::GithubCopilot),
        deps(populated_env()),
    )
    .expect_err("未対応providerを拒否する");

    assert_eq!(
        error,
        RoutingError::UnsupportedProviderType {
            provider_type: "github-copilot".to_string()
        }
    );
}

// Given: APIキーを解決済みのComposedProvider / When: Debug出力 / Then: auth値を一切含めない
#[test]
fn composed_provider_debug_never_contains_api_key() {
    let composed = compose_providers(
        &config_with(ProviderTypeConfig::OpenAiCompatible),
        deps(populated_env()),
    )
    .expect("composeに成功する");

    let rendered = format!(
        "{:?}",
        composed.provider(PROFILE).expect("providerが存在する")
    );

    assert!(!rendered.contains(API_KEY));
    assert!(!rendered.contains("ProviderAuth"));
}

// Given: typeとapi_key_env sugarを使う.agents/evorch/config.toml / When: Config::load後にcompose / Then: 正規化済み設定から成功する
#[test]
fn loaded_sugar_config_composes_across_crates() {
    let temporary = tempfile::tempdir().expect("一時ディレクトリを作成できる");
    let project = temporary.path().join("project");
    std::fs::create_dir_all(project.join(config::PROJECT_CONFIG_DIR))
        .expect("project directoryを作成できる");
    std::fs::write(
        config::project_main_config_path(&project),
        format!(
            r#"[providers.{PROFILE}]
type = "openai-compatible"
base_url = "https://example.test/v1"
api_key_env = "{API_KEY_ENV}"
models = ["{MODEL}"]
default_model = "{MODEL}"
"#
        ),
    )
    .expect("設定を書き込める");
    let loaded = Config::load(&LoadOptions {
        user_config_dir: Some(project.join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..LoadOptions::default()
    })
    .expect("sugar設定を読み込める");

    let composed = compose_providers(&loaded, deps(populated_env())).expect("composeに成功する");

    assert!(composed.provider(PROFILE).is_some());
}

// Given: type = "openai" と OPENAI_API_KEY だけのsugar設定 / When: 設定を解析してcompose
// Then: openai-responses・公式base URL・OPENAI_API_KEY参照の既定でproviderを構築する
#[test]
fn openai_sugar_config_composes_with_responses_defaults() {
    let config: Config = serde_json::from_value(serde_json::json!({
        "providers": {PROFILE: {"type": "openai", "api_key_env": "OPENAI_API_KEY"}}
    }))
    .expect("openai sugar設定を解析できる");

    let composed = compose_providers(
        &config,
        deps(MapEnv::from_iter([("OPENAI_API_KEY", API_KEY)])),
    )
    .expect("openai providerをcomposeできる");

    let provider = composed.provider(PROFILE).expect("providerが存在する");
    assert_eq!(provider.profile.provider_type, model::ProviderType::OpenAi);
    assert_eq!(
        provider.profile.api_protocol,
        model::ApiProtocol::OpenAiResponses
    );
    assert_eq!(provider.profile.base_url, "https://api.openai.com/v1");
    assert_eq!(
        provider.profile.credential,
        routing::CredentialRef::Env {
            var: "OPENAI_API_KEY".to_string()
        }
    );
}
