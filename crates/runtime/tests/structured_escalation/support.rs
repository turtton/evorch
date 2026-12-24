use std::{collections::BTreeMap, sync::Arc, time::Duration};

use config::{
    ApiProtocolConfig, Config, CredentialRefConfig, ProviderProfileConfig, ProviderTypeConfig,
};
use routing::{ComposeDeps, MapEnv, factory::FactoryOptions};
use runtime::AgentModel;
use runtime::compose::SwitchableModel;
use sandbox::credential::{CredentialStore, FileCredentialStore, Secret};

use super::{MODEL, REVIEW_MODEL};

const KEY_ENV: &str = "EVORCH_STRUCTURED_REVIEW_KEY";

pub(super) struct Harness {
    pub(super) bus: Arc<event_bus::EventBus>,
    _directory: tempfile::TempDir,
    pub(super) model: Arc<dyn AgentModel>,
}

pub(super) struct ReviewAdapterModel {
    pub(super) reviewer: Arc<dyn AgentModel>,
    pub(super) conversation: super::runtime_support::ScriptedModel,
}

#[async_trait::async_trait]
impl AgentModel for ReviewAdapterModel {
    async fn complete(
        &self,
        invocation: &runtime::AgentInvocationContext,
        role: runtime::Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        self.conversation
            .complete(invocation, role, messages, tools)
            .await
    }

    async fn complete_structured(
        &self,
        invocation: &runtime::AgentInvocationContext,
        role: runtime::Role,
        messages: &[providers::Message],
        schema: &providers::JsonSchema,
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        self.reviewer
            .complete_structured(invocation, role, messages, schema)
            .await
    }

    fn selected_model(&self, role: runtime::Role, category: Option<&str>) -> String {
        self.reviewer.selected_model(role, category)
    }
}

pub(super) fn harness(base_url: &str, codex: bool, timeout: Duration) -> Harness {
    harness_with_model(base_url, codex, timeout, MODEL)
}

pub(super) fn harness_with_reviewer_model(base_url: &str, timeout: Duration) -> Harness {
    harness_with_model(base_url, false, timeout, REVIEW_MODEL)
}

fn harness_with_model(
    base_url: &str,
    codex: bool,
    timeout: Duration,
    review_model: &str,
) -> Harness {
    let directory = tempfile::tempdir().expect("test directory");
    let store = Arc::new(
        FileCredentialStore::open(directory.path().join("credentials")).expect("credential store"),
    );
    store
        .set(
            "test-account",
            &Secret::from(
                mock_openai::codex_auth::siwc_record_for(
                    base_url,
                    "access",
                    "refresh",
                    "acc",
                    mock_openai::codex_auth::FAR_FUTURE_EXP,
                )
                .to_string(),
            ),
        )
        .expect("test tokens");
    let profile = ProviderProfileConfig {
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
        provider_type: if codex {
            ProviderTypeConfig::OpenAiCodex
        } else {
            ProviderTypeConfig::OpenAiCompatible
        },
        api_protocol: if codex {
            ApiProtocolConfig::OpenAiCodexResponses
        } else {
            ApiProtocolConfig::OpenAiCompletions
        },
        base_url: base_url.into(),
        credential: if codex {
            CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: "test-account".into(),
            }
        } else {
            CredentialRefConfig::Env {
                var: KEY_ENV.into(),
            }
        },
        models: [MODEL, review_model]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(config::ModelEntryConfig::enabled)
            .collect(),
        excluded_models: vec![],
        default_model: MODEL.into(),
        edit_tool: None,
        show_quota: None,
        backend: None,
        sdk_live: None,
        sdk_fallback: None,
        max_concurrent_requests: None,
        supports_fast: false,
    };
    let mut config = Config {
        providers: BTreeMap::from([("local".into(), profile)]),
        routing: config::RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: BTreeMap::from([
                (
                    "worker".into(),
                    vec![config::RouteCandidateConfig {
                        profile: "local".into(),
                        model: Some(MODEL.into()),
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    }],
                ),
                (
                    "web_researcher".into(),
                    vec![config::RouteCandidateConfig {
                        profile: "local".into(),
                        model: Some(MODEL.into()),
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    }],
                ),
                (
                    "reviewer-audit".into(),
                    vec![config::RouteCandidateConfig {
                        profile: "local".into(),
                        model: Some(review_model.into()),
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    }],
                ),
            ]),
        },
        ..Config::default()
    };
    // Nondefault settings make accidental regeneration of the fallback request visible.
    config.agents.worker.base.generation.temperature = Some(0.9);
    config.agents.worker.base.generation.max_tokens = Some(111);
    config.agents.reviewer.generation.temperature = Some(0.7);
    config.agents.reviewer.generation.max_tokens = Some(444);
    config.agents.reviewer.categories.insert(
        "tool-execution".into(),
        config::CategoryBindingConfig {
            models: vec![config::ChainEntryConfig::route("reviewer-audit")],
            generation: config::GenerationOverridesConfig {
                temperature: Some(0.25),
                max_tokens: Some(321),
            },
            ..Default::default()
        },
    );
    let bus = Arc::new(event_bus::EventBus::new(256));
    let model = runtime::compose::compose_routed_model(
        &config,
        ComposeDeps {
            credential_store: store,
            event_bus: Some(bus.clone()),
            env: Arc::new(MapEnv::from_iter([(KEY_ENV, "test-key")])),
            catalog: model::ModelCatalog::new(),
            factory: FactoryOptions {
                auth_base_url_override: Some(base_url.into()),
                codex_profile_base_url_for_tests: true,
                request_timeout: Some(timeout),
                ..Default::default()
            },
        },
        Some(test_support::model_catalog_dir()),
    )
    .expect("routed model");
    Harness {
        bus,
        _directory: directory,
        // Production UI wraps routed models; structured requests must cross this seam.
        model: Arc::new(SwitchableModel::new(model)),
    }
}

pub(super) fn harness_fallback(base_url: &str, timeout: Duration) -> Harness {
    const KEY0: &str = "EVORCH_STRUCTURED_REVIEW_KEY0";
    const KEY1: &str = "EVORCH_STRUCTURED_REVIEW_KEY1";

    let directory = tempfile::tempdir().expect("test directory");
    let store = Arc::new(
        FileCredentialStore::open(directory.path().join("credentials")).expect("credential store"),
    );
    let profiles = [("local-0", KEY0), ("local-1", KEY1)];
    let mut config = Config {
        providers: profiles
            .iter()
            .map(|(name, key)| {
                (
                    (*name).into(),
                    ProviderProfileConfig {
                        stop_at_quota_used_percent: None,
                        stop_below_balance_usd: None,
                        management_credential: None,
                        provider_type: ProviderTypeConfig::OpenAiCompatible,
                        api_protocol: ApiProtocolConfig::OpenAiCompletions,
                        base_url: base_url.into(),
                        credential: CredentialRefConfig::Env { var: (*key).into() },
                        models: vec![config::ModelEntryConfig::enabled(MODEL)],
                        excluded_models: vec![],
                        default_model: MODEL.into(),
                        edit_tool: None,
                        show_quota: None,
                        backend: None,
                        sdk_live: None,
                        sdk_fallback: None,
                        max_concurrent_requests: None,
                        supports_fast: false,
                    },
                )
            })
            .collect(),
        routing: config::RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: BTreeMap::from([
                (
                    "worker".into(),
                    profiles
                        .iter()
                        .map(|(name, _)| config::RouteCandidateConfig {
                            profile: (*name).into(),
                            model: None,
                            auto: false,
                            daybreak: Default::default(),
                            speed: Default::default(),
                        })
                        .collect(),
                ),
                (
                    "reviewer-audit".into(),
                    profiles
                        .iter()
                        .map(|(name, _)| config::RouteCandidateConfig {
                            profile: (*name).into(),
                            model: None,
                            auto: false,
                            daybreak: Default::default(),
                            speed: Default::default(),
                        })
                        .collect(),
                ),
            ]),
        },
        ..Config::default()
    };
    config.agents.worker.base.generation.temperature = Some(0.9);
    config.agents.worker.base.generation.max_tokens = Some(111);
    config.agents.reviewer.generation.temperature = Some(0.7);
    config.agents.reviewer.generation.max_tokens = Some(444);
    config.agents.reviewer.categories.insert(
        "tool-execution".into(),
        config::CategoryBindingConfig {
            models: vec![config::ChainEntryConfig::route("reviewer-audit")],
            generation: config::GenerationOverridesConfig {
                temperature: Some(0.25),
                max_tokens: Some(321),
            },
            ..Default::default()
        },
    );
    let bus = Arc::new(event_bus::EventBus::new(256));
    let model = runtime::compose::compose_routed_model(
        &config,
        ComposeDeps {
            credential_store: store,
            event_bus: Some(bus.clone()),
            env: Arc::new(MapEnv::from_iter([(KEY0, "key-0"), (KEY1, "key-1")])),
            catalog: model::ModelCatalog::new(),
            factory: FactoryOptions {
                request_timeout: Some(timeout),
                ..FactoryOptions::default()
            },
        },
        Some(test_support::model_catalog_dir()),
    )
    .expect("routed fallback model");
    Harness {
        bus,
        _directory: directory,
        model: Arc::new(SwitchableModel::new(model)),
    }
}
