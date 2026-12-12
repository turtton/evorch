//! Model discovery for a saved provider: what the core asks the provider's
//! endpoint and how the answer is bounded.
//!
//! Everything a fetch needs comes from the saved file and the credential the
//! running core already holds (`routing::compose_provider`: the same token
//! stores and refresh locks as the models the runs use), never from the client.
//! The one exception is a draft ([`super::draft`]): the key typed for a provider that is
//! not saved, used for that fetch alone.
//! The network wait runs outside every lock of the settings area, under a
//! deadline, so a provider that never answers ends as a failed operation and
//! delays no save.
use super::draft::{DraftKeyStore, FetchCredential};
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};
use workbench_protocol::{
    ids::OperationId,
    limits::MAX_NAME_BYTES,
    namespaces::settings::{
        AccountCapabilities, CapabilityState, MAX_MODELS, ModelCapabilities,
        ProviderModelCandidates,
        provider_models::{MAX_EFFORT_BYTES, MAX_EFFORTS},
    },
};

/// The longest a fetch may take before it ends as failed.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(25);

/// Why a fetch found nothing. Messages are fixed, bounded sentences: a
/// provider's answer, a URL or a credential is never quoted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchFailure {
    /// This kind of provider has no discovery.
    Unsupported,
    Failed(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchedModels {
    pub ids: Vec<String>,
    pub catalog: Option<Vec<providers::CodexModelInfo>>,
    pub display_names: Option<Vec<providers::ModelDisplayName>>,
}

impl From<Vec<String>> for FetchedModels {
    fn from(ids: Vec<String>) -> Self {
        Self {
            ids,
            catalog: None,
            display_names: None,
        }
    }
}

pub type FetchFuture = Pin<Box<dyn Future<Output = Result<FetchedModels, FetchFailure>> + Send>>;

/// Ask the provider `name` (as the saved file holds it) for its model ids.
pub type ModelFetcher = Arc<
    dyn Fn(String, config::ProviderProfileConfig, FetchCredential) -> FetchFuture + Send + Sync,
>;

/// The discovery a settings area runs and the deadline it runs under.
#[derive(Clone)]
pub struct ModelFetch {
    pub fetcher: ModelFetcher,
    pub timeout: Duration,
}

impl ModelFetch {
    /// Discovery through the credential store the runs read.
    /// `codex_lock_dir` is where the cross-process locks of Codex credentials live.
    pub fn production(
        credentials: Arc<dyn sandbox::CredentialStore>,
        codex_lock_dir: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            fetcher: Arc::new(move |name, profile, credential| {
                let options = routing::factory::FactoryOptions {
                    codex_lock_dir: codex_lock_dir.clone(),
                    ..routing::factory::FactoryOptions::default()
                };
                let (credentials, draft) = match credential {
                    FetchCredential::Saved => (credentials.clone(), false),
                    FetchCredential::Draft(key) => (
                        Arc::new(DraftKeyStore(key)) as Arc<dyn sandbox::CredentialStore>,
                        true,
                    ),
                };
                Box::pin(async move {
                    // A draft reads no environment variable: its only credential is its key.
                    if draft {
                        fetch(
                            &name,
                            &profile,
                            &credentials,
                            &routing::MapEnv::default(),
                            &options,
                        )
                        .await
                    } else {
                        fetch(
                            &name,
                            &profile,
                            &credentials,
                            &routing::ProcessEnv,
                            &options,
                        )
                        .await
                    }
                })
            }),
            timeout: FETCH_TIMEOUT,
        }
    }

    /// A service that discovers nothing: every fetch is unsupported.
    pub fn unsupported() -> Self {
        Self {
            fetcher: Arc::new(|_, _, _| Box::pin(async { Err(FetchFailure::Unsupported) })),
            timeout: FETCH_TIMEOUT,
        }
    }
}

fn failed(sentence: &str) -> FetchFailure {
    FetchFailure::Failed(sentence.into())
}

async fn fetch(
    name: &str,
    profile: &config::ProviderProfileConfig,
    credentials: &Arc<dyn sandbox::CredentialStore>,
    env: &dyn routing::EnvLookup,
    options: &routing::factory::FactoryOptions,
) -> Result<FetchedModels, FetchFailure> {
    let composed = routing::compose_provider(name, profile, credentials, None, env, options)
        .map_err(|error| match error {
            routing::RoutingError::UnsupportedProviderType { .. } => FetchFailure::Unsupported,
            routing::RoutingError::MissingCredential { .. }
            | routing::RoutingError::EmptyCredential { .. }
            | routing::RoutingError::MissingKeyringCredential { .. } => {
                failed("no credential is available for this provider; sign in or set its key first")
            }
            _ => failed("the provider could not be set up"),
        })?;
    let listed = match composed.client.list_model_catalog(&composed.auth).await {
        Ok(Some(catalog)) => Ok(FetchedModels {
            ids: catalog
                .iter()
                .filter(|model| model.listed)
                .map(|model| model.slug.clone())
                .collect(),
            catalog: Some(catalog),
            display_names: None,
        }),
        Ok(None) => match composed
            .client
            .list_models_with_display_names(&composed.auth)
            .await
        {
            Ok(Some(models)) => Ok(FetchedModels {
                ids: models.iter().map(|model| model.id.clone()).collect(),
                catalog: None,
                display_names: Some(models),
            }),
            Ok(None) => match composed.client.list_models(&composed.auth).await {
                Ok(Some(models)) => Ok(models.into()),
                Ok(None) => providers::list_models(&composed.profile.base_url, &composed.auth)
                    .await
                    .map(Into::into),
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    listed.map_err(|error| match error {
        providers::ProviderError::Http { status, .. } => {
            FetchFailure::Failed(format!("the provider answered HTTP {status}"))
        }
        providers::ProviderError::RateLimited { .. } => failed("the provider is rate limiting"),
        providers::ProviderError::Timeout => failed("the provider did not answer in time"),
        _ => failed("the provider could not be reached or its answer could not be read"),
    })
}

/// The ids a client may be offered: well-formed, sorted, without duplicates and
/// at most [`MAX_MODELS`] of them (`true`: more were dropped).
pub(super) fn bound(models: Vec<String>) -> (Vec<String>, bool) {
    let mut models: Vec<String> = models
        .into_iter()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty() && id.len() <= MAX_NAME_BYTES && !id.contains(char::is_control))
        .collect();
    models.sort();
    models.dedup();
    let truncated = models.len() > MAX_MODELS;
    models.truncate(MAX_MODELS);
    (models, truncated)
}

pub(super) fn candidates(
    operation_id: OperationId,
    provider: String,
    fetched: FetchedModels,
) -> ProviderModelCandidates {
    let FetchedModels {
        ids,
        catalog,
        display_names,
    } = fetched;
    let (models, truncated) = bound(ids);
    let (details, account) = match &catalog {
        Some(catalog) => (details_of(catalog, &models), Some(account_of(catalog))),
        None => (
            display_names
                .as_deref()
                .map(|names| display_names_of(names, &models))
                .unwrap_or_default(),
            None,
        ),
    };
    ProviderModelCandidates {
        operation_id,
        provider,
        models,
        truncated,
        details,
        account,
    }
}

fn state_of(support: providers::CatalogSupport) -> CapabilityState {
    match support {
        providers::CatalogSupport::Supported => CapabilityState::Supported,
        providers::CatalogSupport::Unsupported => CapabilityState::Unsupported,
        providers::CatalogSupport::Unknown => CapabilityState::Unknown,
    }
}

/// Counted over the whole catalog: a model the list hides or cuts still counts.
fn account_of(catalog: &[providers::CodexModelInfo]) -> AccountCapabilities {
    let state = |program| state_of(providers::account_daybreak_support(catalog, program));
    AccountCapabilities {
        daybreak_blue: state(providers::DaybreakProgram::Blue),
        daybreak_red: state(providers::DaybreakProgram::Red),
    }
}

/// One entry per offered id, with bounded labels and efforts.
fn details_of(catalog: &[providers::CodexModelInfo], offered: &[String]) -> Vec<ModelCapabilities> {
    offered
        .iter()
        .filter_map(|id| {
            let info = catalog.iter().find(|info| info.slug.trim() == id)?;
            let tier = |tier| state_of(info.service_tier_support(tier));
            let program = |program| state_of(info.daybreak_support(program));
            Some(ModelCapabilities {
                id: id.clone(),
                display_name: info
                    .display_name
                    .as_deref()
                    .and_then(|name| bounded_label(name, MAX_NAME_BYTES)),
                reasoning_efforts: info
                    .display_reasoning_levels
                    .iter()
                    .filter_map(|effort| bounded_label(effort, MAX_EFFORT_BYTES))
                    .take(MAX_EFFORTS)
                    .collect(),
                default_reasoning_effort: info
                    .display_default_reasoning_level
                    .as_deref()
                    .and_then(|effort| bounded_label(effort, MAX_EFFORT_BYTES)),
                fast: tier(providers::SERVICE_TIER_PRIORITY),
                ultrafast: tier(providers::SERVICE_TIER_ULTRAFAST),
                daybreak_blue: program(providers::DaybreakProgram::Blue),
                daybreak_red: program(providers::DaybreakProgram::Red),
            })
        })
        .collect()
}

fn display_names_of(
    names: &[providers::ModelDisplayName],
    offered: &[String],
) -> Vec<ModelCapabilities> {
    offered
        .iter()
        .filter_map(|id| {
            let name = names
                .iter()
                .find(|model| model.id == *id)?
                .display_name
                .as_deref()
                .and_then(|name| bounded_label(name, MAX_NAME_BYTES))?;
            Some(ModelCapabilities {
                id: id.clone(),
                display_name: Some(name),
                reasoning_efforts: Vec::new(),
                default_reasoning_effort: None,
                fast: CapabilityState::Unknown,
                ultrafast: CapabilityState::Unknown,
                daybreak_blue: CapabilityState::Unknown,
                daybreak_red: CapabilityState::Unknown,
            })
        })
        .collect()
}

fn bounded_label(text: &str, limit: usize) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text.len() <= limit && !text.contains(char::is_control))
        .then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sandbox::{CredentialStore, FileCredentialStore, Secret};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn discovery_checks_the_profiles_oauth_account_and_hides_http_error_bodies() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer account-access-token"))
            .respond_with(ResponseTemplate::new(502).set_body_string("private provider detail"))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FileCredentialStore::open(dir.path()).unwrap());
        let discovery = ModelFetch::production(store.clone(), None);
        let profile = config::ProviderProfileConfig {
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            provider_type: config::ProviderTypeConfig::AnthropicSubscription,
            api_protocol: config::ApiProtocolConfig::AnthropicMessages,
            base_url: server.uri(),
            credential: config::CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: "oauth-account".into(),
            },
            models: vec![config::types::provider::ModelEntryConfig::enabled(
                "claude-test",
            )],
            excluded_models: vec![],
            default_model: "claude-test".into(),
            edit_tool: None,
            show_quota: None,
            backend: Some(config::ProviderBackendConfig::Native),
            sdk_live: None,
            sdk_fallback: None,
            max_concurrent_requests: None,
        };
        let fetch = || {
            (discovery.fetcher)(
                "profile-name".into(),
                profile.clone(),
                FetchCredential::Saved,
            )
        };
        let bundle = |access_token: &str, expires_at: u64| {
            Secret::from(
                serde_json::json!({
                    "access_token": access_token,
                    "refresh_token": "",
                    "expires_at": expires_at,
                })
                .to_string(),
            )
        };
        store
            .set("profile-name", &bundle("other-access-token", u64::MAX))
            .unwrap();

        let expected_failure = |message: &str| Err(FetchFailure::Failed(message.into()));
        let unusable =
            expected_failure("the provider could not be reached or its answer could not be read");
        assert_eq!(fetch().await, unusable, "missing OAuth credential");
        store
            .set(
                "oauth-account",
                &Secret::from("invalid OAuth bundle".to_owned()),
            )
            .unwrap();
        assert_eq!(fetch().await, unusable, "invalid OAuth credential");
        // An empty refresh token exercises expiry without contacting a live issuer.
        store
            .set("oauth-account", &bundle("expired-access-token", 0))
            .unwrap();
        assert_eq!(
            fetch().await,
            expected_failure("the provider answered HTTP 401"),
            "expired OAuth credential"
        );
        assert!(server.received_requests().await.unwrap().is_empty());

        store
            .set("oauth-account", &bundle("account-access-token", u64::MAX))
            .unwrap();
        assert_eq!(
            fetch().await,
            expected_failure("the provider answered HTTP 502"),
            "the wire failure uses the status, not the provider body"
        );
    }

    #[tokio::test]
    async fn discovery_returns_anthropic_api_display_names() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("x-api-key", "anthropic-api-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{
                    "id": "claude-sonnet-4-20250514",
                    "display_name": "Claude Sonnet 4"
                }],
                "has_more": false
            })))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FileCredentialStore::open(dir.path()).unwrap());
        store
            .set(
                "anthropic-api-account",
                &Secret::from("anthropic-api-token".to_owned()),
            )
            .unwrap();
        let profile = config::ProviderProfileConfig {
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            provider_type: config::ProviderTypeConfig::Anthropic,
            api_protocol: config::ApiProtocolConfig::AnthropicMessages,
            base_url: format!("{}/v1", server.uri()),
            credential: config::CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: "anthropic-api-account".into(),
            },
            models: vec![config::types::provider::ModelEntryConfig::enabled(
                "claude-sonnet-4-20250514",
            )],
            excluded_models: vec![],
            default_model: "claude-sonnet-4-20250514".into(),
            edit_tool: None,
            show_quota: None,
            backend: None,
            sdk_live: None,
            sdk_fallback: None,
            max_concurrent_requests: None,
        };
        let discovery = ModelFetch::production(store, None);
        let fetched = (discovery.fetcher)("profile-name".into(), profile, FetchCredential::Saved)
            .await
            .unwrap();
        let found = candidates(
            OperationId::new("op").unwrap(),
            "profile-name".into(),
            fetched,
        );

        assert_eq!(found.models, ["claude-sonnet-4-20250514"]);
        assert_eq!(found.details.len(), 1);
        assert_eq!(
            found.details[0].display_name.as_deref(),
            Some("Claude Sonnet 4")
        );
        assert!(found.account.is_none());
    }

    #[tokio::test]
    async fn codex_candidates_carry_capabilities_and_count_the_account_before_the_cut() {
        let server = MockServer::start().await;
        let mut models: Vec<serde_json::Value> = (0..MAX_MODELS + 2)
            .map(|i| serde_json::json!({"slug": format!("m{i:04}")}))
            .collect();
        models[0] = serde_json::json!({
            "slug": "m0000", "display_name": " GPT Zero ",
            "default_reasoning_level": "low",
            "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}],
            "service_tiers": [{"id": "priority"}, {"id": "ultrafast"}],
            "available_access_programs": {"cyber": ["standard", "daybreak_blue"]}
        });
        models[1] = serde_json::json!({
            "slug": "m0001", "service_tiers": [],
            "available_access_programs": {"cyber": ["standard"]}
        });
        // Past the cut, and hidden: only the account summary can see it.
        let last = models.len() - 1;
        models[last] = serde_json::json!({
            "slug": "zz-hidden", "visibility": "hide",
            "available_access_programs": {"cyber": ["daybreak_red"]}
        });
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "models": models })),
            )
            .mount(&server)
            .await;
        let catalog = providers::list_codex_models_with_cache(
            &providers::CodexCatalogCache::new(),
            &server.uri(),
            &providers::ProviderAuth::new("token"),
            "account",
        )
        .await
        .unwrap();
        let ids = catalog.iter().map(|model| model.slug.clone()).collect();

        let found = candidates(
            OperationId::new("op").unwrap(),
            "codex".into(),
            FetchedModels {
                ids,
                catalog: Some(catalog),
                display_names: None,
            },
        );

        assert!(found.truncated);
        assert!(!found.models.contains(&"zz-hidden".to_owned()));
        assert_eq!(found.details.len(), MAX_MODELS);
        let zero = &found.details[0];
        assert_eq!(zero.display_name.as_deref(), Some("GPT Zero"));
        assert_eq!(zero.reasoning_efforts, ["low", "high"]);
        assert_eq!(zero.default_reasoning_effort.as_deref(), Some("low"));
        assert_eq!(
            (zero.fast, zero.ultrafast),
            (CapabilityState::Supported, CapabilityState::Supported)
        );
        assert_eq!(
            (zero.daybreak_blue, zero.daybreak_red),
            (CapabilityState::Supported, CapabilityState::Unsupported)
        );
        let one = &found.details[1];
        assert_eq!(
            (one.fast, one.daybreak_blue),
            (CapabilityState::Unsupported, CapabilityState::Unsupported),
            "an advertised empty tier list is a refusal"
        );
        assert_eq!(
            found.account,
            Some(AccountCapabilities {
                daybreak_blue: CapabilityState::Supported,
                daybreak_red: CapabilityState::Supported,
            }),
            "counted over the whole catalog, hidden and cut models included"
        );
    }

    async fn read_catalog(
        models: serde_json::Value,
        bearer: &str,
    ) -> Vec<providers::CodexModelInfo> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "models": models })),
            )
            .mount(&server)
            .await;
        providers::list_codex_models_with_cache(
            &providers::CodexCatalogCache::new(),
            &server.uri(),
            &providers::ProviderAuth::new(bearer),
            "account",
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_model_hidden_from_the_list_but_inside_the_bound_still_counts_for_the_account() {
        let catalog = read_catalog(
            serde_json::json!([
                {"slug": "shown", "available_access_programs": {"cyber": ["daybreak_blue"]}},
                {"slug": "hidden", "visibility": "hide",
                 "available_access_programs": {"cyber": ["daybreak_red"]}},
            ]),
            "token",
        )
        .await;
        let found = candidates(
            OperationId::new("op").unwrap(),
            "codex".into(),
            FetchedModels {
                ids: vec!["shown".into()],
                catalog: Some(catalog),
                display_names: None,
            },
        );
        assert!(!found.truncated);
        assert_eq!(found.details.len(), 1);
        assert_eq!(
            found.account,
            Some(AccountCapabilities {
                daybreak_blue: CapabilityState::Supported,
                daybreak_red: CapabilityState::Supported,
            })
        );
    }

    #[tokio::test]
    async fn an_echoed_credential_does_not_reach_the_candidates() {
        // Built at run time from parts: a value shaped like a real key never sits in the source.
        let bearer = ["synthetic", "bearer", "5b80d4"].join("-");
        let catalog = read_catalog(
            serde_json::json!([{
                "slug": "echo", "display_name": format!("Echo {bearer}"),
                "default_reasoning_level": bearer,
                "supported_reasoning_levels": [{"effort": "low"}, {"effort": bearer}],
            }]),
            &bearer,
        )
        .await;
        let found = candidates(
            OperationId::new("op").unwrap(),
            "codex".into(),
            FetchedModels {
                ids: vec!["echo".into()],
                catalog: Some(catalog),
                display_names: None,
            },
        );
        let detail = &found.details[0];
        assert_eq!(detail.display_name, None);
        assert_eq!(detail.default_reasoning_effort, None);
        assert_eq!(detail.reasoning_efforts, ["low"]);
        assert!(
            !serde_json::to_string(&found).unwrap().contains(&bearer),
            "no field of the candidates holds the credential"
        );
    }

    #[test]
    fn a_provider_without_a_catalog_has_no_capabilities_or_account() {
        let found = candidates(
            OperationId::new("op").unwrap(),
            "plain".into(),
            vec!["b".to_owned(), "a".to_owned()].into(),
        );
        assert_eq!(found.models, ["a", "b"]);
        assert!(found.details.is_empty() && found.account.is_none());
    }

    #[test]
    fn candidates_are_sorted_deduplicated_and_bounded_with_the_cut_said() {
        let many: Vec<String> = (0..MAX_MODELS + 5).map(|i| format!("m{i:04}")).collect();
        let (kept, truncated) = bound(many);
        assert_eq!(kept.len(), MAX_MODELS);
        assert!(truncated);
        let (kept, truncated) = bound(vec![
            "b".into(),
            " a ".into(),
            "b".into(),
            String::new(),
            "bad\nid".into(),
            "x".repeat(MAX_NAME_BYTES + 1),
        ]);
        assert_eq!(kept, ["a", "b"]);
        assert!(!truncated);
    }
}
