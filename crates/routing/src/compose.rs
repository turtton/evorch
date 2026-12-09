//! 設定からprovider client群とRouterを構築する単一のcomposition rootです。
//!
//! 次のようなOpenAI互換設定を受け付けます。
//! ```toml
//! [providers.local]
//! type = "openai-compatible"
//! base_url = "http://localhost:11434/v1"
//! api_key_env = "LOCAL_API_KEY"
//! models = ["local-model"]
//! default_model = "local-model"
//! ```
//! ルートは`routing.routes`で明示的に設定します。未設定の論理モデルは解決時に失敗します。

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use event_bus::EventBus;
use providers::{ProviderAuth, ProviderClient};
use sandbox::credential::CredentialStore;

use crate::factory::{
    FactoryOptions, SubscriptionClients, build_provider_client, build_subscription_clients,
};
use crate::{CredentialRef, EnvLookup, ProviderProfile, Router, RoutingError};

/// composition rootへ注入する外部依存です。
pub struct ComposeDeps {
    /// Codex tokenの取得・更新に使う資格情報ストア。
    pub credential_store: Arc<dyn CredentialStore>,
    /// providerとRouterの観測イベント発行先。
    pub event_bus: Option<Arc<EventBus>>,
    /// API key用の環境変数ソース。
    pub env: Arc<dyn EnvLookup>,
    /// 外部取得済み・プロバイダ検出済みモデルカタログ。
    pub catalog: model::ModelCatalog,
    /// provider client factoryの上書き設定。
    pub factory: FactoryOptions,
}

/// 検証済みprofile、client、解決済みauthの組です。
pub struct ComposedProvider {
    /// 検証済みprovider profile。
    pub profile: ProviderProfile,
    /// profileに対応するprovider client。
    pub client: Arc<dyn ProviderClient>,
    /// requestごとにclientへ渡す認証情報。
    pub auth: ProviderAuth,
    /// `anthropic-subscription`だけが持つ、native側とresident SDK側の両client。runごとに開始時に
    /// 固定したbackendの側を[`Self::client_for`]で使う。`client`は新規runの既定backendの側。
    pub subscription: Option<SubscriptionClients>,
}

impl ComposedProvider {
    /// `backend`で動くrunのclient。subscription以外のproviderは常に`client`。
    pub fn client_for(
        &self,
        backend: Option<config::SubscriptionBackend>,
    ) -> &Arc<dyn ProviderClient> {
        match (&self.subscription, backend) {
            (Some(clients), Some(config::SubscriptionBackend::Native)) => &clients.native,
            (Some(clients), Some(config::SubscriptionBackend::AgentSdk)) => &clients.sdk,
            _ => &self.client,
        }
    }
}

impl fmt::Debug for ComposedProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ComposedProvider")
            .field("profile", &self.profile)
            .field("client_capabilities", &self.client.capabilities())
            .finish_non_exhaustive()
    }
}

/// 構成済みprovider群と、それらを参照するRouterです。
#[derive(Debug)]
pub struct ComposedProviders {
    /// 構成済みprofileを使うRouter。
    pub router: Router,
    /// profile名をキーにした構成済みprovider群。
    pub providers: BTreeMap<String, ComposedProvider>,
}

impl ComposedProviders {
    /// providerが一件もない場合に`true`を返します。
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// profile名に対応する構成済みproviderを返します。
    pub fn provider(&self, name: &str) -> Option<&ComposedProvider> {
        self.providers.get(name)
    }
}

/// 設定を検証し、利用可能な全providerとRouterを一括構築します。
///
/// # Errors
/// providerがない場合、profile/client/auth/routeのいずれかを構築できない場合に
/// [`RoutingError`]を返します。一件でも失敗した場合、部分的な構成結果は返しません。
pub fn compose_providers(
    config: &config::Config,
    deps: ComposeDeps,
) -> Result<ComposedProviders, RoutingError> {
    if config.providers.is_empty() {
        return Err(RoutingError::NoProviders);
    }
    let mut catalog = deps.catalog;
    let mut profiles = Vec::with_capacity(config.providers.len());
    let mut providers = BTreeMap::new();

    for (name, profile_config) in &config.providers {
        let composed = compose_provider(
            name,
            profile_config,
            &deps.credential_store,
            deps.event_bus.as_ref(),
            deps.env.as_ref(),
            &deps.factory,
        )?;
        catalog.merge_discovered(composed.profile.models.clone());
        profiles.push(composed.profile.clone());
        providers.insert(name.clone(), composed);
    }

    let router = Router::new(profiles, &config.routing, catalog)?;

    Ok(ComposedProviders { router, providers })
}

/// 1件のprofileからclientと認証を構築します。`compose_providers`が全profileに使うのと同じ経路で、
/// 稼働中のcoreと同じtoken storeとrefresh lockを使います。
///
/// # Errors
/// profile・client・認証のいずれかを構築できない場合に[`RoutingError`]を返します。
pub fn compose_provider(
    name: &str,
    profile_config: &config::ProviderProfileConfig,
    credential_store: &Arc<dyn CredentialStore>,
    event_bus: Option<&Arc<EventBus>>,
    env: &dyn EnvLookup,
    factory: &FactoryOptions,
) -> Result<ComposedProvider, RoutingError> {
    let profile = ProviderProfile::try_from((name, profile_config))?;
    let (client, subscription) = if profile.provider_type
        == model::ProviderType::AnthropicSubscription
        && profile.api_protocol == model::ApiProtocol::AnthropicMessages
    {
        let clients = build_subscription_clients(
            &profile,
            Arc::clone(credential_store),
            event_bus.cloned(),
            factory,
        )?;
        let primary = clients.of(profile
            .new_run_backend
            .unwrap_or(config::SubscriptionBackend::Native));
        (primary, Some(clients))
    } else {
        let client = build_provider_client(
            &profile,
            Arc::clone(credential_store),
            event_bus.cloned(),
            factory,
        )?;
        (Arc::from(client), None)
    };
    let auth = resolve_auth(&profile, env, credential_store.as_ref())?;
    Ok(ComposedProvider {
        profile,
        client,
        auth,
        subscription,
    })
}

fn resolve_auth(
    profile: &ProviderProfile,
    env: &dyn EnvLookup,
    store: &dyn CredentialStore,
) -> Result<ProviderAuth, RoutingError> {
    match &profile.credential {
        CredentialRef::Env { var } => {
            let value = env
                .var(var)
                .ok_or_else(|| RoutingError::MissingCredential {
                    profile: profile.name.clone(),
                    var: var.clone(),
                })?;
            if value.trim().is_empty() {
                return Err(RoutingError::EmptyCredential {
                    profile: profile.name.clone(),
                    var: var.clone(),
                });
            }
            Ok(ProviderAuth::new(value))
        }
        CredentialRef::Keyring { .. }
            if matches!(
                profile.provider_type,
                model::ProviderType::OpenAiCodex
                    | model::ProviderType::AnthropicSubscription
                    | model::ProviderType::Cursor
            ) =>
        {
            Ok(ProviderAuth::new(""))
        }
        CredentialRef::Keyring { account, .. } => {
            let secret = store
                .get(account)
                .map_err(|_| RoutingError::KeyringCredentialStore {
                    profile: profile.name.clone(),
                    account: account.clone(),
                })?
                .filter(|secret| !secret.expose().trim().is_empty())
                .ok_or_else(|| RoutingError::MissingKeyringCredential {
                    profile: profile.name.clone(),
                    account: account.clone(),
                })?;
            Ok(ProviderAuth::new(secret.expose()))
        }
    }
}
