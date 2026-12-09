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
use providers::provider::codex::tokens::{CodexTokenStore, TokenBundle};
use providers::provider::codex::{CodexClient, CodexConfig};
use providers::provider::cursor::{
    CursorClient, CursorConfig, CursorTokenBundle, CursorTokenStore,
};
use providers::provider::openai::{OpenAiClient, OpenAiConfig};
use providers::provider::openai_compatible::OpenAiCompatibleClient;
use sandbox::credential::{CredentialStore, Secret};

use crate::credential_cache::{Refreshed, SecretCache, shared_cache};
use crate::{CredentialRef, ProviderProfile, RoutingError};

/// codex の OAuth refresh endpoint の既定ベース URL。
pub const DEFAULT_AUTH_BASE_URL: &str = "https://auth.openai.com";
/// codex backend の既定ベース URL。
pub const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
/// provider request の既定タイムアウト。
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// [`sandbox::credential::CredentialStore`] を codex の [`CodexTokenStore`]
/// 契約へ適合させるアダプタ。
///
/// トークン一式は `key` で指定した認証情報キーに単一の JSON オブジェクト
/// (`access_token` / `refresh_token` / `id_token`) として保存する。
pub struct CredentialStoreTokenStore {
    store: Arc<dyn CredentialStore>,
    key: String,
}

impl CredentialStoreTokenStore {
    /// 認証情報ストアとキーからアダプタを生成します。
    pub fn new(store: Arc<dyn CredentialStore>, key: String) -> Self {
        Self { store, key }
    }
}

impl CodexTokenStore for CredentialStoreTokenStore {
    fn refresh_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        subscription_refresh_lock("codex", &self.key)
    }

    fn load(&self) -> Result<Option<TokenBundle>, ProviderError> {
        let Some(secret) = self
            .store
            .get(&self.key)
            .map_err(credential_store_failure)?
        else {
            return Ok(None);
        };
        serde_json::from_str(secret.expose())
            .map(Some)
            .map_err(|error| ProviderError::InvalidJson {
                detail: format!("保存済みトークン一式の解析に失敗しました: {error}"),
            })
    }

    fn save(&self, bundle: &TokenBundle) -> Result<(), ProviderError> {
        let json = serde_json::to_string(bundle).map_err(|error| ProviderError::InvalidJson {
            detail: format!("トークン一式の保存用 JSON への変換に失敗しました: {error}"),
        })?;
        self.store
            .set(&self.key, &Secret::from(json))
            .map_err(credential_store_failure)
    }
}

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
    /// The one limit on resident Agent SDK sessions of the whole core, resolved over every
    /// profile ([`config::Config::resident_session_limit`]). `None` leaves each `agent-sdk`
    /// profile to its own value, for a caller that builds one profile alone.
    pub max_resident_sessions: Option<u32>,
}

impl FactoryOptions {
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
/// GitHub Copilot と OpenRouter は未実装で、[`RoutingError::UnsupportedProviderType`] を返します。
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
            build_claude(profile, store, event_bus, options)
        }
        model::ProviderType::OpenAiCodex => build_codex(profile, store, event_bus, options),
        model::ProviderType::OpenAi => build_openai(profile, event_bus, options),
        model::ProviderType::OpenAiCompatible | model::ProviderType::KimiSubscription => {
            build_openai_compatible(profile, event_bus, options)
        }
        model::ProviderType::OpenCodeGo | model::ProviderType::Neuralwatt => {
            build_hosted_openai_compatible(profile, event_bus, options)
        }
        other @ (model::ProviderType::GithubCopilot | model::ProviderType::Openrouter) => {
            Err(RoutingError::UnsupportedProviderType {
                provider_type: provider_type_label(other).to_string(),
            })
        }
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
    backend: &config::ProviderBackendConfig,
    event_bus: Option<Arc<EventBus>>,
    options: &FactoryOptions,
) -> Result<Box<dyn ProviderClient>, RoutingError> {
    if profile.provider_type != model::ProviderType::AnthropicSubscription {
        return Err(RoutingError::InvalidProfile {
            reason: "backend can only be set on an anthropic-subscription profile".into(),
        });
    }
    let config::ProviderBackendConfig::AgentSdk {
        offline_mock, live, ..
    } = backend
    else {
        return Err(RoutingError::InvalidProfile {
            reason: "only agent-sdk is built here; native has no backend selection".into(),
        });
    };
    #[cfg(target_os = "linux")]
    {
        use providers::provider::claude_agent_sdk::{
            AccountId, OFFLINE_ACCOUNT_ID, SdkLaunch, SdkSettings,
        };
        // Exactly one of the two launch configurations; the configuration check refuses
        // anything else at load, and this refuses it again for a profile built by hand.
        let (bundle_dir, launch, account_id) = match (offline_mock, live) {
            (Some(mock), None) => (
                mock.bundle.clone(),
                SdkLaunch::Offline {
                    addr: mock.address,
                    ca: mock.ca_file.clone(),
                },
                OFFLINE_ACCOUNT_ID.to_owned(),
            ),
            (None, Some(live)) => {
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
            _ => {
                return Err(RoutingError::InvalidProfile {
                    reason: "the agent-sdk backend takes exactly one of offline_mock and live"
                        .into(),
                });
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
            providers::provider::claude_agent_sdk::ClaudeAgentSdkClient::new(settings, event_bus)
                .with_max_resident_sessions(options.max_resident_sessions.unwrap_or_else(|| {
                    backend
                        .max_resident_sessions()
                        .unwrap_or(config::DEFAULT_MAX_RESIDENT_SESSIONS)
                })),
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (offline_mock, live, event_bus, options);
        Err(RoutingError::InvalidProfile {
            reason: "the agent-sdk backend needs Linux".into(),
        })
    }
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
    if let Some(backend) = &profile.backend {
        return build_agent_sdk(profile, backend, event_bus, options);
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

    let config = CodexConfig {
        base_url: resolve_base_url(profile),
        auth_base_url: options
            .auth_base_url_override
            .clone()
            .unwrap_or_else(|| DEFAULT_AUTH_BASE_URL.to_string()),
        event_bus,
        ..CodexConfig::default()
    };
    let token_store = Arc::new(CredentialStoreTokenStore::new(store, account));
    let client = CodexClient::with_config(config, token_store).map_err(|error| {
        RoutingError::InvalidProfile {
            reason: format!("codex client の構築に失敗しました: {error}"),
        }
    })?;
    let client = client.with_catalog_cache(options.codex_catalog_cache());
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

/// プロファイルの `base_url` を解決する。空なら codex 既定へフォールバックする。
fn resolve_base_url(profile: &ProviderProfile) -> String {
    if profile.base_url.is_empty() {
        DEFAULT_CODEX_BASE_URL.to_string()
    } else {
        profile.base_url.clone()
    }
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
