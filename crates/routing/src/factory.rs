//! [`ProviderProfile`] から provider client を構築するファクトリを提供します。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use event_bus::EventBus;
use providers::ProviderClient;
use providers::error::ProviderError;
use providers::provider::anthropic::{AnthropicClient, AnthropicConfig};
use providers::provider::claude::{
    ClaudeClient, ClaudeInstallationId, ClaudeTokenBundle, ClaudeTokenStore, RefreshBasis,
};
use providers::provider::codex::siwc::{SIWC_AUTH_BASE_URL, SiwcAccount, SiwcConfig, SiwcError};
use providers::provider::codex::{CODEX_API_BASE_URL, CodexClient, CodexConfig};
use providers::provider::cursor::{
    CursorClient, CursorConfig, CursorTokenBundle, CursorTokenStore,
};
use providers::provider::openai::{OpenAiClient, OpenAiConfig};
use providers::provider::openai_compatible::OpenAiCompatibleClient;
use sandbox::credential::{CredentialStore, Secret};

use crate::credential_cache::{Refreshed, SecretCache, shared_cache};
use crate::{CredentialRef, ProviderProfile, RoutingError};

/// provider request の既定タイムアウト。
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Claude OAuth bundles live in the credential store, never in config or GUI state.
pub struct CredentialStoreClaudeTokenStore {
    store: Arc<dyn CredentialStore>,
    key: String,
    cache: Arc<SecretCache>,
}

impl CredentialStoreClaudeTokenStore {
    pub fn new(store: Arc<dyn CredentialStore>, key: String) -> Self {
        let cache = shared_cache(&store, &key);
        Self { store, key, cache }
    }
}

impl ClaudeTokenStore for CredentialStoreClaudeTokenStore {
    fn refresh_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        subscription_refresh_lock("claude", &self.key)
    }
    fn load(&self) -> Result<Option<ClaudeTokenBundle>, ProviderError> {
        let Some(secret) = self
            .cache
            .read(self.store.as_ref(), &self.key)
            .map_err(credential_store_failure)?
        else {
            return Ok(None);
        };
        serde_json::from_str(secret.expose())
            .map(Some)
            .map_err(|_| ProviderError::InvalidJson {
                detail: "Stored Claude credentials are invalid; sign in again".into(),
            })
    }

    fn save(&self, bundle: &ClaudeTokenBundle) -> Result<(), ProviderError> {
        let json = serde_json::to_string(bundle).map_err(|_| ProviderError::InvalidJson {
            detail: "Could not encode Claude credentials".into(),
        })?;
        self.cache
            .write(self.store.as_ref(), &self.key, &Secret::from(json))
            .map_err(credential_store_failure)
    }

    fn load_for_refresh(&self) -> Result<Option<(ClaudeTokenBundle, RefreshBasis)>, ProviderError> {
        // Taken before the read: a deletion in between then supersedes this refresh.
        let basis = RefreshBasis(self.cache.epoch());
        Ok(self.load()?.map(|bundle| (bundle, basis)))
    }

    fn save_refreshed(
        &self,
        bundle: &ClaudeTokenBundle,
        basis: RefreshBasis,
    ) -> Result<(), ProviderError> {
        let json = serde_json::to_string(bundle).map_err(|_| ProviderError::InvalidJson {
            detail: "Could not encode Claude credentials".into(),
        })?;
        let outcome = self
            .cache
            .write_refreshed(self.store.as_ref(), &self.key, &Secret::from(json), basis.0)
            .map_err(credential_store_failure)?;
        match outcome {
            Refreshed::Saved => Ok(()),
            Refreshed::Superseded => Err(ProviderError::Request(
                "Claude credentials were changed while refreshing; sign in again".into(),
            )),
        }
    }

    fn invalidate_cache(&self, rejected: &ClaudeTokenBundle) {
        self.cache.reject_matching(|secret| {
            serde_json::from_str::<ClaudeTokenBundle>(secret.expose())
                .is_ok_and(|cached| cached == *rejected)
        });
    }
}

/// Native Cursor browser and API key credential storage adapter.
pub struct CredentialStoreCursorTokenStore {
    store: Arc<dyn CredentialStore>,
    key: String,
}

impl CredentialStoreCursorTokenStore {
    pub fn new(store: Arc<dyn CredentialStore>, key: String) -> Self {
        Self { store, key }
    }
}

impl CursorTokenStore for CredentialStoreCursorTokenStore {
    fn refresh_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        subscription_refresh_lock("cursor", &self.key)
    }
    fn load(&self) -> Result<Option<CursorTokenBundle>, ProviderError> {
        let Some(secret) = self
            .store
            .get(&self.key)
            .map_err(credential_store_failure)?
        else {
            return Ok(None);
        };
        serde_json::from_str(secret.expose())
            .map(Some)
            .map_err(|_| ProviderError::InvalidJson {
                detail: "Stored Cursor credentials are invalid; sign in again".into(),
            })
    }
    fn save(&self, bundle: &CursorTokenBundle) -> Result<(), ProviderError> {
        let json = serde_json::to_string(bundle).map_err(|_| ProviderError::InvalidJson {
            detail: "Could not encode Cursor credentials".into(),
        })?;
        self.store
            .set(&self.key, &Secret::from(json))
            .map_err(credential_store_failure)
    }
}

/// All clients for one credential account serialize refresh and store rotation.
pub fn subscription_refresh_lock(
    provider: &'static str,
    account: &str,
) -> Arc<tokio::sync::Mutex<()>> {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock, Weak};
    type Locks = BTreeMap<(&'static str, String), Weak<tokio::sync::Mutex<()>>>;
    static LOCKS: OnceLock<Mutex<Locks>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    let key = (provider, account.to_owned());
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

/// [`FactoryOptions`] は provider client 構築時の上書き設定です。
#[derive(Debug, Clone, Default)]
pub struct FactoryOptions {
    /// Shared Codex discovery cache; None selects the process default.
    pub codex_catalog_cache: Option<Arc<providers::CodexCatalogCache>>,
    /// OAuth 認証先ベース URL の上書き。`None` なら [`DEFAULT_AUTH_BASE_URL`]
    /// を使用する。
    pub auth_base_url_override: Option<String>,
    /// provider request timeout の上書き。`None` なら60秒。
    pub request_timeout: Option<Duration>,
    /// Claude subscription installation seed. API-key clients never access this path.
    /// Library callers without a path share a process-local seed.
    pub claude_installation_id_path: Option<PathBuf>,
    /// Where the cross-process locks of Codex credentials live. Every production construction
    /// passes the user config directory's `locks`; `None` (libraries, tests) serializes within
    /// this process only.
    pub codex_lock_dir: Option<PathBuf>,
    /// Test-only replacement of [`CODEX_API_BASE_URL`]. Never read from a profile, config or the
    /// environment.
    pub codex_base_url_override: Option<String>,
    /// Test-only: send to the profile's own `base_url` (when it has one) instead of the fixed
    /// endpoint, so a test can serve several Codex profiles from several mock servers. Never set by
    /// production code; no config or environment value reaches it.
    pub codex_profile_base_url_for_tests: bool,
    /// Test-only: every Codex client built from these options sends through these single-use
    /// slots (the live review check of #1848). Compiled only with `test-support`.
    #[cfg(feature = "test-support")]
    pub codex_live_send_limit:
        Option<Arc<providers::provider::codex::live_send_limit::LiveSendLimit>>,
    /// The user configuration directory: a Claude subscription profile with no sign-in material
    /// in its configuration is a managed profile below it (ADR 0048, sign-in). `None` (libraries,
    /// tests) has no managed profile, and such a profile refuses its runs.
    pub claude_sdk_config_dir: Option<PathBuf>,
    /// The bundle a managed profile launches. `None` selects the one this build carries
    /// ([`providers::provider::claude_agent_sdk::bundled_bundle`]); tests give their own.
    pub claude_sdk_bundle: Option<PathBuf>,
}

impl FactoryOptions {
    /// The SIWC account of Codex credential key `key`: the lock directory and the authorization
    /// server this options value selects.
    ///
    /// # Errors
    /// [`SiwcError::Transport`] when the HTTP client cannot be built.
    pub fn codex_account(
        &self,
        store: Arc<dyn CredentialStore>,
        key: &str,
    ) -> Result<SiwcAccount, SiwcError> {
        let mut config = SiwcConfig::new(
            self.auth_base_url_override
                .clone()
                .unwrap_or_else(|| SIWC_AUTH_BASE_URL.to_owned()),
        );
        if let Some(dir) = &self.codex_lock_dir {
            config = config.with_lock_dir(dir);
        }
        SiwcAccount::new(store, key, config)
    }

    /// Effective cache shared with metadata resolution when composing a runtime.
    pub fn codex_catalog_cache(&self) -> Arc<providers::CodexCatalogCache> {
        self.codex_catalog_cache
            .clone()
            .unwrap_or_else(providers::default_codex_catalog_cache)
    }
}

/// プロファイルから対応する provider client を構築します。
///
/// Codex、Claude OAuth、Cursor はネイティブ protocol と
/// [`CredentialRef::Keyring`] を要求します。Claude API は Anthropic Messages、
/// OpenAI API は OpenAI Responses、OpenAI 互換・Kimi は OpenAI Completions を使用します。
/// OpenRouter は OpenAI 互換 (Chat Completions) の汎用 client を使います。
/// GitHub Copilot は未実装で、[`RoutingError::UnsupportedProviderType`] を返します。
///
/// キーリングの参照先は `credential.account` をキーとし、service フィールドは
/// 現状の [`sandbox::credential::CredentialStore`] 実装では装飾的な値です。
///
/// # Errors
/// 種別・protocol・認証参照の検証失敗、または HTTP client の構築失敗時に
/// [`RoutingError`] を返します。
pub fn build_provider_client(
    profile: &ProviderProfile,
    store: Arc<dyn CredentialStore>,
    event_bus: Option<Arc<EventBus>>,
    options: &FactoryOptions,
) -> Result<Box<dyn ProviderClient>, RoutingError> {
    match profile.provider_type {
        model::ProviderType::Cursor => build_cursor(profile, store, event_bus, options),
        model::ProviderType::Anthropic | model::ProviderType::AnthropicSubscription => {
            build_new_run_claude(profile, store, event_bus, options)
        }
        model::ProviderType::OpenAiCodex => build_codex(profile, store, event_bus, options),
        model::ProviderType::OpenAi => build_openai(profile, event_bus, options),
        model::ProviderType::OpenAiCompatible
        | model::ProviderType::KimiSubscription
        | model::ProviderType::Openrouter => build_openai_compatible(profile, event_bus, options),
        model::ProviderType::OpenCodeGo | model::ProviderType::Neuralwatt => {
            build_hosted_openai_compatible(profile, event_bus, options)
        }
        model::ProviderType::GithubCopilot => Err(RoutingError::UnsupportedProviderType {
            provider_type: provider_type_label(model::ProviderType::GithubCopilot).to_string(),
        }),
    }
}

fn build_cursor(
    profile: &ProviderProfile,
    store: Arc<dyn CredentialStore>,
    event_bus: Option<Arc<EventBus>>,
    options: &FactoryOptions,
) -> Result<Box<dyn ProviderClient>, RoutingError> {
    if profile.api_protocol != model::ApiProtocol::CursorAgent {
        return Err(RoutingError::InvalidProfile {
            reason: "Cursor requires cursor-agent".into(),
        });
    }
    let CredentialRef::Keyring { account, .. } = &profile.credential else {
        return Err(RoutingError::InvalidProfile {
            reason: "Cursor requires a keyring credential reference".into(),
        });
    };
    let config = CursorConfig {
        base_url: if profile.base_url.trim().is_empty() {
            "https://api2.cursor.sh".into()
        } else {
            profile.base_url.clone()
        },
        event_bus,
    };
    let fail = |error| RoutingError::InvalidProfile {
        reason: format!("Could not build Cursor client: {error}"),
    };
    let mut client = CursorClient::new(
        config,
        Arc::new(CredentialStoreCursorTokenStore::new(store, account.clone())),
    )
    .map_err(fail)?;
    if let Some(base) = &options.auth_base_url_override {
        let oauth = providers::provider::cursor::CursorOAuthConfig {
            token_url: format!("{}/oauth/token", base.trim_end_matches('/')),
            api_key_url: format!("{}/auth/exchange_user_api_key", base.trim_end_matches('/')),
            ..Default::default()
        };
        client = client.with_oauth_config(oauth).map_err(fail)?;
    }
    Ok(Box::new(client.with_profile(&profile.name)))
}

fn build_agent_sdk(
    profile: &ProviderProfile,
    setup: &config::AgentSdkSetup,
    event_bus: Option<Arc<EventBus>>,
) -> Result<Box<dyn ProviderClient>, RoutingError> {
    if profile.provider_type != model::ProviderType::AnthropicSubscription {
        return Err(RoutingError::InvalidProfile {
            reason: "backend can only be set on an anthropic-subscription profile".into(),
        });
    }
    #[cfg(target_os = "linux")]
    {
        use providers::provider::claude_agent_sdk::{
            AccountId, OFFLINE_ACCOUNT_ID, SdkLaunch, SdkSettings,
        };
        let (bundle_dir, launch, account_id) = match setup {
            config::AgentSdkSetup::OfflineMock(mock) => (
                mock.bundle.clone(),
                SdkLaunch::Offline {
                    addr: mock.address,
                    ca: mock.ca_file.clone(),
                },
                OFFLINE_ACCOUNT_ID.to_owned(),
            ),
            config::AgentSdkSetup::Live(live) => {
                let expected = AccountId::parse(&live.expected_account).ok_or_else(|| {
                    RoutingError::InvalidProfile {
                        reason: "live.expected_account is not an account digest".into(),
                    }
                })?;
                (
                    live.bundle.clone(),
                    SdkLaunch::Live {
                        store: live.store.clone(),
                        expected: expected.clone(),
                    },
                    expected.as_str().to_owned(),
                )
            }
        };
        let settings = SdkSettings {
            profile: profile.name.clone(),
            account_id,
            models: profile.models.clone(),
            bundle_dir,
            launch,
        };
        Ok(Box::new(
            providers::provider::claude_agent_sdk::ClaudeAgentSdkClient::new(settings, event_bus),
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (setup, event_bus);
        Err(RoutingError::InvalidProfile {
            reason: "the agent-sdk backend needs Linux".into(),
        })
    }
}

/// The two clients of a subscription profile: the native one and the resident SDK's. Both exist
/// so that each run uses the one it started with; a side that cannot be built is a client that
/// refuses with the reason. Building them starts no process and reads no credential.
#[derive(Clone)]
pub struct SubscriptionClients {
    /// The native OAuth Messages client.
    pub native: Arc<dyn ProviderClient>,
    /// The resident Claude Agent SDK client.
    pub sdk: Arc<dyn ProviderClient>,
}

impl SubscriptionClients {
    /// The client of `backend`.
    pub fn of(&self, backend: config::SubscriptionBackend) -> Arc<dyn ProviderClient> {
        match backend {
            config::SubscriptionBackend::Native => Arc::clone(&self.native),
            config::SubscriptionBackend::AgentSdk => Arc::clone(&self.sdk),
        }
    }
}

const CLIENT_CAPABILITIES: providers::ProviderCapabilities = providers::ProviderCapabilities {
    streaming: true,
    tool_use: true,
    reasoning: true,
};

/// The Agent SDK client of a profile that has no sign-in material in its configuration: the managed
/// profile below the configuration directory, signed in from the product. A build or a caller
/// that cannot give it one gets a client that refuses with the reason.
fn managed_sdk(
    profile: &ProviderProfile,
    options: &FactoryOptions,
    event_bus: Option<Arc<EventBus>>,
) -> Box<dyn ProviderClient> {
    #[cfg(target_os = "linux")]
    {
        use providers::provider::claude_agent_sdk::{
            ClaudeAgentSdkClient, ManagedProfile, SdkLaunch, SdkSettings, managed_bundle,
        };
        let bundle = options.claude_sdk_bundle.clone().or_else(managed_bundle);
        if let (Some(bundle_dir), Some(config_dir)) = (bundle, &options.claude_sdk_config_dir) {
            let settings = SdkSettings {
                profile: profile.name.clone(),
                account_id: String::new(),
                models: profile.models.clone(),
                bundle_dir,
                launch: SdkLaunch::Managed {
                    profile: ManagedProfile::locate(config_dir, &profile.name),
                },
            };
            return Box::new(ClaudeAgentSdkClient::new(settings, event_bus));
        }
    }
    let _ = (options, event_bus);
    Box::new(sdk_not_set_up(profile))
}

fn sdk_not_set_up(profile: &ProviderProfile) -> crate::UnavailableClient {
    crate::UnavailableClient::not_set_up(
        event_bus::setup_required::sdk_not_set_up(&profile.name),
        profile.models.clone(),
        CLIENT_CAPABILITIES,
    )
}

/// Builds both clients of a subscription profile. A side that cannot be built stands in as a
/// client that refuses with the reason, unless the configuration chose that side explicitly.
///
/// # Errors
/// The side the profile explicitly chose cannot be built.
pub fn build_subscription_clients(
    profile: &ProviderProfile,
    store: Arc<dyn CredentialStore>,
    event_bus: Option<Arc<EventBus>>,
    options: &FactoryOptions,
) -> Result<SubscriptionClients, RoutingError> {
    let explicit = |wanted| profile.backend_explicit && profile.new_run_backend == Some(wanted);
    let native = match build_claude(profile, store, event_bus.clone(), options) {
        Ok(client) => Arc::from(client),
        Err(error) if explicit(config::SubscriptionBackend::Native) => return Err(error),
        Err(error) => Arc::new(crate::UnavailableClient::new(
            format!("the native Claude client is unavailable: {error}"),
            profile.models.clone(),
            CLIENT_CAPABILITIES,
        )) as Arc<dyn ProviderClient>,
    };
    let sdk = match &profile.sdk_setup {
        Some(setup) => match build_agent_sdk(profile, setup, event_bus) {
            Ok(client) => Arc::from(client),
            Err(error) if explicit(config::SubscriptionBackend::AgentSdk) => return Err(error),
            Err(error) => Arc::new(crate::UnavailableClient::new(
                format!("the Claude Agent SDK backend is unavailable: {error}"),
                profile.models.clone(),
                CLIENT_CAPABILITIES,
            )) as Arc<dyn ProviderClient>,
        },
        None => Arc::from(managed_sdk(profile, options, event_bus)),
    };
    Ok(SubscriptionClients { native, sdk })
}

fn build_new_run_claude(
    profile: &ProviderProfile,
    store: Arc<dyn CredentialStore>,
    event_bus: Option<Arc<EventBus>>,
    options: &FactoryOptions,
) -> Result<Box<dyn ProviderClient>, RoutingError> {
    if profile.api_protocol != model::ApiProtocol::AnthropicMessages {
        return Err(RoutingError::InvalidProfile {
            reason: "Claude requires anthropic-messages".into(),
        });
    }
    // The client a new run of a subscription profile uses.
    if profile.new_run_backend == Some(config::SubscriptionBackend::AgentSdk) {
        return match &profile.sdk_setup {
            Some(setup) => build_agent_sdk(profile, setup, event_bus),
            None => Ok(managed_sdk(profile, options, event_bus)),
        };
    }
    build_claude(profile, store, event_bus, options)
}

fn build_claude(
    profile: &ProviderProfile,
    store: Arc<dyn CredentialStore>,
    event_bus: Option<Arc<EventBus>>,
    options: &FactoryOptions,
) -> Result<Box<dyn ProviderClient>, RoutingError> {
    if profile.api_protocol != model::ApiProtocol::AnthropicMessages {
        return Err(RoutingError::InvalidProfile {
            reason: "Claude requires anthropic-messages".into(),
        });
    }
    let base_url = v1_base_url(&profile.base_url, "https://api.anthropic.com/v1");
    let config = AnthropicConfig {
        base_url,
        timeout: options.request_timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT),
        event_bus,
    };
    let fail = |error| RoutingError::InvalidProfile {
        reason: format!("Could not build Claude client: {error}"),
    };
    if profile.provider_type == model::ProviderType::Anthropic {
        return AnthropicClient::new(config)
            .map(|client| Box::new(client.with_profile(&profile.name)) as Box<dyn ProviderClient>)
            .map_err(fail);
    }
    let CredentialRef::Keyring { account, .. } = &profile.credential else {
        return Err(RoutingError::InvalidProfile {
            reason: "Claude OAuth requires a keyring credential reference".into(),
        });
    };
    let tokens = Arc::new(CredentialStoreClaudeTokenStore::new(store, account.clone()));
    let mut client = ClaudeClient::new(config, tokens).map_err(fail)?;
    if let Some(path) = &options.claude_installation_id_path {
        client =
            client.with_installation_id(ClaudeInstallationId::load_or_create(path).map_err(fail)?);
    }
    if let Some(base) = &options.auth_base_url_override {
        let oauth = providers::provider::claude::ClaudeOAuthConfig {
            token_url: format!("{}/v1/oauth/token", base.trim_end_matches('/')),
            ..Default::default()
        };
        client = client.with_oauth_config(oauth).map_err(fail)?;
    }
    Ok(Box::new(client.with_profile(&profile.name)))
}

fn build_codex(
    profile: &ProviderProfile,
    store: Arc<dyn CredentialStore>,
    event_bus: Option<Arc<EventBus>>,
    options: &FactoryOptions,
) -> Result<Box<dyn ProviderClient>, RoutingError> {
    if profile.api_protocol != model::ApiProtocol::OpenAiCodexResponses {
        return Err(RoutingError::InvalidProfile {
            reason: format!(
                "provider type `openai-codex` は api protocol `openai-codex-responses` のみを\
                 サポートします (actual: {})。api_protocol を `openai-codex-responses` に\
                 変更してください",
                protocol_label(profile.api_protocol)
            ),
        });
    }
    let account = match &profile.credential {
        CredentialRef::Keyring { account, .. } => account.clone(),
        CredentialRef::Env { .. } => {
            return Err(RoutingError::InvalidProfile {
                reason: "provider type `openai-codex` は keyring 認証情報参照のみをサポート\
                 します。環境変数参照ではなく keyring 参照 \
                 (service = \"evorch\", account = \"...\") に変更してください"
                    .to_string(),
            });
        }
    };

    let profile_url = options.codex_profile_base_url_for_tests && !profile.base_url.is_empty();
    if !profile_url {
        warn_ignored_base_url(profile, event_bus.as_deref());
    }
    let config = CodexConfig {
        base_url: if profile_url {
            profile.base_url.clone()
        } else {
            options
                .codex_base_url_override
                .clone()
                .unwrap_or_else(|| CODEX_API_BASE_URL.to_owned())
        },
        event_bus,
        ..CodexConfig::default()
    };
    let account = options
        .codex_account(store, &account)
        .map_err(RoutingError::CodexAccount)?;
    let client = CodexClient::new(config, Arc::new(account)).map_err(RoutingError::CodexClient)?;
    let client = client.with_catalog_cache(options.codex_catalog_cache());
    #[cfg(feature = "test-support")]
    let client = match &options.codex_live_send_limit {
        Some(limit) => client.with_live_send_limit(Arc::clone(limit)),
        None => client,
    };
    Ok(Box::new(client.with_profile(&profile.name)))
}

fn build_openai(
    profile: &ProviderProfile,
    event_bus: Option<Arc<EventBus>>,
    options: &FactoryOptions,
) -> Result<Box<dyn ProviderClient>, RoutingError> {
    if profile.api_protocol != model::ApiProtocol::OpenAiResponses {
        return Err(RoutingError::InvalidProfile {
            reason: format!(
                "provider type `openai` は api protocol `openai-responses` のみを\
                 サポートします (actual: {})。api_protocol を `openai-responses` に\
                 変更してください",
                protocol_label(profile.api_protocol)
            ),
        });
    }
    let config = OpenAiConfig {
        base_url: v1_base_url(
            &profile.base_url,
            config::types::provider::OPENAI_DEFAULT_BASE_URL,
        ),
        timeout: options.request_timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT),
        event_bus,
    };
    let client = OpenAiClient::new(config)
        .map_err(|error| RoutingError::InvalidProfile {
            reason: format!("openai client の構築に失敗しました: {error}"),
        })?
        .with_profile(&profile.name);
    Ok(Box::new(client))
}

fn build_openai_compatible(
    profile: &ProviderProfile,
    event_bus: Option<Arc<EventBus>>,
    options: &FactoryOptions,
) -> Result<Box<dyn ProviderClient>, RoutingError> {
    if profile.api_protocol != model::ApiProtocol::OpenAiCompletions {
        return Err(RoutingError::InvalidProfile {
            reason: format!(
                "provider type `{}` は api protocol `openai-completions` のみをサポートします (actual: {})",
                provider_type_label(profile.provider_type),
                protocol_label(profile.api_protocol)
            ),
        });
    }
    let timeout = options.request_timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT);
    let client = OpenAiCompatibleClient::new(
        &profile.base_url,
        provider_type_label(profile.provider_type),
        timeout,
        event_bus,
    )
    .map_err(|error| RoutingError::InvalidProfile {
        reason: format!("openai-compatible client の構築に失敗しました: {error}"),
    })?
    .with_profile(&profile.name);
    Ok(Box::new(client))
}

/// OpenCode Go / Neuralwatt の専用接続先とヘッダーを持つ Chat Completions client を構築する。
fn build_hosted_openai_compatible(
    profile: &ProviderProfile,
    event_bus: Option<Arc<EventBus>>,
    options: &FactoryOptions,
) -> Result<Box<dyn ProviderClient>, RoutingError> {
    if profile.api_protocol != model::ApiProtocol::OpenAiCompletions {
        return Err(RoutingError::InvalidProfile {
            reason: format!(
                "provider type `{}` は api protocol `openai-completions` のみをサポートします (actual: {})",
                provider_type_label(profile.provider_type),
                protocol_label(profile.api_protocol)
            ),
        });
    }
    let timeout = options.request_timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT);
    let constructor = match profile.provider_type {
        model::ProviderType::OpenCodeGo => OpenAiCompatibleClient::opencode_go,
        _ => OpenAiCompatibleClient::neuralwatt,
    };
    let client = constructor(&profile.base_url, timeout, event_bus)
        .map_err(|error| RoutingError::InvalidProfile {
            reason: format!(
                "{} client の構築に失敗しました: {error}",
                provider_type_label(profile.provider_type)
            ),
        })?
        .with_profile(&profile.name);
    Ok(Box::new(client))
}

/// A Codex profile's `base_url` has no effect: requests always go to [`CODEX_API_BASE_URL`]. A value
/// that is neither empty nor that URL is reported once at build time.
fn warn_ignored_base_url(profile: &ProviderProfile, bus: Option<&EventBus>) {
    let configured = profile.base_url.trim().trim_end_matches('/');
    if configured.is_empty() || configured == CODEX_API_BASE_URL {
        return;
    }
    let Some(bus) = bus else {
        return;
    };
    let detail = if is_legacy_codex_base_url(configured) {
        format!(
            "base_url is ignored for openai-codex profile `{}`: the ChatGPT backend URL is no longer used. Requests go to {CODEX_API_BASE_URL}. Remove base_url from this profile.",
            profile.name
        )
    } else {
        format!(
            "base_url is ignored for openai-codex profile `{}`: Codex requests always go to {CODEX_API_BASE_URL}. Remove base_url from this profile.",
            profile.name
        )
    };
    bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
        source: "routing::factory".into(),
        severity: event_bus::DiagnosticSeverity::Warning,
        code: event_bus::event::diagnostic_codes::PROVIDER_CONFIG_IGNORED.into(),
        detail,
        run_id: None,
        thread_id: None,
        call_id: None,
    }));
}

/// Whether `base_url` is the ChatGPT backend address the Codex provider used before it moved to
/// Sign in with ChatGPT.
fn is_legacy_codex_base_url(base_url: &str) -> bool {
    let rest = base_url
        .strip_prefix("https://")
        .or_else(|| base_url.strip_prefix("http://"))
        .unwrap_or(base_url);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    host.eq_ignore_ascii_case("chatgpt.com") && path.starts_with("backend-api")
}

/// Anthropic・OpenAI の endpoint は `/v1` 配下にあるため、`https://host` と
/// `https://host/v1` (末尾 `/` の有無を含む) を同じ URL へ揃える。空なら `default` を使う。
fn v1_base_url(base_url: &str, default: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.is_empty() {
        default.to_owned()
    } else if base.ends_with("/v1") {
        base.to_owned()
    } else {
        format!("{base}/v1")
    }
}

/// Runs `change` (a GUI key edit or logout that replaces or removes the stored credential) ordered
/// against the cache writing a kept token back, and on success drops the in-memory copy so a later
/// outage or write-back cannot revive it.
pub fn with_claude_credential_exclusive<T, E>(
    store: &Arc<dyn CredentialStore>,
    key: &str,
    change: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    shared_cache(store, key).exclusive(change)
}

/// [`CredentialError`] を provider 契約のエラーへ写像する。
fn credential_store_failure(error: sandbox::error::CredentialError) -> ProviderError {
    // Deliberately not retryable (user decision on #1422): without a cached login the run
    // fails at once with a message that names the cause.
    if matches!(
        error,
        sandbox::error::CredentialError::KeychainSessionUnavailable { .. }
    ) {
        return ProviderError::Request(
            "OS の資格情報サービスに接続できません（Secret Service のセッションがありません）"
                .into(),
        );
    }
    ProviderError::Request(format!("credential store 操作に失敗しました: {error}"))
}

/// プロバイダ種別の設定上の識別子を返す。
const fn provider_type_label(provider_type: model::ProviderType) -> &'static str {
    match provider_type {
        model::ProviderType::Anthropic => "anthropic",
        model::ProviderType::AnthropicSubscription => "anthropic-subscription",
        model::ProviderType::OpenAi => "openai",
        model::ProviderType::OpenAiCodex => "openai-codex",
        model::ProviderType::GithubCopilot => "github-copilot",
        model::ProviderType::Openrouter => "openrouter",
        model::ProviderType::OpenAiCompatible => "openai-compatible",
        model::ProviderType::KimiSubscription => "kimi-subscription",
        model::ProviderType::OpenCodeGo => "opencode-go",
        model::ProviderType::Neuralwatt => "neuralwatt",
        model::ProviderType::Cursor => "cursor",
    }
}

/// API プロトコルの設定上の識別子を返す。
const fn protocol_label(protocol: model::ApiProtocol) -> &'static str {
    match protocol {
        model::ApiProtocol::AnthropicMessages => "anthropic-messages",
        model::ApiProtocol::OpenAiResponses => "openai-responses",
        model::ApiProtocol::OpenAiCompletions => "openai-completions",
        model::ApiProtocol::OpenAiCodexResponses => "openai-codex-responses",
        model::ApiProtocol::CursorAgent => "cursor-agent",
    }
}
