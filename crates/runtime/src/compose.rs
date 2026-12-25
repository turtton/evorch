//! 設定済み provider と runtime kernel を接続する edge composition root。
// allow: SIZE_OK — keep the shared provider/runtime composition and route/error path
// together here; source-specific loading lives in its dedicated modules.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use event_bus::EventBus;
use model::{Capability, CapabilitySupport, ModelCatalog};
use providers::{ChatRequest, ChatResponse, Message, ObservationContext, ToolSpec};
use routing::factory::FactoryOptions;
use routing::{ComposeDeps, ComposedProviders, RoutingError, SessionAffinity};
use sandbox::credential::CredentialStore;
use tools::ToolExecutor;

use crate::rules::{ProjectTrust, RulesSettings, RulesSource};
use crate::skill::default_skill_dirs_with_user_config;
use crate::skill_source::SkillCatalogSource;
use crate::{AgentInvocationContext, AgentModel, AgentRuntime, Role, RuntimeError};
pub(crate) mod backend;
mod benchmark;
mod checkpoint;
mod health;
mod hosted_search;
use health::RunHealth;
mod image_generation;
mod images;
mod initial_selection;
mod output_limits;
mod reason_display;
mod reasoning_pins;
pub mod video;
pub use initial_selection::InitialProviderSelection;
pub(crate) mod provider_capacity;
mod stage_scan;
use provider_capacity::CapacityClient;
pub use provider_capacity::{
    ProviderCapacity, ProviderReservation, QuotaHold, QuotaWaitRegistration,
    apply_resident_session_limit,
};

/// composition root に production の project root と sandbox factory を渡す seam。
pub struct WorkspaceSeam {
    project_root: PathBuf,
    factory: Arc<dyn crate::SandboxFactory>,
}

impl WorkspaceSeam {
    /// production project root から workspace seam を生成する。
    ///
    /// # Errors
    /// project root を canonicalize できない場合に [`RuntimeError::Workspace`] を返す。
    pub fn production(project_root: PathBuf) -> Result<Self, RuntimeError> {
        Self::with_factory(project_root, Arc::new(crate::network::PlatformFactory))
    }

    /// Core composition: register every per-run sandbox probe in its central ledger.
    pub fn production_owned(
        project_root: PathBuf,
        ledger: sandbox::SpawnLedger,
    ) -> Result<Self, RuntimeError> {
        Self::with_factory(
            project_root,
            Arc::new(crate::network::OwnedPlatformFactory(ledger)),
        )
    }

    /// sandbox factory を明示した workspace seam を生成する。
    ///
    /// bwrap 実行環境を持たない CI でも run ごとの sandbox の結線を検証できるように
    /// するテスト seam。production 経路は [`WorkspaceSeam::production`] を使うこと。
    ///
    /// # Errors
    /// project root を canonicalize できない場合に [`RuntimeError::Workspace`] を返す。
    pub fn with_factory(
        project_root: PathBuf,
        factory: Arc<dyn crate::SandboxFactory>,
    ) -> Result<Self, RuntimeError> {
        let project_root =
            std::fs::canonicalize(&project_root).map_err(|error| RuntimeError::Workspace {
                detail: format!("{}: {error}", project_root.display()),
            })?;
        Ok(Self {
            project_root,
            factory,
        })
    }

    /// canonical な project root を返す。
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub(crate) fn into_factory(self) -> Arc<dyn crate::SandboxFactory> {
        self.factory
    }
}

/// runtime の全外部依存を一度に渡す composition 入力。
pub struct RuntimeComposition<'a> {
    pub config: &'a config::Config,
    /// 明示指定がなければ標準のユーザ config ディレクトリを遅延解決する。
    pub user_config_dir: Option<PathBuf>,
    /// models.dev カタログのキャッシュディレクトリ。明示指定がなければ
    /// [`catalog::default_cache_dir`] を遅延解決する。
    pub model_catalog_dir: Option<PathBuf>,
    pub bus: Arc<EventBus>,
    pub executor: Arc<ToolExecutor>,
    pub credential_store: Arc<dyn CredentialStore>,
    pub env: Arc<dyn routing::EnvLookup>,
    pub model_source: ModelSource,
    pub workspace: Option<WorkspaceSeam>,
}

/// runtime が使用するモデル境界の供給元。
pub enum ModelSource {
    Configured,
    Fixed(Arc<dyn AgentModel>),
}

/// edge composition の失敗。
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CompositionError {
    #[error("no providers configured")]
    NoProvidersConfigured,
    #[error("invalid startup runtime promotion")]
    InvalidStartup,
    #[error(transparent)]
    Routing(#[from] RoutingError),
}

/// composition 時点で確定したモデル identity。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelIdentity {
    Fixed,
    Routed {
        profiles: Vec<String>,
        selected: BTreeMap<String, String>,
    },
}

/// runtime kernel と edge で確定した identity の組。
pub struct ComposedRuntime {
    pub runtime: AgentRuntime,
    pub model_identity: ModelIdentity,
}

/// 設定または固定モデルから runtime を単一経路で構築する。
///
/// # Errors
/// configured source の provider 構成が失敗した場合に返す。
pub fn compose_runtime(input: RuntimeComposition<'_>) -> Result<ComposedRuntime, CompositionError> {
    compose_runtime_with_catalog_cache(input, providers::default_codex_catalog_cache())
}

/// Composes clients and metadata resolution with the same explicitly scoped cache.
/// # Errors
/// Returns the same configuration errors as [`compose_runtime`].
pub fn compose_runtime_with_catalog_cache(
    input: RuntimeComposition<'_>,
    cache: Arc<providers::CodexCatalogCache>,
) -> Result<ComposedRuntime, CompositionError> {
    compose_runtime_inner(input, None, cache)
}

/// Producer-free seed for DB Adopt and owner claims. Promotion retains the same
/// RunStore, physical proof and runtime identity; it never opens another writer.
/// The model is deliberately unconfigured until the host finishes claiming.
pub struct StartupRuntime {
    runtime: AgentRuntime,
    model: Arc<SwitchableModel>,
    root: PathBuf,
}
impl StartupRuntime {
    pub fn new(bus: Arc<EventBus>, workspace: WorkspaceSeam, store: crate::RunStore) -> Self {
        let model = Arc::new(SwitchableModel::new(Arc::new(UnconfiguredModel)));
        let root = workspace.project_root().to_path_buf();
        let runtime = AgentRuntime::with_sandbox_factory(
            bus.clone(),
            Arc::new(ToolExecutor::new(bus)),
            model.clone(),
            workspace.into_factory(),
        )
        .with_run_store(store);
        Self {
            runtime,
            model,
            root,
        }
    }
    pub fn runtime(&self) -> &AgentRuntime {
        &self.runtime
    }
    /// Only a fresh startup seed may be promoted. This is not a live reload or
    /// a cache boundary, and must not replace any sent provider prefix.
    pub fn compose(
        self,
        input: RuntimeComposition<'_>,
    ) -> Result<ComposedRuntime, CompositionError> {
        if !self.runtime.list_agents().is_empty()
            || input.workspace.is_some()
            || !Arc::ptr_eq(&self.runtime.shared.bus, &input.bus)
        {
            return Err(CompositionError::InvalidStartup);
        }
        compose_runtime_inner(input, Some(self), providers::default_codex_catalog_cache())
    }
}
fn compose_runtime_inner(
    input: RuntimeComposition<'_>,
    mut seed: Option<StartupRuntime>,
    catalog_cache: Arc<providers::CodexCatalogCache>,
) -> Result<ComposedRuntime, CompositionError> {
    let repo_root = input
        .workspace
        .as_ref()
        .map(|seam| seam.project_root().to_path_buf())
        .or_else(|| seed.as_ref().map(|seed| seed.root.clone()));
    let user_dir = input
        .user_config_dir
        .clone()
        .or_else(config::user_config_dir);
    let bus = Arc::clone(&input.bus);
    let mut build = |bus, executor, model, workspace| {
        if let Some(seed) = seed.take() {
            *seed
                .runtime
                .shared
                .executor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = executor;
            seed.model.replace(model);
            seed.runtime
        } else {
            compose_agent_runtime(bus, executor, model, workspace)
        }
    };
    let composed = match input.model_source {
        ModelSource::Fixed(model) => ComposedRuntime {
            runtime: build(input.bus, input.executor, model, input.workspace),
            model_identity: ModelIdentity::Fixed,
        },
        ModelSource::Configured => {
            let model = compose_routed_model(
                input.config,
                ComposeDeps {
                    credential_store: Arc::clone(&input.credential_store),
                    event_bus: Some(Arc::clone(&input.bus)),
                    env: input.env,
                    catalog: ModelCatalog::new(),
                    factory: FactoryOptions {
                        codex_catalog_cache: Some(catalog_cache.clone()),
                        codex_lock_dir: user_dir.as_ref().map(|directory| directory.join("locks")),
                        claude_sdk_config_dir: user_dir.clone(),
                        ..Default::default()
                    },
                },
                input.model_catalog_dir.clone(),
            )?;
            let profiles = model.providers.keys().cloned().collect();
            let selected = routed_roles()
                .into_iter()
                .map(|role| (role_key(role).to_string(), model.selected_model(role, None)))
                .collect();
            ComposedRuntime {
                runtime: build(input.bus, input.executor, model, input.workspace),
                model_identity: ModelIdentity::Routed { profiles, selected },
            }
        }
    };
    let runtime = composed.runtime.with_model_resolution_and_catalog_cache(
        input.config,
        Some(input.credential_store),
        input.model_catalog_dir,
        catalog_cache,
    );
    let runtime = runtime.with_project_rules(Arc::new(RulesSource::new(
        ProjectTrust::Unapproved,
        RulesSettings::from(&input.config.rules),
        None,
        repo_root.clone(),
        user_dir
            .as_ref()
            .map(|directory| directory.join("AGENTS.md")),
    )));
    let source = SkillCatalogSource::new(
        input.config.clone(),
        user_dir.clone(),
        Vec::new(),
        default_skill_dirs_with_user_config(repo_root.as_deref(), user_dir.as_deref()),
        bus,
    );
    let runtime = runtime.with_skill_source(Arc::new(source));
    runtime.configure_shell_escalation(
        &runtime
            .shared
            .executor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        None,
    );
    Ok(ComposedRuntime {
        runtime,
        model_identity: composed.model_identity,
    })
}

fn compose_agent_runtime(
    bus: Arc<EventBus>,
    executor: Arc<ToolExecutor>,
    model: Arc<dyn AgentModel>,
    workspace: Option<WorkspaceSeam>,
) -> AgentRuntime {
    match workspace {
        Some(seam) => AgentRuntime::with_sandbox_factory(bus, executor, model, seam.into_factory()),
        None => AgentRuntime::new(bus, executor, model),
    }
}

/// routing の解決結果を provider request へ変換する AgentModel adapter。
pub struct RoutedModel {
    router: routing::Router,
    tool_router: routing::Router,
    providers: BTreeMap<String, routing::ComposedProvider>,
    affinity: Mutex<SessionAffinity>,
    checkpoint_inputs: Mutex<BTreeMap<String, crate::quiesce::ProviderInput>>,
    recovery_output_limits: Mutex<BTreeMap<String, checkpoint::RecoveryOutputLimit>>,
    /// Failure health is shared only by requests carrying the same run ID.
    cooldown_policy: config::CooldownConfig,
    health_by_run: Mutex<BTreeMap<String, RunHealth>>,
    agents: config::AgentsConfig,
    prompt_config: Option<config::Config>,
    admission_routes: Vec<routing::ResolvedRoute>,
    /// フォールバックの一周で Retry-After を待つ上限。
    max_retry_after_wait: std::time::Duration,
    /// 設定で決まる context window。キーは `profile/model` とモデル ID。
    configured_windows: BTreeMap<String, u64>,
    /// Configured effort choices by profile, then model ID.
    effort_levels: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    verification:
        tokio::sync::OnceCell<BTreeMap<String, Result<Vec<String>, providers::ProviderError>>>,
    /// Admission reports unverified routes other than the selected one once per composition.
    unverified_reported: std::sync::atomic::AtomicBool,
    /// Set by a test that needs the records of a build before the backend choice: the choice stays
    /// in memory but is not among the pins this model hands out for saving.
    saves_without_backend_metadata: std::sync::atomic::AtomicBool,
    /// Per run, the profile whose SDK backend answered its latest ordinary agent request, until the
    /// run's loop takes it with the response. The loop, not this model, keeps what it means.
    sdk_answers: Mutex<BTreeMap<String, String>>,
    event_bus: Option<Arc<EventBus>>,
    provider_configs: BTreeMap<String, config::ProviderProfileConfig>,
    image_input: tokio::sync::OnceCell<BTreeMap<String, bool>>,
    /// Disk-backed models.dev data read once; context-window and image-input lookups use it.
    metadata_catalog: tokio::sync::OnceCell<Option<Arc<catalog::ModelCatalog>>>,
    /// models.dev read from the local cache only, for sizing side questions: it never waits
    /// on the network and leaves `metadata_catalog` (and the image-input decision) alone.
    cached_metadata_catalog: tokio::sync::OnceCell<Option<Arc<catalog::ModelCatalog>>>,
    /// Catalog generations for output limits, pinned per run and shared across reconfiguration.
    output_limits: std::sync::RwLock<OutputLimitCatalogs>,
    /// Per run, the reasoning controls it was first sent with, shared across reconfiguration.
    pins: std::sync::RwLock<ReasoningPins>,
    /// models.dev cache directory; `None` uses [`catalog::default_cache_dir`].
    metadata_catalog_dir: Option<PathBuf>,
    model_presets: BTreeMap<String, config::ModelPresetConfig>,
    /// Last sent (or prepared switch boundary) editing interface, per run/role chain.
    edit_tools_by_run: Mutex<BTreeMap<(String, String), config::EditToolConfig>>,
    /// In-flight request counts per profile, shared with every model of the same core.
    capacity: ProviderCapacity,
    /// The profile clients of `providers`, wrapped to take a slot around each inference call:
    /// the profile's own client, and for a subscription profile the client of each backend.
    capacity_clients: BTreeMap<(String, Option<config::SubscriptionBackend>), Arc<CapacityClient>>,
    /// Validation failures of new runs' stopped heads, held from admission to first selection.
    held_admission: Mutex<BTreeMap<String, verification::HeldAdmission>>,
}

impl RoutedModel {
    /// The pin store of the runs this model serves.
    fn pins(&self) -> ReasoningPins {
        self.pins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns credential-free profiles in name order. Image models are left out: a
    /// picker selects a conversation model, and image models only serve the
    /// image generator (ADR 0038).
    pub fn available_profiles(&self) -> Vec<ProfileSummary> {
        self.providers
            .iter()
            .map(|(name, provider)| ProfileSummary {
                name: name.clone(),
                provider_type: provider.profile.provider_type,
                models: provider
                    .profile
                    .models
                    .iter()
                    .filter(|model| self.model_kind(name, model) == config::ModelKind::Chat)
                    .cloned()
                    .collect(),
                default_model: (self.model_kind(name, &provider.profile.default_model)
                    == config::ModelKind::Chat)
                    .then(|| provider.profile.default_model.clone()),
                effort_levels: self.effort_levels.get(name).cloned().unwrap_or_default(),
                api_protocol: provider.profile.api_protocol,
                supports_fast: self
                    .provider_configs
                    .get(name)
                    .is_some_and(|config| config.supports_fast),
            })
            .collect()
    }

    pub fn new(composed: ComposedProviders, agents: config::AgentsConfig) -> Self {
        Self {
            tool_router: composed
                .router
                .clone()
                .requiring_capability(Capability::ToolCalling),
            router: composed.router,
            cooldown_policy: config::CooldownConfig::default(),
            health_by_run: Mutex::default(),
            providers: composed.providers,
            affinity: Mutex::new(SessionAffinity::default()),
            checkpoint_inputs: Mutex::default(),
            recovery_output_limits: Mutex::default(),
            agents,
            prompt_config: None,
            admission_routes: Vec::new(),
            max_retry_after_wait: std::time::Duration::from_secs(
                config::FallbackConfig::default().max_retry_after_wait_secs,
            ),
            configured_windows: BTreeMap::new(),
            effort_levels: BTreeMap::new(),
            verification: tokio::sync::OnceCell::new(),
            unverified_reported: std::sync::atomic::AtomicBool::new(false),
            saves_without_backend_metadata: std::sync::atomic::AtomicBool::new(false),
            sdk_answers: Mutex::new(BTreeMap::new()),
            event_bus: None,
            provider_configs: BTreeMap::new(),
            image_input: tokio::sync::OnceCell::new(),
            metadata_catalog: tokio::sync::OnceCell::new(),
            cached_metadata_catalog: tokio::sync::OnceCell::new(),
            output_limits: std::sync::RwLock::new(OutputLimitCatalogs::new()),
            pins: std::sync::RwLock::new(ReasoningPins::new()),
            metadata_catalog_dir: None,
            model_presets: BTreeMap::new(),
            edit_tools_by_run: Mutex::new(BTreeMap::new()),
            capacity: ProviderCapacity::new(),
            capacity_clients: BTreeMap::new(),
            held_admission: Mutex::default(),
        }
    }

    /// Counts every inference call of each profile in `capacity`, which other models of the
    /// same core share. Without this call the model sends without a limit.
    #[must_use]
    pub fn with_capacity(mut self, capacity: ProviderCapacity) -> Self {
        for (name, provider) in &mut self.providers {
            let wrap = |client: &Arc<dyn providers::ProviderClient>| {
                Arc::new(CapacityClient::new(
                    Arc::clone(client),
                    name,
                    capacity.clone(),
                ))
            };
            let wrapped = wrap(&provider.client);
            provider.client = Arc::clone(&wrapped) as Arc<dyn providers::ProviderClient>;
            self.capacity_clients.insert((name.clone(), None), wrapped);
            if let Some(clients) = &mut provider.subscription {
                let wrapped = wrap(&clients.sdk);
                clients.sdk = Arc::clone(&wrapped) as Arc<dyn providers::ProviderClient>;
                self.capacity_clients.insert(
                    (name.clone(), Some(config::SubscriptionBackend::AgentSdk)),
                    wrapped,
                );
            }
        }
        self.capacity = capacity;
        self
    }

    async fn accepts_images(
        &self,
        messages: &[Message],
        profile: &str,
        base_model_id: &str,
    ) -> bool {
        if !images::has_tool_result_images(messages) {
            return true;
        }
        let models = self
            .image_input
            .get_or_init(|| async {
                if self.provider_configs.is_empty() {
                    return BTreeMap::new();
                }
                match self.metadata_catalog().await {
                    Some(catalog) => {
                        crate::model_resolve::image_input_models(&self.provider_configs, catalog)
                    }
                    None => BTreeMap::new(),
                }
            })
            .await;
        models
            .get(&format!("{profile}/{base_model_id}"))
            .copied()
            .unwrap_or(true)
    }

    /// クールダウンの既定期間を設定し、空の状態から始める。
    #[must_use]
    pub fn with_cooldown(mut self, policy: config::CooldownConfig) -> Self {
        self.cooldown_policy = policy;
        self.health_by_run = Mutex::default();
        self
    }

    fn router_for(&self, requires_tools: bool) -> &routing::Router {
        if requires_tools {
            &self.tool_router
        } else {
            &self.router
        }
    }

    /// ロールのバインディングからチェーンを展開し、セッションのピン (なければ先頭) を解決する。
    fn resolve_binding(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        requires_tools: bool,
    ) -> Result<(config::types::agents::ResolvedAgentBinding, ChainChoice), RuntimeError> {
        let router = self.existing_run_router(&invocation.run_id, requires_tools);
        self.resolve_binding_in(
            &mut self
                .affinity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            invocation,
            role,
            &router,
        )
    }

    /// [`Self::resolve_binding`] を、指定したアフィニティ上で行う。
    fn resolve_binding_in(
        &self,
        affinity: &mut SessionAffinity,
        invocation: &AgentInvocationContext,
        role: Role,
        router: &routing::Router,
    ) -> Result<(config::types::agents::ResolvedAgentBinding, ChainChoice), RuntimeError> {
        let category = invocation.category.as_deref();
        let binding =
            self.binding_for_invocation(role, category, invocation.review_basis.as_ref())?;
        let resolution_error =
            |error| route_resolution_error(error, role, category, &binding.models);
        let chain = router
            .chain(chain_key(role, category), &binding.models)
            .map_err(resolution_error)?;
        self.ensure_chat_chain(&chain)?;
        let position = router
            .resolve_chain(affinity, &invocation.run_id, &chain)
            .map_err(resolution_error)?;
        Ok((binding, ChainChoice { chain, position }))
    }

    fn binding_for_invocation(
        &self,
        role: Role,
        category: Option<&str>,
        review_basis: Option<&crate::ReviewBasis>,
    ) -> Result<config::ResolvedAgentBinding, RuntimeError> {
        let mut binding = self
            .agents
            .binding_for(role_key(role), category)
            .map_err(model_error)?;
        if let Some(basis) = review_basis {
            if role != Role::Reviewer || category.is_some() || basis.models.is_empty() {
                return Err(model_error("invalid saved final-review binding"));
            }
            binding.models.clone_from(&basis.models);
        }
        Ok(binding)
    }

    /// The kind of `model` on `profile`: its registration, else the ID (ADR 0038).
    fn model_kind(&self, profile: &str, model: &str) -> config::ModelKind {
        self.provider_configs.get(profile).map_or_else(
            || config::ModelKind::infer(model),
            |config| config.model_kind(model),
        )
    }

    /// Refuses a conversation or summary chain with a member that is not a chat model,
    /// before anything is sent (ADR 0038). Like a missing route, the whole chain fails
    /// when it is used, whichever member would answer.
    fn ensure_chat_chain(&self, chain: &routing::Chain) -> Result<(), RuntimeError> {
        for member in chain.members() {
            let kind = self.model_kind(&member.target.profile, &member.target.model_id);
            if kind != config::ModelKind::Chat {
                return Err(RuntimeError::ModelKindMismatch {
                    origin: format!("chain `{}` route `{}`", chain.key(), member.route),
                    profile: member.target.profile.clone(),
                    model: member.target.model_id.clone(),
                    kind,
                });
            }
        }
        Ok(())
    }

    /// 要約に使うメンバーを選ぶ (ADR 0030)。
    ///
    /// `agents.roles.compactor` のチェーンがあればそれを、なければ実行中ロールのチェーンを使い、
    /// context window が入力より大きいメンバーだけを残す。run のピン先が残っていればそこから
    /// 始めるが、要約の結果でピンは動かさない。
    ///
    /// compactor のチェーンがあるとき、呼び出し側は `AgentModel::summary_stages` の候補を
    /// 1 つずつ `invocation.summary_stage` に入れて呼ぶ。候補はそのチェーンの位置の 1 メンバー
    /// だけで、fallback はしない (`Whole` は上の選び方のまま)。
    async fn resolve_summary_invocation(
        &self,
        router: &routing::Router,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ResolvedInvocation, RuntimeError> {
        let category = invocation.category.as_deref();
        let compactor = &self.agents.roles.compactor;
        let stage = invocation.summary_stage;
        let use_compactor = match stage {
            crate::SummaryStage::Whole => !compactor.models.is_empty(),
            crate::SummaryStage::Compactor(_) => true,
            crate::SummaryStage::Role(_) => false,
        };
        let (key, models, generation) = if use_compactor {
            (
                "compactor".to_owned(),
                compactor.models.clone(),
                compactor.generation.clone(),
            )
        } else {
            let binding =
                self.binding_for_invocation(role, category, invocation.review_basis.as_ref())?;
            (
                chain_key(role, category),
                binding.models,
                binding.generation,
            )
        };
        let needed = crate::compaction::estimator::estimate_tokens(messages)
            .saturating_add(crate::compaction::estimator::estimate_tool_tokens(tools));
        let mut scratch = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let resolution_error = |error| route_resolution_error(error, role, category, &models);
        let chain = router.chain(key, &models).map_err(resolution_error)?;
        self.ensure_chat_chain(&chain)?;
        // A staged candidate is one member of the chain as configured: its position counts
        // before the window filter, so it is the member `summary_stages` named.
        let chain = match stage {
            crate::SummaryStage::Role(wanted) | crate::SummaryStage::Compactor(wanted) => {
                let seen = std::cell::Cell::new(0_usize);
                chain.filtered(|_| {
                    let position = seen.get();
                    seen.set(position + 1);
                    position == wanted
                })
            }
            crate::SummaryStage::Whole => chain,
        };
        // A compactor candidate whose profile a quota rule stops is left out like one that cannot
        // hold the input: nothing is requested from it and the summary moves on to its next
        // candidate. The role chain's members and a whole-chain request are not judged here.
        let chain = if matches!(stage, crate::SummaryStage::Compactor(_)) {
            chain.filtered(|member| self.capacity.quota_stop(&member.target.profile).is_none())
        } else {
            chain
        };
        // Candidates are sized against models.dev, which must be loaded before the filter
        // (a restored conversation may summarize before any request has loaded it). This
        // reads the shared cell only; the output-limit generation pins are left alone.
        self.metadata_catalog().await;
        let chain = chain.filtered(|member| {
            self.context_window(&member.target)
                .is_none_or(|window| window > needed)
        });
        let position = router
            .resolve_chain(&mut scratch, &invocation.run_id, &chain)
            .map_err(resolution_error)?;
        let choice = ChainChoice { chain, position };
        let member = choice.chain.member(choice.position);
        // A candidate is one request to the one member: when it fails, the summary loop moves on to
        // the next candidate, so the router must not retry the member or fall back by itself.
        // The failure is still classified and its cooldown recorded where it happens.
        let staged = !matches!(stage, crate::SummaryStage::Whole);
        Ok(ResolvedInvocation {
            route: member.target.clone(),
            reasoning_effort: member.reasoning_effort.clone(),
            generation,
            chain: (!staged).then_some(choice),
            pin_on_success: false,
            pinned_before: None,
        })
    }

    /// 具体モデルの context window。設定を優先し、次にルーターのカタログ、最後に models.dev
    /// のキャッシュ (Cursor docs 表は models.dev に無いモデルの予備)。不明なら `None`。
    fn context_window(&self, route: &routing::ResolvedRoute) -> Option<u64> {
        let base_model_id = route.model_id.as_str();
        self.configured_windows
            .get(&format!("{}/{base_model_id}", route.profile))
            .or_else(|| self.configured_windows.get(base_model_id))
            .copied()
            .filter(|window| *window > 0)
            .or_else(|| {
                self.router
                    .catalog()
                    .get(base_model_id)
                    .map(|entry| entry.context_window)
                    .filter(|window| *window > 0)
            })
            .or_else(|| self.metadata_window(&route.profile, &route.model_id))
            .filter(|window| *window > 0)
    }

    /// models.dev のキャッシュが読み込み済み (共有セル、なければ btw 用のローカル読み取り) ならそれで、なければ予備の表だけで解決した window。
    fn metadata_window(&self, profile: &str, model_id: &str) -> Option<u64> {
        let provider = self.provider_configs.get(profile)?;
        let entry = provider
            .models
            .iter()
            .find(|entry| entry.id == model_id)
            .cloned()
            .unwrap_or_else(|| config::ModelEntryConfig::enabled(model_id));
        let catalog = self
            .metadata_catalog
            .get()
            .and_then(|catalog| catalog.as_deref())
            .or_else(|| {
                self.cached_metadata_catalog
                    .get()
                    .and_then(|catalog| catalog.as_deref())
            });
        crate::model_resolve::resolve_model_metadata(
            &entry,
            &self.model_presets,
            catalog,
            Some(profile),
            Some(provider.provider_type),
        )
        .context_window
    }
}

impl RoutedModel {
    /// The request the run's next inference will be on the resident SDK backend (the same model,
    /// instructions, tool catalog and settings the SDK client compares a candidate's identity
    /// with), and the backend's staging host. `None` when the route is not that backend.
    async fn sdk_next_request(
        &self,
        request: &crate::SdkBoundaryRequest<'_>,
    ) -> Result<
        Option<(
            &dyn providers::SummaryBoundaryHost,
            ChatRequest,
            crate::SdkFirstRequest,
            Arc<dyn providers::ProviderClient>,
        )>,
        RuntimeError,
    > {
        let (resolved, backend, provider, client) = if request.recovery {
            // The stopped boundary is completed for the member the run is on, on a copy of its
            // affinity: nothing is pinned and no backend is recorded by this look.
            let (resolved, mut scratch) =
                self.resolve_recovery(request.invocation, request.role, !request.tools.is_empty())?;
            let Some(provider) = self.providers.get(&resolved.route.profile) else {
                return Ok(None);
            };
            let backend = Self::backend_in(
                &mut scratch,
                &request.invocation.run_id,
                event_bus::RequestPurpose::Agent,
                provider,
            )?;
            let client = provider.client_for(backend);
            (resolved, backend, provider, client)
        } else {
            let resolved =
                self.resolve_invocation(request.invocation, request.role, request.tools)?;
            let Some(provider) = self.providers.get(&resolved.route.profile) else {
                return Ok(None);
            };
            let (backend, client) = self.run_client(
                &request.invocation.run_id,
                event_bus::RequestPurpose::Agent,
                provider,
            )?;
            (resolved, backend, provider, client)
        };
        let Some(host) = client
            .summary_boundary_host()
            .filter(|_| backend == Some(config::SubscriptionBackend::AgentSdk))
        else {
            return Ok(None);
        };
        // A boundary that names a role-chain member is staged (and asked about) only for that
        // member: the request it is for must be routed to it, whatever the run's selection says
        // now.
        if let Some(declared) = request.boundary.member() {
            let routed = crate::cache_boot::member_identity(&resolved.route.member_key());
            if routed != declared {
                return Err(model_error(format!(
                    "the role-chain switch of run {} was declared for member {declared}, but its next request is routed to {}/{}; nothing was staged and the history was not changed",
                    request.invocation.run_id, resolved.route.profile, resolved.route.model_id
                )));
            }
        }
        let (chat, first) = self
            .sdk_chat(
                request.invocation,
                &resolved,
                provider,
                client,
                request.tools,
                request.after,
            )
            .await?;
        let raw = self.unwrapped_client(&resolved.route.profile, backend, client);
        Ok(Some((host, chat, first, raw)))
    }

    /// The client a launch host is taken from: the one inside the capacity wrapper (its own
    /// launch host is the SDK client's), or `client` itself when it is not wrapped.
    fn unwrapped_client(
        &self,
        profile: &str,
        backend: Option<config::SubscriptionBackend>,
        client: &Arc<dyn providers::ProviderClient>,
    ) -> Arc<dyn providers::ProviderClient> {
        self.capacity_clients
            .get(&(profile.to_owned(), backend))
            .map_or_else(|| Arc::clone(client), |wrapped| Arc::clone(wrapped.inner()))
    }

    /// The request the run's next inference is on the resident SDK backend, for `messages`, and
    /// what it is made of (see [`crate::SdkFirstRequest`]). One builder for the preparation of a
    /// boundary and for the look that proves the request that follows it is the same.
    async fn sdk_chat(
        &self,
        invocation: &AgentInvocationContext,
        resolved: &ResolvedInvocation,
        provider: &routing::ComposedProvider,
        client: &Arc<dyn providers::ProviderClient>,
        input_tools: &[ToolSpec],
        messages: &[Message],
    ) -> Result<(ChatRequest, crate::SdkFirstRequest), RuntimeError> {
        let route = &resolved.route;
        let base_model_id = route.model_id.as_str();
        let model_allows_tools = !matches!(
            self.router
                .catalog()
                .capability_support(base_model_id, Capability::ToolCalling),
            CapabilitySupport::Unsupported
        );
        let edit_tool = crate::edit_tools::selection(
            true,
            Some(provider.profile.edit_tool_for(&route.model_id)),
        )
        .expect("resolved provider has an edit interface");
        let mut tools = if model_allows_tools && client.capabilities().tool_use {
            crate::edit_tools::narrow(input_tools, edit_tool)
        } else {
            Vec::new()
        };
        let accepts_images = self
            .accepts_images(messages, &route.profile, base_model_id)
            .await;
        crate::tool_input_secret::check_messages(
            messages.iter().enumerate(),
            crate::tool_input_secret::Boundary::Request,
        )?;
        let projected = video::shape(
            &video::RequestFacts {
                protocol: provider.profile.api_protocol,
                wire_model: base_model_id,
                purpose: event_bus::RequestPurpose::Agent,
                benchmark: false,
                history: invocation.video_history,
            },
            &mut tools,
            messages,
        )?;
        let after = projected.as_deref().unwrap_or(messages);
        let chat = ChatRequest {
            sdk_boundary: None,
            tool_choice: None,
            responses_replay: Some(replay_metadata(route)),
            output_schema: None,
            model: base_model_id.to_owned(),
            messages: images::for_model(after, &tools, accepts_images),
            tools,
            temperature: resolved.generation.temperature,
            max_tokens: self
                .output_limit(&invocation.run_id, route, resolved.generation.max_tokens)
                .await,
            reasoning_effort: resolved.reasoning_effort.clone(),
            service_tier: replay_service_tier(route.attributes.speed),
            access_program: access_program(route.attributes.daybreak),
            observation: Some(ObservationContext {
                attempts: None,
                turn: invocation.turn.clone(),
                run_id: invocation.run_id.clone(),
                purpose: event_bus::RequestPurpose::Agent,
                cache_observation: None,
                reasoning_pin: None,
            }),
        };
        let first = crate::SdkFirstRequest::of(route, edit_tool, &chat);
        Ok((chat, first))
    }

    /// The request of a run that holds a stopped boundary (see `AgentModel::sdk_recovery_request`)
    /// resolved on a copy of its affinity, with the router its own request would use. The run
    /// stays on the member it is pinned to: a resolution that would move it is an error, because
    /// the boundary completes only on the session of the member that was stopped.
    fn resolve_recovery(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        requires_tools: bool,
    ) -> Result<(ResolvedInvocation, SessionAffinity), RuntimeError> {
        let router = self.existing_run_router(&invocation.run_id, requires_tools);
        let mut scratch = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let resolved = self.resolve_invocation_in(invocation, role, &router, &mut scratch)?;
        if let (Some(before), Some(_)) = (&resolved.pinned_before, &resolved.chain)
            && *before != resolved.route.member_key()
        {
            return Err(model_error(format!(
                "the run is pinned to {}/{}, which is not available now, so its request would move to {}/{}",
                before.profile, before.model, resolved.route.profile, resolved.route.model_id
            )));
        }
        Ok((resolved, scratch))
    }

    fn route_edit_tool(&self, profile: &str, model: &str) -> Option<config::EditToolConfig> {
        let provider = self.providers.get(profile)?;
        // Keep the configured ID: an exact +fast entry overrides its base model.
        Some(provider.profile.edit_tool_for(model))
    }

    // 通常生成と公式 compaction で override / role / category の解決を揃える。
    fn resolve_invocation(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
    ) -> Result<ResolvedInvocation, RuntimeError> {
        let router = self.existing_run_router(&invocation.run_id, !tools.is_empty());
        self.resolve_invocation_with_router(invocation, role, &router)
    }

    fn resolve_invocation_with_router(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        router: &routing::Router,
    ) -> Result<ResolvedInvocation, RuntimeError> {
        self.resolve_invocation_in(
            invocation,
            role,
            router,
            &mut self
                .affinity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn resolve_invocation_in(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        router: &routing::Router,
        affinity: &mut SessionAffinity,
    ) -> Result<ResolvedInvocation, RuntimeError> {
        if invocation.review_basis.is_some() && invocation.model_preference.is_some() {
            return Err(model_error(
                "model preference cannot override a final-review chain",
            ));
        }
        Ok(match &invocation.model_preference {
            Some(preference) => {
                // Explicit user selection is authoritative: never apply ADR 0004 fallback.
                let provider =
                    self.providers
                        .get(&preference.profile)
                        .ok_or_else(|| RuntimeError::Model {
                            reason: format!(
                                "selected provider profile `{}` is not configured",
                                preference.profile
                            ),
                        })?;
                let model_id = preference
                    .model
                    .as_ref()
                    .unwrap_or(&provider.profile.default_model);
                if !provider.profile.models.is_empty()
                    && !provider.profile.models.contains(model_id)
                {
                    return Err(RuntimeError::Model {
                        reason: format!(
                            "model `{model_id}` is not listed for profile `{}`",
                            preference.profile
                        ),
                    });
                }
                let kind = self.model_kind(&preference.profile, model_id);
                if kind != config::ModelKind::Chat {
                    return Err(RuntimeError::ModelKindMismatch {
                        origin: "the selected model".to_owned(),
                        profile: preference.profile.clone(),
                        model: model_id.clone(),
                        kind,
                    });
                }
                let attributes =
                    config::ModelAttributes::new(preference.speed, preference.daybreak);
                if let Some(problem) = provider.profile.attribute_problem(attributes) {
                    return Err(model_error(format!(
                        "the selected model `{}/{model_id}`: {problem}",
                        preference.profile
                    )));
                }
                ResolvedInvocation {
                    route: routing::ResolvedRoute {
                        profile: preference.profile.clone(),
                        model_id: model_id.clone(),
                        attributes,
                    },
                    generation: config::GenerationOverridesConfig::default(),
                    reasoning_effort: preference.reasoning_effort.clone(),
                    chain: None,
                    pin_on_success: false,
                    pinned_before: None,
                }
            }
            None => {
                let pinned_before = affinity
                    .pinned(
                        &invocation.run_id,
                        &chain_key(role, invocation.category.as_deref()),
                    )
                    .map(routing::RoutePin::member_key);
                let (binding, choice) =
                    self.resolve_binding_in(affinity, invocation, role, router)?;
                let member = choice.chain.member(choice.position);
                ResolvedInvocation {
                    route: member.target.clone(),
                    reasoning_effort: member.reasoning_effort.clone(),
                    generation: binding.generation,
                    chain: Some(choice),
                    pin_on_success: true,
                    pinned_before,
                }
            }
        })
    }

    /// Why the speed and Daybreak of `route` cannot be sent, or `None` when they can. A
    /// protocol that cannot carry them and a catalog that rules them out refuse; a catalog
    /// that is silent does not (the request is sent as asked).
    async fn attribute_refusal(
        &self,
        provider: &routing::ComposedProvider,
        route: &routing::ResolvedRoute,
        service_tier: Option<providers::ServiceTier>,
    ) -> Result<Option<String>, RuntimeError> {
        if route.attributes.is_default() && service_tier.is_none() {
            return Ok(None);
        }
        if let Some(problem) = provider.profile.attribute_problem(route.attributes) {
            return Ok(Some(problem));
        }
        let probe = ChatRequest {
            sdk_boundary: None,
            tool_choice: None,
            model: route.model_id.clone(),
            messages: Vec::new(),
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            service_tier,
            access_program: access_program(route.attributes.daybreak),
            output_schema: None,
            observation: None,
            responses_replay: None,
        };
        provider
            .client
            .attribute_refusal(&provider.auth, &probe)
            .await
            .map_err(provider_error)
    }

    /// Records that Codex refused the Daybreak of `route`: only this member (profile, model,
    /// speed and daybreak) stops, for the life of the run's health. The profile and the
    /// same model's other attributes stay usable, and nothing is persisted.
    fn record_member_stop(
        &self,
        route: &routing::ResolvedRoute,
        run_id: &str,
        bus: Option<&EventBus>,
    ) {
        let cooldown = self
            .run_health(run_id)
            .shared
            .record_member_stop(&route.member_key());
        tracing::warn!(profile = %cooldown.profile, model = ?cooldown.model,
            attributes = ?cooldown.attributes, "provider member stopped: access program not enabled");
        if let Some(bus) = bus.or(self.event_bus.as_deref()) {
            bus.emit(event_bus::Event::new(
                event_bus::ProviderEvent::CooldownStarted {
                    profile: cooldown.profile,
                    model: cooldown.model,
                    attributes: cooldown.attributes.and_then(attributes_label),
                    failure: event_bus::ProviderFailureKind::Auth,
                    cooldown_ms: None,
                    run_id: Some(run_id.to_owned()),
                },
            ));
        }
    }

    /// The run's next request goes to a destination that is not the SDK backend: a session that
    /// took the run over at a summary boundary and has not been sent its first request is
    /// reclaimed, and the boundary's SDK record is closed, so that nothing of it is left to be
    /// taken for the run's own copy. The failure to close it stops this request: what could not
    /// be confirmed gone is not left behind a run that goes on elsewhere.
    async fn close_sdk_boundary(
        &self,
        invocation: &AgentInvocationContext,
        route: &routing::ResolvedRoute,
        bus: Option<&EventBus>,
    ) -> Result<(), RuntimeError> {
        use providers::provider::claude_agent_sdk as sdk;
        let closed = sdk::close_unsent_boundary(&invocation.run_id)
            .await
            .map_err(|error| RuntimeError::Model {
                reason: format!(
                    "profile={} model={}: {error}",
                    route.profile, route.model_id
                )
                .chars()
                .take(500)
                .collect(),
            })?;
        if let (Some(closed), Some(bus)) = (closed, bus.or(self.event_bus.as_deref())) {
            bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
                source: "runtime::compose".into(),
                severity: event_bus::DiagnosticSeverity::Info,
                code: event_bus::event::diagnostic_codes::PROVIDER_SESSION_BOUNDARY.into(),
                detail: format!(
                    "boundary {} of {} (checkpoint {}): the request goes to {}/{}, which is not the SDK backend, so the SDK session{} was reclaimed unsent and the SDK record of the boundary was closed; the checkpoint stays committed",
                    closed.boundary_id,
                    invocation.run_id,
                    closed.checkpoint,
                    route.profile,
                    route.model_id,
                    closed
                        .reclaimed
                        .map_or_else(String::new, |session| format!(" {session}")),
                ),
                run_id: Some(invocation.run_id.clone()),
                thread_id: None,
                call_id: None,
            }));
        }
        Ok(())
    }

    /// 失敗をクールダウンへ記録し、開始・延長したら観測イベントを発行する。
    fn record_cooldown(
        &self,
        route: &routing::ResolvedRoute,
        failure: routing::FailureKind,
        retry_after: Option<std::time::Duration>,
        run_id: &str,
        bus: Option<&EventBus>,
    ) {
        let Some(cooldown) = self.run_health(run_id).shared.record_failure(
            &route.profile,
            &route.model_id,
            failure,
            retry_after,
            tokio::time::Instant::now().into_std(),
        ) else {
            return;
        };
        tracing::warn!(profile = %cooldown.profile, model = ?cooldown.model,
            duration = ?cooldown.duration, ?failure, "provider cooldown started");
        if let Some(bus) = bus.or(self.event_bus.as_deref()) {
            bus.emit(event_bus::Event::new(
                event_bus::ProviderEvent::CooldownStarted {
                    profile: cooldown.profile,
                    model: cooldown.model,
                    attributes: cooldown.attributes.and_then(attributes_label),
                    failure: failure.into(),
                    cooldown_ms: cooldown
                        .duration
                        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
                    run_id: Some(run_id.to_owned()),
                },
            ));
        }
    }

    async fn resolve_replay_scope_with_tier(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
        tier: Option<Option<providers::ServiceTier>>,
    ) -> Result<Option<providers::ResolvedResponsesScope>, RuntimeError> {
        let route = self.resolve_invocation(invocation, role, tools)?.route;
        let provider = &self.providers[&route.profile];
        let request = ChatRequest {
            sdk_boundary: None,
            tool_choice: None,
            model: route.model_id.clone(),
            messages: Vec::new(),
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            service_tier: tier.unwrap_or_else(|| replay_service_tier(route.attributes.speed)),
            access_program: access_program(route.attributes.daybreak),
            output_schema: None,
            observation: None,
            responses_replay: Some(replay_metadata(&route)),
        };
        provider
            .client
            .resolve_responses_scope(&provider.auth, &request)
            .await
            .map_err(provider_error)
    }

    fn switch_requirement(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        route: &routing::ResolvedRoute,
        pinned_before: Option<&routing::MemberKey>,
        messages: &[Message],
        chain_member: bool,
    ) -> Option<bool> {
        if invocation.purpose != event_bus::RequestPurpose::Agent {
            return None;
        }
        let edit_key = (
            invocation.run_id.clone(),
            chain_key(role, invocation.category.as_deref()),
        );
        let edit_tool = self.providers[&route.profile]
            .profile
            .edit_tool_for(&route.model_id);
        let carries_compaction = messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|b| matches!(b, providers::ContentBlock::Compaction { .. }));
        // The editing tool recorded with each carried blob when it was produced: the only evidence
        // of its interface after a restart. Blobs that disagree, or one without a record, prove
        // nothing.
        let recorded: Vec<Option<config::EditToolConfig>> = messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                providers::ContentBlock::Compaction { origin, .. } => Some(
                    origin
                        .as_ref()
                        .and_then(|origin| origin.edit_tool.as_deref())
                        .and_then(|name| {
                            config::EditToolConfig::ALL
                                .into_iter()
                                .find(|tool| tool.as_str() == name)
                        }),
                ),
                _ => None,
            })
            .collect();
        let recorded_tool = match recorded.split_first() {
            Some((Some(first), rest)) if rest.iter().all(|tool| *tool == Some(*first)) => {
                Some(*first)
            }
            _ => None,
        };
        let previous_edit_tool = self
            .edit_tools_by_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&edit_key)
            .copied()
            .or(recorded_tool);
        // A restored opaque checkpoint cannot reveal its editing interface unless it carries the
        // record above. New settings are not evidence of the interface that produced it.
        let unknown_checkpoint = previous_edit_tool.is_none() && carries_compaction;
        let incompatible_history = messages.iter().flat_map(|message| &message.content).any(|block| {
                        matches!((edit_tool, block),
                            (config::EditToolConfig::Edit, providers::ContentBlock::ToolUse { name, .. }) if name == "apply_patch")
                            || matches!((edit_tool, block),
                                (config::EditToolConfig::ApplyPatch, providers::ContentBlock::ToolUse { name, .. }) if matches!(name.as_str(), "edit" | "write"))
                    });
        let edit_switch = previous_edit_tool.is_some_and(|previous| previous != edit_tool);
        let resummarize = unknown_checkpoint
            || incompatible_history
            || edit_switch
            || (carries_compaction && !self.providers[&route.profile].client.replays_compaction());
        let target = route.member_key();
        let switching = edit_switch
            || pinned_before.is_some_and(|pin| *pin != target)
            || (chain_member
                && invocation
                    .model_system_destination
                    .as_ref()
                    .is_some_and(|applied| *applied != target));
        (resummarize || switching).then_some(resummarize)
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete_request(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: Option<&EventBus>,
        output_schema: Option<&providers::JsonSchema>,
        benchmark: Option<&crate::benchmark::BenchmarkModelSettings>,
        replay: Option<&crate::ResponsesReplayState>,
    ) -> Result<ChatResponse, RuntimeError> {
        self.complete_request_reserved(
            invocation,
            role,
            messages,
            tools,
            bus,
            output_schema,
            benchmark,
            replay,
            None,
            None,
            None,
        )
        .await
    }

    /// [`Self::complete_request`] for a run's first request, which may hold the slot chosen
    /// with it. The reservation is used by the first send to the profile it belongs to and is
    /// freed by anything else: a request that goes to another profile, a fallback, a model
    /// switch, a failure before the send, or a dropped future.
    #[allow(clippy::too_many_arguments)]
    async fn complete_request_reserved(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: Option<&EventBus>,
        output_schema: Option<&providers::JsonSchema>,
        benchmark: Option<&crate::benchmark::BenchmarkModelSettings>,
        replay: Option<&crate::ResponsesReplayState>,
        reservation: Option<ProviderReservation>,
        first: Option<&crate::SdkFirstRequest>,
        call: Option<&crate::MainCall>,
    ) -> Result<ChatResponse, RuntimeError> {
        // A history that ends in an SDK rejection that was not continued goes nowhere but to the
        // session that holds the rejection, as the one request that releases it (C1). Whatever the
        // router would do instead (another member, a fallback, a switch to be prepared by summary)
        // is refused here and ends the run (C2, C3): the history is never answered by a model that
        // did not see the batch.
        let release = if crate::sdk_rejection::pending(messages, crate::sdk_rejection::Extent::Safe)
        {
            let target = (invocation.purpose == event_bus::RequestPurpose::Agent)
                .then(|| providers::provider::claude_agent_sdk::held_target(&invocation.run_id))
                .flatten();
            let Some(target) = target else {
                return Err(RuntimeError::Model {
                    reason: crate::sdk_rejection::CONTINUATION_REFUSED.to_owned(),
                });
            };
            Some(target)
        } else {
            None
        };
        let result = self
            .complete_request_attempts(
                invocation,
                role,
                messages,
                tools,
                bus,
                output_schema,
                benchmark,
                replay,
                reservation,
                release.as_ref(),
                first,
                call,
            )
            .await;
        if release.is_none() {
            return result;
        }
        result.map_err(sdk_rejection_release_error)
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete_request_attempts(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: Option<&EventBus>,
        output_schema: Option<&providers::JsonSchema>,
        benchmark: Option<&crate::benchmark::BenchmarkModelSettings>,
        replay: Option<&crate::ResponsesReplayState>,
        mut reservation: Option<ProviderReservation>,
        release: Option<&providers::provider::claude_agent_sdk::HeldTarget>,
        first: Option<&crate::SdkFirstRequest>,
        call: Option<&crate::MainCall>,
    ) -> Result<ChatResponse, RuntimeError> {
        if let Some(call) = call {
            call.send.mark_unsent();
        }
        let health = self.run_health(&invocation.run_id);
        let router = self
            .router_for(!tools.is_empty())
            .clone()
            .with_health(health.shared);
        let summary = invocation.purpose == event_bus::RequestPurpose::Compaction
            && invocation.model_preference.is_none();
        // The first request after a completed summary boundary goes to the session that
        // boundary was prepared for or nowhere: until it is sent, its route is resolved on a copy
        // of the run's affinity, so that a refusal has pinned and recorded nothing.
        let mut first = first;
        let mut scratch = first.map(|_| {
            self.affinity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        // The main call's route and backend are worked out on a copy of the run's own entries
        // until the request is given its place, so that a request that waits (or leaves the wait)
        // changes nothing the run's later requests decide from.
        let mut pending = (call.is_some()
            && invocation.purpose == event_bus::RequestPurpose::Agent
            && !summary
            && first.is_none()
            && release.is_none())
        .then(|| resident_launch::PendingPins::new(&self.affinity, &invocation.run_id));
        let ResolvedInvocation {
            mut route,
            generation,
            mut reasoning_effort,
            chain,
            pin_on_success,
            pinned_before,
        } = if summary {
            self.resolve_summary_invocation(&router, invocation, role, messages, tools)
                .await?
        } else if let Some(scratch) = scratch.as_mut() {
            self.resolve_invocation_in(invocation, role, &router, scratch)?
        } else if let Some(pins) = pending.as_mut() {
            self.resolve_invocation_in(invocation, role, &router, pins.scratch())?
        } else {
            self.resolve_invocation_with_router(invocation, role, &router)?
        };
        let generation = benchmark.map_or(generation, |settings| settings.generation.clone());
        let mut position = chain.as_ref().map(|choice| choice.position);
        let mut chain = chain.map(|choice| choice.chain);
        // Set once an escalation review left the SDK for the profile its `sdk_fallback` names.
        let mut via_fallback = false;
        let router = &router;
        let mut cycle: Option<routing::FallbackCycle> = None;
        let mut failures = Vec::new();
        // Only a summary safe to show in an end reason; `failures` keeps the upstream text.
        let mut last_failure: Option<String> = None;
        // The first setup refusal of a member passed by, and how many were: when they are all the
        // run's failures, the run ends as that refusal.
        let mut skipped_setup: Option<RuntimeError> = None;
        let mut skipped_setup_count = 0_usize;
        let mut attempts = 0_usize;
        // Whether an earlier attempt of this call may have put something on the wire: every
        // attempt that reached `structured::send` and did not end in a refusal by the reported
        // effort capability (which is made before anything is written to the session).
        let mut may_have_sent = false;
        loop {
            let first_pass = attempts == 0;
            attempts += 1;
            if !first_pass && let Some(pins) = pending.as_mut() {
                // Only the first pass works on the copy: what a later attempt of this invocation
                // decides is written to the real affinity as it always was.
                pins.commit();
            }
            let base_model_id = route.model_id.as_str();
            let provider =
                self.providers
                    .get(&route.profile)
                    .ok_or_else(|| RuntimeError::Model {
                        reason: "resolved provider profile is unavailable".to_string(),
                    })?;
            let (backend, client) = match scratch.as_mut().filter(|_| first.is_some()) {
                Some(scratch) => {
                    let backend = Self::backend_in(
                        scratch,
                        &invocation.run_id,
                        invocation.purpose,
                        provider,
                    )?;
                    (backend, provider.client_for(backend))
                }
                None => match pending.as_mut().filter(|pins| pins.is_active()) {
                    Some(pins) => {
                        let backend = Self::backend_in(
                            pins.scratch(),
                            &invocation.run_id,
                            invocation.purpose,
                            provider,
                        )?;
                        (backend, provider.client_for(backend))
                    }
                    None => self.run_client(&invocation.run_id, invocation.purpose, provider)?,
                },
            };
            if first.is_some() && backend != Some(config::SubscriptionBackend::AgentSdk) {
                return Err(crate::model::sdk_recovery_refused(&format!(
                    "it is routed to {}/{}, which is not served by the Claude Agent SDK",
                    route.profile, route.model_id
                )));
            }
            if let Some(held) = release
                && (backend != Some(config::SubscriptionBackend::AgentSdk)
                    || route.profile != held.profile
                    || route.model_id != held.model)
            {
                return Err(RuntimeError::Model {
                    reason: crate::sdk_rejection::CONTINUATION_REFUSED.to_owned(),
                });
            }
            // An escalation review, user simulation or judging the SDK serves: whatever goes wrong
            // with it refuses the request (no other member of a chain, no prompt-only request).
            let sdk_review = backend == Some(config::SubscriptionBackend::AgentSdk)
                && matches!(
                    invocation.purpose,
                    event_bus::RequestPurpose::EscalationReview
                        | event_bus::RequestPurpose::UserSimulation
                        | event_bus::RequestPurpose::Judging
                )
                && output_schema.is_some();
            if sdk_review && !client.supports_structured_output() {
                // Known before anything is sent: only the profile the configuration names may
                // answer, with its default model and no chain.
                let named = self
                    .provider_configs
                    .get(&route.profile)
                    .and_then(|profile| profile.sdk_fallback.as_ref())
                    .and_then(|fallback| fallback.structured_output.as_ref());
                let refuse = |detail: String| RuntimeError::Model {
                    reason: format!(
                        "profile={}: the Claude Agent SDK cannot give an escalation review its answer as a structured output, and {detail}; the review is refused and nothing was sent",
                        route.profile
                    ),
                };
                let Some(target) = named else {
                    return Err(refuse(
                        "`sdk_fallback.structured_output` of the profile names no other profile"
                            .to_owned(),
                    ));
                };
                let Some(other) = self.providers.get(target) else {
                    return Err(refuse(format!(
                        "`sdk_fallback.structured_output` names {target}, which is not a provider profile of this configuration"
                    )));
                };
                route = routing::ResolvedRoute {
                    profile: target.clone(),
                    model_id: other.profile.default_model.clone(),
                    attributes: Default::default(),
                };
                reasoning_effort = None;
                chain = None;
                position = None;
                via_fallback = true;
                continue;
            }
            if via_fallback && !client.supports_structured_output() {
                return Err(RuntimeError::Model {
                    reason: format!(
                        "profile={}: the profile named by `sdk_fallback.structured_output` cannot give a structured output either; the review is refused and nothing was sent",
                        route.profile
                    ),
                });
            }
            // A member of a role chain whose client cannot serve here (its backend is not set up,
            // or it stands in for one that could not be built) is passed by before anything is
            // offered, recorded or sent to it: nothing was sent, so this is not a resend. The
            // judgement reads the client this attempt already resolved and touches no affinity.
            // Anything else a backend that is not set up refuses the run with its reason: the
            // user has to act, so this is neither a failed candidate nor a reason to move on.
            let skippable = chain.is_some()
                && invocation.review_basis.is_none()
                && invocation.purpose != event_bus::RequestPurpose::EscalationReview
                && first.is_none()
                && release.is_none();
            let local = Self::local_problem(&route.profile, backend, client);
            if !skippable && let Some(error @ RuntimeError::SetupRequired { .. }) = local.clone() {
                return Err(error);
            }
            let local = local.filter(|_| skippable);
            let service_tier = benchmark.map_or_else(
                || replay_service_tier(route.attributes.speed),
                |settings| settings.service_tier,
            );
            // The speed and Daybreak are judged before any scope resolution or send, from the
            // wire's own snapshot: a candidate the catalog rules out receives no inference HTTP.
            //
            // A verified candidate whose client cannot carry the run's model or generation
            // settings is judged next, in the same place: it receives nothing either. The output
            // limit it is judged with is the one the request is sent with.
            // The run's reasoning pin: only an Agent request of an API-key backend carries it.
            let reasoning_pin = (invocation.purpose == event_bus::RequestPurpose::Agent
                && benchmark.is_none()
                && backend != Some(config::SubscriptionBackend::AgentSdk))
            .then(|| self.pins().cell(&invocation.run_id));
            let mut refused_settings = false;
            // The SDK backend's refusal of the run's settings was the reasoning effort's alone: the
            // same settings without the effort are not refused.
            let mut effort_only_refusal = false;
            let mut judged_limit = None;
            let unavailable = if let Some(problem) = &local {
                Some(Self::local_reason(problem))
            } else if self.verify_candidates().await.contains(&route.profile) {
                let mut refusal = self
                    .attribute_refusal(provider, &route, service_tier)
                    .await?;
                if refusal.is_none()
                    && invocation.purpose == event_bus::RequestPurpose::Agent
                    && benchmark.is_none()
                {
                    let limit = self
                        .output_limit(&invocation.run_id, &route, generation.max_tokens)
                        .await;
                    judged_limit = Some(limit);
                    refusal = client.generation_refusal(&generation_probe(
                        base_model_id,
                        generation.temperature,
                        limit,
                        reasoning_effort.clone(),
                        reasoning_pin.clone(),
                    ));
                    effort_only_refusal = refusal.is_some()
                        && reasoning_effort.is_some()
                        && backend == Some(config::SubscriptionBackend::AgentSdk)
                        && client
                            .generation_refusal(&generation_probe(
                                base_model_id,
                                generation.temperature,
                                limit,
                                None,
                                reasoning_pin.clone(),
                            ))
                            .is_none();
                }
                refusal.map(|reason| {
                    refused_settings = true;
                    format!("unsupported: {reason}")
                })
            } else {
                verification::verification_failure_text(
                    self.provider_configs
                        .get(&route.profile)
                        .map(|config| &config.provider_type),
                    self.verification
                        .get()
                        .and_then(|results| results.get(&route.profile))
                        .filter(|result| result.is_err()),
                    None,
                )
            };
            if let Some(failure) = unavailable {
                if first.is_some() {
                    return Err(crate::model::sdk_recovery_refused(&format!(
                        "{}/{} is not available now ({failure})",
                        route.profile, route.model_id
                    )));
                }
                // The move to another member is a real fallback: the slot is given back
                // before anything can wait on the next one.
                reservation = None;
                let attributes = attributes_label(route.attributes);
                // Only an API-key backend keeps the reason whole when the names are long; the
                // others cut the text by position, as they always did.
                let detail: String =
                    if self
                        .provider_configs
                        .get(&route.profile)
                        .is_some_and(|profile_config| {
                            profile_config.provider_type == config::ProviderTypeConfig::Anthropic
                        })
                    {
                        let mut labels = vec![
                            ("profile", route.profile.as_str()),
                            ("model", route.model_id.as_str()),
                        ];
                        if let Some(label) = &attributes {
                            labels.push(("attributes", label.as_str()));
                        }
                        reason_display::bounded_detail(
                            &labels,
                            &failure,
                            &provider.auth.api_key,
                            500,
                        )
                    } else {
                        let detail = format!(
                            "profile={} model={}{}: {failure}",
                            route.profile,
                            route.model_id,
                            attributes
                                .map_or_else(String::new, |label| format!(" attributes={label}"))
                        );
                        scrub_secret(&detail, &provider.auth.api_key)
                            .chars()
                            .take(500)
                            .collect()
                    };
                // The request is the held target's one request: whatever makes that member
                // unavailable ends the run here, before any other member is looked at.
                if release.is_some() {
                    if let Some(bus) = bus.or(self.event_bus.as_deref()) {
                        bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
                            source: "runtime::compose".into(),
                            severity: event_bus::DiagnosticSeverity::Error,
                            code: event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE.into(),
                            detail: detail.clone(),
                            run_id: Some(invocation.run_id.clone()),
                            thread_id: None,
                            call_id: None,
                        }));
                    }
                    return Err(RuntimeError::Model {
                        reason: format!(
                            "{} ({detail})",
                            crate::sdk_rejection::CONTINUATION_REFUSED
                        ),
                    });
                }
                // Shown with the fallback and in the log: why the member cannot serve here (any
                // purpose), or the member's own refusal of the run's settings (an agent request
                // only).
                let shown = (local.is_some()
                    || (refused_settings
                        && invocation.purpose == event_bus::RequestPurpose::Agent))
                    .then(|| {
                        scrub_secret(&failure, &provider.auth.api_key)
                            .chars()
                            .take(500)
                            .collect::<String>()
                    });
                if let Some(shown) = &shown {
                    if local.is_some() {
                        tracing::warn!(run_id = %invocation.run_id, profile = %route.profile,
                            model = %route.model_id, reason = %shown,
                            "role-chain member cannot serve here and was passed by before sending");
                    } else {
                        tracing::warn!(run_id = %invocation.run_id, profile = %route.profile,
                            model = %route.model_id, reason = %shown,
                            "role-chain member refused the request's settings before sending");
                    }
                }
                let next = match (chain.as_ref(), position) {
                    (Some(chain), Some(failed)) => {
                        let step = FallbackAttempt {
                            failed,
                            from: &route,
                            failure: routing::FailureKind::Other,
                            transient: false,
                            retry_after: None,
                            detail: shown,
                        };
                        self.advance_fallback(router, chain, &mut cycle, step, invocation, bus)
                            .await
                    }
                    _ => None,
                };
                if let Some(bus) = bus.or(self.event_bus.as_deref()) {
                    bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
                        source: "runtime::compose".into(),
                        severity: if next.is_some() {
                            event_bus::DiagnosticSeverity::Warning
                        } else {
                            event_bus::DiagnosticSeverity::Error
                        },
                        code: event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE.into(),
                        detail: detail.clone(),
                        run_id: Some(invocation.run_id.clone()),
                        thread_id: None,
                        call_id: None,
                    }));
                }
                last_failure = Some(format!(
                    "profile={} model={}: provider unavailable",
                    route.profile, route.model_id
                ));
                failures.push(detail);
                if let Some(error @ RuntimeError::SetupRequired { .. }) = local {
                    skipped_setup.get_or_insert(error);
                    skipped_setup_count += 1;
                }
                let (Some(chain), Some(next)) = (chain.as_ref(), next) else {
                    // Every member was passed by because it is not set up: the user has to act,
                    // so the run ends as the first one's setup refusal. Mixed reasons are listed.
                    if let Some(error) = skipped_setup
                        && skipped_setup_count == failures.len()
                    {
                        return Err(error);
                    }
                    if effort_only_refusal
                        && !may_have_sent
                        && first.is_none()
                        && release.is_none()
                        && let Some(call) = call
                    {
                        call.note_unsent_refusal();
                    }
                    return Err(RuntimeError::Model {
                        reason: failures.join("; fell back to "),
                    });
                };
                let member = chain.member(next);
                route = member.target.clone();
                reasoning_effort = member.reasoning_effort.clone();
                position = Some(next);
                continue;
            }
            let model_allows_tools = match self
                .router
                .catalog()
                .capability_support(base_model_id, Capability::ToolCalling)
            {
                CapabilitySupport::Unsupported => false,
                CapabilitySupport::Supported | CapabilitySupport::Unknown => true,
            };
            let edit_tool = crate::edit_tools::selection(
                true,
                Some(provider.profile.edit_tool_for(&route.model_id)),
            )
            .expect("resolved provider has an edit interface");
            let mut tools = if model_allows_tools && client.capabilities().tool_use {
                crate::edit_tools::narrow(tools, edit_tool)
            } else {
                Vec::new()
            };
            if benchmark.is_some() && tools.is_empty() {
                return Err(crate::benchmark::unsupported(
                    "candidate cannot preserve tool calling",
                ));
            }
            if let Some(resummarize) = self.switch_requirement(
                invocation,
                role,
                &route,
                pinned_before.as_ref(),
                messages,
                chain.is_some(),
            ) {
                if first.is_some() {
                    return Err(crate::model::sdk_recovery_refused(
                        "the request would switch the editing tool or the model's context",
                    ));
                }
                // Before the switch pin, so that the explicit pin below wins.
                if let Some(pins) = pending.as_mut() {
                    pins.commit();
                }
                if let (Some(chain), Some(position)) = (chain.as_ref(), position) {
                    routing::pin(
                        &mut self
                            .affinity
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                        &invocation.run_id,
                        chain,
                        position,
                    );
                }
                return Err(RuntimeError::ModelSwitch {
                    selected: format!("{}/{}", route.profile, route.model_id),
                    resummarize,
                    member: chain.as_ref().map(|_| Box::new(route.member_key())),
                    last_failure: last_failure.clone(),
                });
            }
            // A request that needs a new or resumed session takes its place in the resident table
            // here, before anything is offered, recorded or sent, and waits for it when the table
            // is full. Only the first pass of the main call; every other attempt, fallback and
            // staging takes its place by a single try, except a restart summary, which waits
            // for its place before it is prepared (`wait_for_restart_place`).
            let mut launch = None;
            if first_pass && let (Some(pins), Some(call)) = (pending.as_mut(), call) {
                let raw = self.unwrapped_client(&route.profile, backend, client);
                match raw
                    .resident_launch_host()
                    .filter(|_| backend == Some(config::SubscriptionBackend::AgentSdk))
                {
                    Some(host) => {
                        launch = resident_launch::admit(
                            host,
                            &invocation.run_id,
                            call,
                            pins,
                            &mut reservation,
                            bus.or(self.event_bus.as_deref()),
                            false,
                        )
                        .await?;
                    }
                    None => pins.commit(),
                }
            }
            let accepts_images = self
                .accepts_images(messages, &route.profile, base_model_id)
                .await;
            // The structure of what the run holds is checked before any projection: a tool
            // call's input is text once it is projected and would escape the check.
            crate::tool_input_secret::check_messages(
                messages.iter().enumerate(),
                crate::tool_input_secret::Boundary::Request,
            )?;
            let projected = video::shape(
                &video::RequestFacts {
                    protocol: provider.profile.api_protocol,
                    wire_model: base_model_id,
                    purpose: invocation.purpose,
                    benchmark: benchmark.is_some(),
                    history: invocation.video_history,
                },
                &mut tools,
                messages,
            )?;
            let messages = projected.as_deref().unwrap_or(messages);
            let mut request = ChatRequest {
                // Offered to the first attempt of the invocation only, and only to the SDK backend.
                sdk_boundary: (invocation.purpose == event_bus::RequestPurpose::Agent)
                    .then_some(invocation.sdk_boundary.as_ref())
                    .flatten()
                    .and_then(|boundary| {
                        boundary.offer(
                            &invocation.run_id,
                            &crate::cache_boot::member_identity(&route.member_key()),
                            backend == Some(config::SubscriptionBackend::AgentSdk),
                        )
                    }),
                tool_choice: None,
                responses_replay: Some(replay_metadata(&route)),
                output_schema: output_schema.cloned(),
                model: base_model_id.to_owned(),
                messages: images::for_model(messages, &tools, accepts_images),
                tools,
                temperature: generation.temperature,
                max_tokens: if benchmark.is_some() {
                    generation.max_tokens.map(u64::from)
                } else if let Some(limit) = judged_limit {
                    limit
                } else {
                    self.output_limit(&invocation.run_id, &route, generation.max_tokens)
                        .await
                },
                reasoning_effort: reasoning_effort.clone(),
                service_tier,
                access_program: access_program(route.attributes.daybreak),
                observation: Some(ObservationContext {
                    attempts: invocation.attempts.clone(),
                    turn: invocation.turn.clone(),
                    run_id: invocation.run_id.clone(),
                    purpose: invocation.purpose,
                    cache_observation: (invocation.purpose == event_bus::RequestPurpose::Agent)
                        .then_some(invocation.cache_observation.as_ref())
                        .flatten()
                        .map(|handle| {
                            handle
                                .for_member(crate::cache_boot::member_identity(&route.member_key()))
                        }),
                    reasoning_pin: reasoning_pin.clone(),
                }),
            };
            if let Some(prepared) = first {
                let differences =
                    prepared.differences(&crate::SdkFirstRequest::of(&route, edit_tool, &request));
                if !differences.is_empty() {
                    return Err(crate::model::sdk_recovery_refused(&format!(
                        "the request now differs from the prepared one ({})",
                        differences.join(", ")
                    )));
                }
            }
            let scope = client
                .resolve_responses_scope(&provider.auth, &request)
                .await
                .map_err(provider_error)?;
            if let Some(replay) = replay
                && replay.scope() != scope.as_ref()
            {
                if first.is_some() {
                    return Err(crate::model::sdk_recovery_refused(
                        "its responses scope changed",
                    ));
                }
                return Err(RuntimeError::ResponsesScopeChanged {
                    actual: scope.map(Box::new),
                    selected: format!("{}/{}", route.profile, route.model_id),
                });
            }
            request.responses_replay.as_mut().unwrap().expected_scope = scope;
            if invocation.purpose == event_bus::RequestPurpose::Agent {
                self.model_switch_prepared(
                    invocation,
                    role,
                    &format!("{}/{}", route.profile, route.model_id),
                );
            }
            if invocation.purpose == event_bus::RequestPurpose::Agent
                && let Some(btw) = &invocation.btw
            {
                // The snapshot keeps this window to size side questions, so models.dev
                // must be readable before resolving it. Only the local cache is read here:
                // an ordinary turn must not wait on a models.dev fetch for a side question
                // that may never be asked.
                self.load_cached_metadata_catalog().await;
                btw.publish_routed(
                    &request,
                    Arc::clone(client),
                    provider.auth.clone(),
                    self.context_window(&route),
                    crate::idle_compaction::IdleOrigin {
                        profile: route.profile.clone(),
                        model_id: route.model_id.clone(),
                        attributes: route.attributes,
                        connection: Some(crate::idle_compaction::IdleConnection::of(provider)),
                        resident_sdk: backend == Some(config::SubscriptionBackend::AgentSdk),
                    },
                );
            }
            let wrapped = self.capacity_clients.get(&(route.profile.clone(), backend));
            let claimed = reservation
                .take()
                .and_then(|reservation| reservation.claim(&self.capacity, &route.profile));
            // A request that was given its place sends through a client that hands it to the
            // session its launch starts, and takes its request slot now (the resident place
            // first, then the request slot).
            let (placed, held) = match launch {
                Some(launch) => {
                    let raw = wrapped
                        .map_or_else(|| Arc::clone(client), |wrapped| Arc::clone(wrapped.inner()));
                    let placed: Arc<dyn providers::ProviderClient> =
                        Arc::new(resident_launch::PlacedClient::new(raw, launch));
                    if wrapped.is_some() {
                        let slot = match claimed {
                            Some(slot) => slot,
                            None => {
                                self.capacity
                                    .acquire(
                                        &route.profile,
                                        bus.or(self.event_bus.as_deref()).map(|bus| {
                                            provider_capacity::WaitReport {
                                                run_id: &invocation.run_id,
                                                bus,
                                            }
                                        }),
                                    )
                                    .await
                            }
                        };
                        (None, Some((placed, slot)))
                    } else {
                        (Some(placed), None)
                    }
                }
                None => (
                    None,
                    claimed
                        .zip(wrapped)
                        .map(|(slot, wrapped)| (Arc::clone(wrapped.inner()), slot)),
                ),
            };
            if invocation.purpose == event_bus::RequestPurpose::Agent
                && backend != Some(config::SubscriptionBackend::AgentSdk)
            {
                self.close_sdk_boundary(invocation, &route, bus).await?;
            }
            if let Some(call) = call {
                call.send.mark_sent();
            }
            let was_first = first.is_some();
            let result = structured::send(
                provider,
                placed.as_ref().unwrap_or(client),
                &mut request,
                bus,
                held,
            )
            .await;
            // Whatever the send ended in, the attempts that follow are the existing ones: the
            // provider decides from its own record whether the request was sent (see #1497).
            first = None;
            if invocation.purpose == event_bus::RequestPurpose::Agent {
                let affinity_key =
                    if provider.profile.api_protocol == model::ApiProtocol::OpenAiCodexResponses {
                        providers::provider::codex::run_cache_affinity(&invocation.run_id)
                    } else {
                        invocation.run_id.clone()
                    };
                self.checkpoint_inputs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(
                        invocation.run_id.clone(),
                        crate::quiesce::ProviderInput {
                            profile: route.profile.clone(),
                            protocol: provider.profile.api_protocol,
                            edit_tool: provider.profile.edit_tool_for(&route.model_id),
                            affinity_key,
                            replay: request.responses_replay.clone(),
                            request: ChatRequest {
                                sdk_boundary: None,
                                ..request.clone()
                            },
                        },
                    );
            }
            let error = match result {
                Ok(response) => {
                    // Which backend answered travels with the response to the run's loop, which
                    // alone decides what it means for the run's history. Only an ordinary agent
                    // answer counts; a side request or a failed attempt never gets here.
                    if invocation.purpose == event_bus::RequestPurpose::Agent {
                        self.set_sdk_answer(
                            &invocation.run_id,
                            (backend == Some(config::SubscriptionBackend::AgentSdk))
                                .then_some(route.profile.as_str()),
                        );
                    }
                    if let (true, Some(chain), Some(position)) =
                        (pin_on_success, chain.as_ref(), position)
                    {
                        routing::pin(
                            &mut self
                                .affinity
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner),
                            &invocation.run_id,
                            chain,
                            position,
                        );
                    }
                    return Ok(response);
                }
                Err(error) => error,
            };
            if matches!(error, providers::ProviderError::CapabilityRefused { .. }) {
                // Not retried and not fallen back from, so this is the call's final refusal: the
                // effort was refused by the launched session's own report before anything was
                // written to it.
                if !may_have_sent
                    && !was_first
                    && release.is_none()
                    && let Some(call) = call
                {
                    call.note_unsent_refusal();
                }
            } else {
                may_have_sent = true;
            }
            let detail = error.to_string();
            let scrub = |text: &str| {
                if provider.auth.api_key.is_empty() {
                    text.to_owned()
                } else {
                    text.replace(&provider.auth.api_key, "***")
                }
            };
            let provider_error: String = scrub(&detail).chars().take(500).collect();
            let profile_name = scrub(&route.profile);
            let model_id = scrub(&request.model);
            tracing::warn!(profile = %profile_name, model = %model_id, error = %provider_error, "provider request failed");
            failures.push(format!(
                "profile={profile_name} model={model_id}: {provider_error}"
            ));
            last_failure = Some(format!(
                "profile={profile_name} model={model_id}: {}",
                fallback::safe_summary(&error)
            ));
            if let providers::ProviderError::ResponsesScopeChanged { actual } = error {
                return Err(RuntimeError::ResponsesScopeChanged {
                    actual: Some(actual),
                    selected: format!("{}/{}", route.profile, route.model_id),
                });
            }
            // A refused Daybreak is separated from a general 403 before the chain is looked at,
            // so an explicit selection stops that member too.
            let failure = if routing::is_access_program_denial(
                &error,
                &route,
                provider.profile.provider_type,
            ) {
                self.record_member_stop(&route, &invocation.run_id, bus);
                routing::FailureKind::Auth
            } else {
                let failure =
                    routing::FailureKind::classify(&error, provider.profile.provider_type);
                self.record_cooldown(
                    &route,
                    failure,
                    routing::retry_after(&error),
                    &invocation.run_id,
                    bus,
                );
                failure
            };
            let exhausted = || RuntimeError::Model {
                reason: failures.join("; fell back to "),
            };
            let (Some(chain), Some(failed)) = (chain.as_ref(), position) else {
                return Err(exhausted());
            };
            if sdk_review {
                return Err(exhausted());
            }
            if !fallback::eligible(&error) {
                return Err(exhausted());
            }
            let step = FallbackAttempt {
                failed,
                from: &route,
                failure,
                transient: routing::is_transient(&error),
                retry_after: routing::retry_after(&error),
                detail: None,
            };
            let Some(next) = self
                .advance_fallback(router, chain, &mut cycle, step, invocation, bus)
                .await
            else {
                return Err(exhausted());
            };
            let member = chain.member(next);
            route = member.target.clone();
            reasoning_effort = member.reasoning_effort.clone();
            position = Some(next);
        }
    }

    /// Records `step` in this request's one-pass fallback and returns the next member,
    /// or `None` once the pool is exhausted.
    async fn advance_fallback(
        &self,
        router: &routing::Router,
        chain: &routing::Chain,
        cycle: &mut Option<routing::FallbackCycle>,
        step: FallbackAttempt<'_>,
        invocation: &AgentInvocationContext,
        bus: Option<&EventBus>,
    ) -> Option<usize> {
        let cycle = cycle.get_or_insert_with(|| routing::FallbackCycle::new(chain, step.failed));
        cycle.record_failure(step.failed, step.transient, step.retry_after);
        let next = loop {
            match cycle.next(router, chain, self.max_retry_after_wait) {
                routing::FallbackStep::Try(next) => break next,
                routing::FallbackStep::Wait(wait) => {
                    tracing::info!(run_id = %invocation.run_id, wait = ?wait,
                        "waiting for Retry-After before retrying the route pool");
                    tokio::time::sleep(wait).await;
                }
                routing::FallbackStep::Exhausted => return None,
            }
        };
        self.emit_fallback_triggered(
            step.from,
            chain.member(next),
            step.failure,
            step.detail,
            invocation,
            bus,
        );
        Some(next)
    }

    /// Shows that the run moves from `from` to `member`: the log line and the event.
    fn emit_fallback_triggered(
        &self,
        from: &routing::ResolvedRoute,
        member: &routing::ChainMember,
        failure: routing::FailureKind,
        detail: Option<String>,
        invocation: &AgentInvocationContext,
        bus: Option<&EventBus>,
    ) {
        tracing::warn!(run_id = %invocation.run_id, from_provider = %from.profile,
        from_model = %from.model_id, to_provider = %member.target.profile,
        to_model = %member.target.model_id, "provider fallback triggered");
        if let Some(bus) = bus.or(self.event_bus.as_deref()) {
            bus.emit(event_bus::Event::new(
                event_bus::ProviderEvent::FallbackTriggered {
                    from_provider: from.profile.clone(),
                    from_model: Some(from.model_id.clone()),
                    from_attributes: attributes_label(from.attributes),
                    to_provider: member.target.profile.clone(),
                    to_model: member.target.model_id.clone(),
                    to_attributes: attributes_label(member.target.attributes),
                    logical_model: member.route.clone(),
                    session_id: invocation.run_id.clone(),
                    failure: failure.into(),
                    request_id: None,
                    detail,
                },
            ));
        }
    }
}

struct FallbackAttempt<'a> {
    failed: usize,
    from: &'a routing::ResolvedRoute,
    failure: routing::FailureKind,
    transient: bool,
    retry_after: Option<std::time::Duration>,
    /// What a member's refusal of the run's settings shows next to the switch.
    detail: Option<String>,
}

/// `text` without the profile's API key.
fn scrub_secret(text: &str, api_key: &str) -> String {
    if api_key.is_empty() {
        text.to_owned()
    } else {
        text.replace(api_key, "***")
    }
}

/// The four values a client judges a request's model and generation settings by; everything else
/// of the request is empty, as the judgement reads nothing else.
fn generation_probe(
    model: &str,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    reasoning_effort: Option<String>,
    reasoning_pin: Option<providers::reasoning_pin::ReasoningPinCell>,
) -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        output_schema: None,
        model: model.to_owned(),
        messages: Vec::new(),
        tools: Vec::new(),
        temperature,
        max_tokens,
        reasoning_effort,
        service_tier: None,
        access_program: None,
        observation: reasoning_pin.map(|reasoning_pin| ObservationContext {
            reasoning_pin: Some(reasoning_pin),
            ..Default::default()
        }),
    }
}

#[async_trait]
impl AgentModel for RoutedModel {
    fn prompt_config(&self) -> Option<&config::Config> {
        self.prompt_config.as_ref()
    }

    fn summary_stages(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Vec<crate::SummaryStage> {
        use crate::SummaryStage::{Compactor, Role as RoleMember, Whole};
        let compactor = &self.agents.roles.compactor;
        if compactor.models.is_empty() || invocation.model_preference.is_some() {
            return vec![Whole];
        }
        let category = invocation.category.as_deref();
        let router = self.existing_run_router(&invocation.run_id, false);
        let Ok(binding) =
            self.binding_for_invocation(role, category, invocation.review_basis.as_ref())
        else {
            return vec![Whole];
        };
        let key = chain_key(role, category);
        let Ok(chain) = router.chain(key.clone(), &binding.models) else {
            return vec![Whole];
        };
        if self.ensure_chat_chain(&chain).is_err() {
            return vec![Whole];
        }
        // Only the order is decided here: whether a candidate can be used is judged when its turn
        // comes, with the cooldowns of that moment. The order is the chain's own, from the pin;
        // the run's own model, and every other member that resolves to the same one, are then
        // taken out of the rest.
        let pin = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pinned(&invocation.run_id, &key)
            .cloned();
        let located = pin.and_then(|pin| {
            let pinned = pin.member_key();
            chain
                .members()
                .get(pin.position)
                .filter(|member| member.target.member_key() == pinned)
                .map(|_| pin.position)
                .or_else(|| chain.position_of(&pinned))
        });
        let (current, order): (Option<usize>, Vec<usize>) = match located {
            Some(position) => (Some(position), chain.scan_order(position)),
            None => {
                let members = chain.members();
                let first = (0..members.len())
                    .find(|position| router.is_member_available(&members[*position].target))
                    .or_else(|| (!members.is_empty()).then_some(0));
                (
                    first,
                    (0..members.len())
                        .filter(|position| Some(*position) != first)
                        .collect(),
                )
            }
        };
        let current_key = current.map(|position| chain.member(position).target.member_key());
        let mut stages: Vec<_> = current.map(RoleMember).into_iter().collect();
        match router.chain("compactor".to_owned(), &compactor.models) {
            Ok(chain) if self.ensure_chat_chain(&chain).is_ok() => {
                stages.extend((0..chain.members().len()).map(Compactor));
            }
            // Asked anyway, so that the refusal is reported with the other failures.
            _ => stages.push(Compactor(0)),
        }
        stages.extend(
            order
                .into_iter()
                .filter(|position| Some(chain.member(*position).target.member_key()) != current_key)
                .map(RoleMember),
        );
        if stages.is_empty() {
            return vec![Whole];
        }
        stages
    }

    async fn select_initial_provider(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        requires_tools: bool,
    ) -> Result<Option<InitialProviderSelection>, RuntimeError> {
        self.initial_provider_selection(invocation, role, requires_tools)
            .await
    }

    fn initial_quota_hold(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Option<crate::QuotaHold> {
        RoutedModel::initial_quota_hold(self, invocation, role)
    }

    fn initial_quota_refusal(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Option<RuntimeError> {
        RoutedModel::initial_quota_refusal(self, invocation, role)
    }

    fn initial_pin_refusal(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Option<RuntimeError> {
        RoutedModel::initial_pin_refusal(self, invocation, role)
    }

    async fn complete_streaming_with_replay_reserved(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &EventBus,
        replay: &crate::ResponsesReplayState,
        reservation: Option<ProviderReservation>,
        first: Option<&crate::SdkFirstRequest>,
        call: &crate::MainCall,
    ) -> Result<ChatResponse, RuntimeError> {
        self.complete_request_reserved(
            invocation,
            role,
            messages,
            tools,
            Some(bus),
            None,
            None,
            Some(replay),
            reservation,
            first,
            Some(call),
        )
        .await
    }

    fn waiting_for_provider_slot(&self, run_id: &str) -> bool {
        self.capacity.is_held_back(run_id)
    }

    fn initial_prompt_selection(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        requires_tools: bool,
    ) -> Result<Option<crate::InitialPromptSelection>, RuntimeError> {
        let router = self.existing_run_router(&invocation.run_id, requires_tools);
        let mut affinity = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let resolved = self.resolve_invocation_in(invocation, role, &router, &mut affinity)?;
        let binding = self.binding_for_invocation(
            role,
            invocation.category.as_deref(),
            invocation.review_basis.as_ref(),
        )?;
        let all = self.router.chain(
            chain_key(role, invocation.category.as_deref()),
            &binding.models,
        );
        // An explicit model can start without a route for the role default.
        let members = match all {
            Ok(chain) => chain.members().to_vec(),
            Err(_)
                if invocation.model_preference.is_some()
                    && binding.models.iter().all(|entry| entry.preset.is_none()) =>
            {
                Vec::new()
            }
            Err(error) => {
                return Err(route_resolution_error(
                    error,
                    role,
                    invocation.category.as_deref(),
                    &binding.models,
                ));
            }
        };
        Ok(Some(crate::InitialPromptSelection {
            target: resolved.route,
            member: resolved
                .chain
                .map(|choice| choice.chain.member(choice.position).clone()),
            members,
            binding,
        }))
    }

    fn validate_checkpoint_compatibility(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        pins: &[crate::RoutePinRecord],
        input: Option<&crate::quiesce::ProviderInput>,
    ) -> Result<(), RuntimeError> {
        self.validate_recovery_checkpoint(invocation, role, pins, input)
    }
    fn adopt_recovery_checkpoint(
        &self,
        run_id: &str,
        pins: &[crate::RoutePinRecord],
        input: Option<&crate::quiesce::ProviderInput>,
    ) {
        self.restore_route_pins(run_id, pins);
        if let Some(input) = input {
            self.recovery_output_limits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    run_id.to_owned(),
                    checkpoint::RecoveryOutputLimit {
                        profile: input.profile.clone(),
                        model: input.request.model.clone(),
                        limit: output_limits::checkpoint_limit(
                            input.protocol,
                            input.request.max_tokens,
                        ),
                    },
                );
        }
    }
    fn restore_checkpoint_provider_state(
        &self,
        run_id: &str,
        role: Role,
        category: Option<&str>,
        input: &crate::quiesce::ProviderInput,
    ) {
        self.edit_tools_by_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                (run_id.to_owned(), chain_key(role, category)),
                input.edit_tool,
            );
    }
    fn checkpoint_provider_input(&self, run_id: &str) -> Option<crate::quiesce::ProviderInput> {
        self.checkpoint_inputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(run_id)
    }
    fn image_generation_enabled(&self) -> bool {
        !self.agents.image_generator_chain().is_empty()
    }

    async fn generate_image(
        &self,
        invocation: &AgentInvocationContext,
        request: providers::ImageGenerationRequest,
    ) -> Result<crate::image_generation::GeneratedImage, String> {
        self.generate_image_request(invocation, request).await
    }

    fn edit_tools_by_run(&self) -> BTreeMap<(String, String), config::EditToolConfig> {
        self.edit_tools_by_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn restore_edit_tools(&self, history: &BTreeMap<(String, String), config::EditToolConfig>) {
        self.edit_tools_by_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(history.clone());
    }

    fn model_switch_prepared(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        selected: &str,
    ) {
        self.recovery_output_limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&invocation.run_id);
        if let Some(edit_tool) = selected
            .split_once('/')
            .and_then(|(profile, model)| self.route_edit_tool(profile, model))
        {
            self.edit_tools_by_run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    (
                        invocation.run_id.clone(),
                        chain_key(role, invocation.category.as_deref()),
                    ),
                    edit_tool,
                );
        }
    }

    fn narrows_edit_tools(&self) -> bool {
        true
    }

    fn edit_tool_for_run(
        &self,
        run_id: &str,
        role: Role,
        category: Option<&str>,
    ) -> Option<config::EditToolConfig> {
        let selected = self.selected_model_for_run(run_id, role, category);
        let (profile, model) = selected.split_once('/')?;
        self.route_edit_tool(profile, model)
    }

    fn web_search_provider(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
        usage_sink: Arc<dyn Fn(providers::Usage) + Send + Sync>,
    ) -> Result<Option<Arc<dyn tools::search::SearchProvider>>, RuntimeError> {
        hosted_search::resolve(self, invocation, role, tools, usage_sink)
    }

    async fn benchmark_settings(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
    ) -> Result<crate::benchmark::BenchmarkModelSettings, RuntimeError> {
        let ResolvedInvocation {
            route,
            mut generation,
            reasoning_effort,
            ..
        } = self.resolve_invocation(invocation, role, tools)?;
        let speed = route.attributes.speed;
        let protocol = self.providers[&route.profile].profile.api_protocol;
        let max_tokens = self
            .output_limit(&invocation.run_id, &route, generation.max_tokens)
            .await;
        generation.max_tokens = max_tokens.map(u32::try_from).transpose().map_err(|_| {
            crate::benchmark::unsupported("effective max_tokens exceeds benchmark generation range")
        })?;
        Ok(crate::benchmark::BenchmarkModelSettings {
            protocol,
            preference: crate::ModelPreference {
                profile: route.profile,
                model: Some(route.model_id.clone()),
                speed: route.attributes.speed,
                daybreak: route.attributes.daybreak,
                reasoning_effort,
            },
            generation,
            service_tier: replay_service_tier(speed),
        })
    }

    fn freeze_for_benchmark(
        self: Arc<Self>,
        settings: crate::benchmark::BenchmarkModelSettings,
    ) -> Result<Arc<dyn AgentModel>, RuntimeError> {
        benchmark::freeze(self, settings)
    }
    fn requires_admission(&self) -> bool {
        true
    }

    fn pin_new_run_backends(&self, run_id: &str) {
        RoutedModel::pin_new_run_backends(self, run_id);
    }

    fn new_run_setup_problem(&self, profile: &str) -> Option<String> {
        RoutedModel::new_run_setup_problem(self, profile)
    }

    async fn admit(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Result<(), RuntimeError> {
        self.pin_output_limits(&invocation.run_id);
        // A run that holds an unfinished SDK summary boundary completes it only where it stands:
        // it is judged without choosing, pinning or moving anything.
        match providers::provider::claude_agent_sdk::stopped_boundary(&invocation.run_id) {
            Ok(None) => self.admit_candidates(invocation, role).await?,
            Ok(Some(held)) => {
                self.admit_stopped(invocation, role, Some(&held.checkpoint))
                    .await?;
            }
            Err(_) => self.admit_stopped(invocation, role, None).await?,
        }
        // Loads the pinned generation now, so a refresh landing after admission cannot
        // change what this run's first request resolves.
        self.pinned_catalog(&invocation.run_id).await;
        Ok(())
    }

    fn publish_model_catalog(&self, catalog: Arc<catalog::ModelCatalog>) {
        self.output_limit_state().publish(catalog);
    }

    fn output_limit_catalogs(&self) -> Option<OutputLimitCatalogs> {
        Some(self.output_limit_state())
    }

    fn restore_output_limit_catalogs(&self, shared: &OutputLimitCatalogs) {
        self.adopt_output_limit_state(shared);
    }

    fn reasoning_pins(&self) -> Option<ReasoningPins> {
        Some(self.pins())
    }

    fn adopt_reasoning_pins(&self, shared: &ReasoningPins) {
        *self
            .pins
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = shared.clone();
    }

    async fn sdk_summary_destination(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
    ) -> Result<bool, RuntimeError> {
        let ResolvedInvocation { route, .. } = self.resolve_invocation(invocation, role, tools)?;
        let Some(provider) = self.providers.get(&route.profile) else {
            return Ok(false);
        };
        let (backend, client) =
            self.run_client(&invocation.run_id, invocation.purpose, provider)?;
        Ok(backend == Some(config::SubscriptionBackend::AgentSdk)
            && client.summary_boundary_host().is_some())
    }

    async fn prepare_sdk_boundary(
        &self,
        request: crate::SdkBoundaryRequest<'_>,
    ) -> Result<Option<crate::PreparedSdkBoundary>, crate::SdkBoundaryRefusal> {
        let refusal = |error: RuntimeError| crate::SdkBoundaryRefusal(error.to_string());
        let Some((host, chat, first, _)) =
            self.sdk_next_request(&request).await.map_err(refusal)?
        else {
            return Ok(None);
        };
        let stage = if request.open_batch {
            host.stage_summary_boundary_over_open_batch(&chat, request.before, request.boundary)
                .await
        } else {
            host.stage_summary_boundary(&chat, request.before, request.boundary)
                .await
        };
        stage
            .map(|candidate| Some(crate::PreparedSdkBoundary::new(candidate, Some(first))))
            .map_err(|error| crate::SdkBoundaryRefusal(error.to_string()))
    }

    async fn wait_for_restart_place(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
        call: &crate::MainCall,
    ) -> Result<Option<crate::RestartPlace>, RuntimeError> {
        // The route and the backend are worked out on a copy of the run's own entries and the
        // copy is dropped: nothing is pinned for a run that waits (or leaves the wait). Parked
        // first, so that a failure here writes nothing either.
        let mut pins = resident_launch::PendingPins::new(&self.affinity, &invocation.run_id);
        pins.park();
        let (backend, raw) = {
            let router = self.existing_run_router(&invocation.run_id, !tools.is_empty());
            let resolved = self.resolve_invocation_in(invocation, role, &router, pins.scratch())?;
            let Some(provider) = self.providers.get(&resolved.route.profile) else {
                return Ok(None);
            };
            let backend = Self::backend_in(
                pins.scratch(),
                &invocation.run_id,
                event_bus::RequestPurpose::Agent,
                provider,
            )?;
            let raw = self.unwrapped_client(
                &resolved.route.profile,
                backend,
                provider.client_for(backend),
            );
            (backend, raw)
        };
        pins.discard();
        let Some(host) = raw
            .resident_launch_host()
            .filter(|_| backend == Some(config::SubscriptionBackend::AgentSdk))
        else {
            return Ok(None);
        };
        let launch = resident_launch::admit(
            host,
            &invocation.run_id,
            call,
            &mut pins,
            &mut None,
            self.event_bus.as_deref(),
            true,
        )
        .await?;
        Ok(launch.map(crate::RestartPlace))
    }

    async fn prepare_sdk_boundary_placed(
        &self,
        request: crate::SdkBoundaryRequest<'_>,
        place: crate::RestartPlace,
    ) -> Result<Option<crate::PreparedSdkBoundary>, crate::SdkBoundaryRefusal> {
        let refusal = |error: RuntimeError| crate::SdkBoundaryRefusal(error.to_string());
        let Some((_, chat, first, raw)) = self.sdk_next_request(&request).await.map_err(refusal)?
        else {
            return Ok(None);
        };
        let Some(host) = raw.resident_launch_host() else {
            // The route changed while the request waited (a reload): the place goes back and the
            // boundary is staged as it always was.
            drop(place);
            return self.prepare_sdk_boundary(request).await;
        };
        host.stage_summary_placed(&chat, request.before, request.boundary, place.0)
            .await
            .map(|candidate| Some(crate::PreparedSdkBoundary::new(candidate, Some(first))))
            .map_err(|error| crate::SdkBoundaryRefusal(error.to_string()))
    }

    async fn sdk_recovery_request(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        replay: &crate::ResponsesReplayState,
    ) -> Result<Option<crate::SdkFirstRequest>, RuntimeError> {
        let (resolved, mut scratch) = self.resolve_recovery(invocation, role, !tools.is_empty())?;
        let Some(provider) = self.providers.get(&resolved.route.profile) else {
            return Ok(None);
        };
        let backend = Self::backend_in(
            &mut scratch,
            &invocation.run_id,
            event_bus::RequestPurpose::Agent,
            provider,
        )?;
        let client = provider.client_for(backend);
        if backend != Some(config::SubscriptionBackend::AgentSdk)
            || client.summary_boundary_host().is_none()
        {
            return Ok(None);
        }
        let route = &resolved.route;
        if let Err(problem) = client.setup_readiness() {
            return Err(RuntimeError::SetupRequired {
                profile: route.profile.clone(),
                reason: problem.reason,
            });
        }
        self.verify_candidates().await;
        if let Some(failure) = self.route_failure(route) {
            return Err(self.route_failure_error(&route.profile, failure, invocation));
        }
        if let Some(reason) = self
            .attribute_refusal(provider, route, replay_service_tier(route.attributes.speed))
            .await?
        {
            return Err(model_error(format!(
                "profile={} model={}: unsupported: {reason}",
                route.profile, route.model_id
            )));
        }
        if self
            .switch_requirement(
                invocation,
                role,
                route,
                resolved.pinned_before.as_ref(),
                messages,
                resolved.chain.is_some(),
            )
            .is_some()
        {
            return Err(model_error(
                "the request would switch the editing tool or the model's context, which is not the stopped session's",
            ));
        }
        let (chat, first) = self
            .sdk_chat(invocation, &resolved, provider, client, tools, messages)
            .await?;
        let scope = client
            .resolve_responses_scope(&provider.auth, &chat)
            .await
            .map_err(provider_error)?;
        if replay.scope() != scope.as_ref() {
            return Err(model_error(
                "the request's responses scope is not the one the run's history was made for",
            ));
        }
        Ok(Some(first))
    }

    async fn restart_summary_finding(
        &self,
        request: crate::SdkBoundaryRequest<'_>,
    ) -> Result<Option<providers::sdk_boundary::Finding>, crate::SdkBoundaryRefusal> {
        let refusal = |error: RuntimeError| crate::SdkBoundaryRefusal(error.to_string());
        let Some((host, chat, ..)) = self.sdk_next_request(&request).await.map_err(refusal)? else {
            return Ok(None);
        };
        host.restart_summary_finding(&chat, request.before, request.boundary)
            .await
            .map_err(|error| crate::SdkBoundaryRefusal(error.to_string()))
    }

    async fn sdk_member_summary_grounded(
        &self,
        request: crate::SdkBoundaryRequest<'_>,
    ) -> Result<bool, crate::SdkBoundaryRefusal> {
        let refusal = |error: RuntimeError| crate::SdkBoundaryRefusal(error.to_string());
        let Some((host, chat, first, raw)) =
            self.sdk_next_request(&request).await.map_err(refusal)?
        else {
            return Ok(false);
        };
        // The member's own settings are judged before the host is asked: a member that would
        // refuse them is named, and nothing is staged for it.
        if let Some(reason) = raw.generation_refusal(&chat) {
            return Err(crate::SdkBoundaryRefusal(
                format!(
                    "profile={} model={}: unsupported: {reason}; nothing was sent",
                    first.route.profile, first.route.model_id
                )
                .chars()
                .take(500)
                .collect(),
            ));
        }
        host.member_summary_grounded(&chat, request.before, request.boundary)
            .await
            .map_err(|error| crate::SdkBoundaryRefusal(error.to_string()))
    }

    async fn compact_context(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        instructions: &[Message],
        tools: &[ToolSpec],
    ) -> Result<Option<providers::CompactionResult>, RuntimeError> {
        // 解決は一度だけ。provider の失敗を別 route で再試行せず Summarizer へ返す。
        let ResolvedInvocation {
            route,
            generation,
            reasoning_effort,
            ..
        } = self.resolve_invocation(invocation, role, tools)?;
        let provider = self
            .providers
            .get(&route.profile)
            .ok_or_else(|| RuntimeError::Model {
                reason: "resolved provider profile is unavailable".to_string(),
            })?;
        let (_, client) = self.run_client(&invocation.run_id, invocation.purpose, provider)?;
        let Some(compactor) = client.compactor() else {
            return Ok(None);
        };
        // A compaction is sent with the member's speed and Daybreak, so it is judged first,
        // from the same snapshot as an ordinary generation and before any scope resolution:
        // a member the catalog rules out receives no compaction HTTP. The reason goes back
        // to the summarizer path like any other official-compaction failure.
        if let Some(reason) = self
            .attribute_refusal(
                provider,
                &route,
                replay_service_tier(route.attributes.speed),
            )
            .await?
        {
            return Err(RuntimeError::Model {
                reason: format!(
                    "profile={} model={}{}: unsupported: {reason}",
                    route.profile,
                    route.model_id,
                    attributes_label(route.attributes)
                        .map_or_else(String::new, |label| format!(" attributes={label}"))
                )
                .chars()
                .take(500)
                .collect(),
            });
        }
        let base_model_id = route.model_id.as_str();
        let model_allows_tools = !matches!(
            self.router
                .catalog()
                .capability_support(base_model_id, Capability::ToolCalling),
            CapabilitySupport::Unsupported
        );
        let mut tools = if model_allows_tools && client.capabilities().tool_use {
            crate::edit_tools::narrow(tools, provider.profile.edit_tool_for(&route.model_id))
        } else {
            Vec::new()
        };
        let accepts_images = self
            .accepts_images(messages, &route.profile, base_model_id)
            .await;
        crate::tool_input_secret::check_messages(
            instructions.iter().chain(messages).enumerate(),
            crate::tool_input_secret::Boundary::Compaction,
        )?;
        // A compaction never carries the declaration: its history is projected for any member.
        let projected = video::shape(
            &video::RequestFacts {
                protocol: provider.profile.api_protocol,
                wire_model: base_model_id,
                purpose: event_bus::RequestPurpose::Compaction,
                benchmark: false,
                history: invocation.video_history,
            },
            &mut tools,
            messages,
        )?;
        let messages = projected.as_deref().unwrap_or(messages);
        let mut request = ChatRequest {
            sdk_boundary: None,
            tool_choice: None,
            responses_replay: Some(replay_metadata(&route)),
            model: base_model_id.to_owned(),
            messages: images::for_model(messages, &tools, accepts_images),
            tools,
            temperature: generation.temperature,
            max_tokens: self
                .output_limit(&invocation.run_id, &route, generation.max_tokens)
                .await,
            reasoning_effort,
            service_tier: replay_service_tier(route.attributes.speed),
            access_program: access_program(route.attributes.daybreak),
            output_schema: None,
            observation: Some(ObservationContext {
                attempts: None,
                turn: invocation.turn.clone(),
                run_id: invocation.run_id.clone(),
                purpose: event_bus::RequestPurpose::Compaction,
                cache_observation: None,
                reasoning_pin: None,
            }),
        };
        let scope = provider
            .client
            .resolve_responses_scope(&provider.auth, &request)
            .await
            .map_err(provider_error)?;
        // The incoming history already obeys the raw-index floor; independently
        // resolved compactor routes may only narrow eligibility, never revive it.
        let mut body = crate::ResponsesReplayState::default()
            .filter(
                std::mem::take(&mut request.messages)
                    .into_iter()
                    .enumerate()
                    .collect(),
                scope.as_ref(),
            )
            .into_iter()
            .map(|(_, m)| m)
            .collect::<Vec<_>>();
        request.responses_replay.as_mut().unwrap().expected_scope = scope;
        for _ in 0..16 {
            // The window's system messages lead exactly as in an ordinary generation
            // request, so the wire carries the same instructions (and, for Codex, the same
            // developer message) in front of the compacted history. They are added after
            // the replay filter, which works on history indices.
            request.messages = instructions.iter().chain(&body).cloned().collect();
            match compactor.compact(&request).await {
                Ok(result) => return Ok(Some(result)),
                Err(providers::ProviderError::ResponsesScopeChanged { actual }) => {
                    body = crate::ResponsesReplayState::default()
                        .filter(body.into_iter().enumerate().collect(), Some(&actual))
                        .into_iter()
                        .map(|(_, m)| m)
                        .collect();
                    request.responses_replay.as_mut().unwrap().expected_scope = Some(*actual);
                }
                Err(error) => {
                    // Only an exact refusal of the access program stops the member; the
                    // summarizer fallback above this call is unchanged.
                    if routing::is_access_program_denial(
                        &error,
                        &route,
                        provider.profile.provider_type,
                    ) {
                        self.record_member_stop(&route, &invocation.run_id, None);
                    }
                    return Err(provider_error(error));
                }
            }
        }
        Err(RuntimeError::Model {
            reason: "compaction scope did not stabilize".into(),
        })
    }

    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.complete_request(invocation, role, messages, tools, None, None, None, None)
            .await
    }

    async fn complete_structured(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        schema: &providers::JsonSchema,
    ) -> Result<ChatResponse, RuntimeError> {
        self.complete_request(
            invocation,
            role,
            messages,
            &[],
            None,
            Some(schema),
            None,
            None,
        )
        .await
    }

    async fn complete_streaming(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &EventBus,
    ) -> Result<ChatResponse, RuntimeError> {
        self.complete_request(
            invocation,
            role,
            messages,
            tools,
            Some(bus),
            None,
            None,
            None,
        )
        .await
    }

    async fn prepare_replay_context(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        replay: &crate::ResponsesReplayState,
    ) -> Result<(), RuntimeError> {
        let resolved = self.resolve_invocation(invocation, role, tools)?;
        if let Some(resummarize) = self.switch_requirement(
            invocation,
            role,
            &resolved.route,
            resolved.pinned_before.as_ref(),
            messages,
            resolved.chain.is_some(),
        ) {
            let member = resolved
                .chain
                .as_ref()
                .map(|_| Box::new(resolved.route.member_key()));
            if let Some(choice) = resolved.chain {
                routing::pin(
                    &mut self
                        .affinity
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    &invocation.run_id,
                    &choice.chain,
                    choice.position,
                );
            }
            return Err(RuntimeError::ModelSwitch {
                selected: format!("{}/{}", resolved.route.profile, resolved.route.model_id),
                resummarize,
                member,
                last_failure: None,
            });
        }
        let scope = self.resolve_replay_scope(invocation, role, tools).await?;
        if replay.scope() != scope.as_ref() {
            return Err(RuntimeError::ResponsesScopeChanged {
                actual: scope.map(Box::new),
                selected: format!("{}/{}", resolved.route.profile, resolved.route.model_id),
            });
        }
        Ok(())
    }

    async fn resolve_replay_scope(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
    ) -> Result<Option<providers::ResolvedResponsesScope>, RuntimeError> {
        self.resolve_replay_scope_with_tier(invocation, role, tools, None)
            .await
    }

    async fn complete_streaming_with_replay(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &EventBus,
        replay: &crate::ResponsesReplayState,
    ) -> Result<ChatResponse, RuntimeError> {
        self.complete_request(
            invocation,
            role,
            messages,
            tools,
            Some(bus),
            None,
            None,
            Some(replay),
        )
        .await
    }

    fn tool_description_identity(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Result<Option<routing::ResolvedRoute>, RuntimeError> {
        self.resolve_invocation(invocation, role, &[])
            .map(|resolved| Some(resolved.route))
    }

    fn selected_model(&self, role: Role, category: Option<&str>) -> String {
        let Ok(binding) = self.agents.binding_for(role_key(role), category) else {
            return format!("unresolved:{}", role_key(role));
        };
        self.resolve_unscoped_binding(role, category)
            .map(|(_, choice)| {
                let route = &choice.chain.member(choice.position).target;
                format!("{}/{}", route.profile, route.model_id)
            })
            .unwrap_or_else(|_| format!("unresolved:{}", binding.head_route()))
    }

    fn chain_models(&self, role: Role, category: Option<&str>) -> Vec<String> {
        match self.resolve_unscoped_binding(role, category) {
            Ok((_, choice)) => choice
                .chain
                .members()
                .iter()
                .map(|member| format!("{}/{}", member.target.profile, member.target.model_id))
                .collect(),
            Err(_) => vec![self.selected_model(role, category)],
        }
    }

    fn review_models(
        &self,
        category: Option<&str>,
    ) -> Result<crate::ReviewCandidates, RuntimeError> {
        let (models, address) = self.agents.worker.review_chain(category);
        if models.is_empty() {
            return Err(model_error(format!(
                "no final-review candidates; configure agents.{address}"
            )));
        }
        let overlap = self
            .agents
            .review_route_overlap(category)
            .map_err(model_error)?;
        let chain = self
            .tool_router
            .chain(&address, models)
            .map_err(model_error)?;
        self.ensure_chat_chain(&chain)?;
        Ok(crate::ReviewCandidates {
            models: models.to_vec(),
            overlap,
        })
    }

    fn selected_model_for_run(&self, run_id: &str, role: Role, category: Option<&str>) -> String {
        self.selected_model_for_invocation(
            &AgentInvocationContext {
                run_id: run_id.to_owned(),
                category: category.map(str::to_owned),
                ..Default::default()
            },
            role,
        )
    }

    fn selected_model_for_invocation(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> String {
        let router = self.existing_run_router(&invocation.run_id, false);
        let mut scratch = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match self.resolve_binding_in(&mut scratch, invocation, role, &router) {
            Ok((_, choice)) => {
                let route = &choice.chain.member(choice.position).target;
                format!("{}/{}", route.profile, route.model_id)
            }
            Err(_) if invocation.review_basis.is_some() => "unresolved:final-review".into(),
            Err(_) => self.selected_model(role, invocation.category.as_deref()),
        }
    }

    async fn idle_connection_unchanged(
        &self,
        profile: &str,
        connection: &crate::idle_compaction::IdleConnection,
        request: &ChatRequest,
    ) -> bool {
        let Some(provider) = self.providers.get(profile) else {
            return false;
        };
        if crate::idle_compaction::IdleConnection::of(provider) != *connection {
            return false;
        }
        let expected = request
            .responses_replay
            .as_ref()
            .and_then(|replay| replay.expected_scope.clone());
        provider
            .client
            .resolve_responses_scope(&provider.auth, request)
            .await
            .is_ok_and(|now| now == expected)
    }

    fn idle_connection(&self, profile: &str) -> Option<crate::idle_compaction::IdleConnection> {
        self.providers
            .get(profile)
            .map(crate::idle_compaction::IdleConnection::of)
    }

    fn selected_attributes_for_invocation(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> config::ModelAttributes {
        let router = self.existing_run_router(&invocation.run_id, false);
        let mut scratch = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.resolve_binding_in(&mut scratch, invocation, role, &router)
            .map(|(_, choice)| choice.chain.member(choice.position).target.attributes)
            .unwrap_or_default()
    }

    fn selected_reasoning_effort(&self, role: Role, category: Option<&str>) -> Option<String> {
        let (_, choice) = self.resolve_unscoped_binding(role, category).ok()?;
        choice
            .chain
            .member(choice.position)
            .reasoning_effort
            .clone()
    }

    fn validate_model_preference(
        &self,
        preference: &crate::ModelPreference,
    ) -> Result<(), RuntimeError> {
        self.resolve_invocation(
            &AgentInvocationContext {
                model_preference: Some(preference.clone()),
                ..Default::default()
            },
            Role::Worker,
            &[],
        )
        .map(|_| ())
    }

    fn available_profiles(&self) -> Vec<ProfileSummary> {
        RoutedModel::available_profiles(self)
    }

    fn take_sdk_answer(&self, run_id: &str) -> Option<String> {
        RoutedModel::take_sdk_answer(self, run_id)
    }

    fn take_sdk_rejection(
        &self,
        run_id: &str,
    ) -> Option<providers::provider::claude_agent_sdk::HeldView> {
        providers::provider::claude_agent_sdk::held_rejection(run_id)
    }

    fn arm_sdk_release(&self, run_id: &str, fence: providers::sdk_boundary::ReleaseFence) -> bool {
        providers::provider::claude_agent_sdk::arm_release(run_id, fence)
    }

    fn route_pins(&self, run_id: &str) -> Vec<crate::RoutePinRecord> {
        let mut pins: Vec<crate::RoutePinRecord> = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pins(run_id)
            .into_iter()
            .map(|(chain, pin)| crate::RoutePinRecord {
                chain,
                position: pin.position,
                profile: pin.profile,
                model: pin.model,
                attributes: pin.attributes,
            })
            .collect();
        pins.extend(self.backend_pin_records(run_id));
        pins
    }

    fn route_pins_by_run(&self) -> BTreeMap<String, Vec<crate::RoutePinRecord>> {
        let sessions = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions();
        sessions
            .into_iter()
            .map(|run_id| {
                let pins = self.route_pins(&run_id);
                (run_id, pins)
            })
            .collect()
    }

    fn restore_route_pins(&self, run_id: &str, pins: &[crate::RoutePinRecord]) {
        let mut affinity = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::restore_pins_into(&mut affinity, run_id, pins);
    }

    fn continuation_uses_sdk(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        pins: &[crate::RoutePinRecord],
    ) -> Result<bool, RuntimeError> {
        RoutedModel::continuation_uses_sdk(self, invocation, role, pins)
    }

    fn binding_preview(
        &self,
        role: Role,
        category: Option<&str>,
    ) -> Option<config::types::agents::ResolvedAgentBinding> {
        self.agents.binding_for(role_key(role), category).ok()
    }

    fn category_configured(&self, role: Role, category: &str) -> bool {
        match role {
            Role::Worker => self.agents.worker.categories.contains_key(category),
            Role::Reviewer => self.agents.reviewer.categories.contains_key(category),
            Role::Advisor => self.agents.roles.advisor.categories.contains_key(category),
            _ => false,
        }
    }

    fn catalog_context_window(&self, selected_model: &str) -> Option<u64> {
        let (_, model_id) = selected_model.split_once('/')?;
        self.router
            .catalog()
            .get(model_id)
            .map(|entry| entry.context_window)
            .filter(|window| *window > 0)
    }
}

/// Public, credential-free provider metadata for model pickers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSummary {
    pub name: String,
    pub provider_type: model::ProviderType,
    pub models: Vec<String>,
    pub default_model: Option<String>,
    /// Configured effort choices by model ID; absent models use the common defaults.
    pub effort_levels: BTreeMap<String, Vec<String>>,
    /// The protocol the profile's adapter speaks, which decides the attributes it can send.
    pub api_protocol: model::ApiProtocol,
    /// The `supports_fast` of the profile's applied configuration; it only matters for a Custom
    /// (`openai-compatible`) profile, whose Fast is offered only when this is on.
    pub supports_fast: bool,
}

/// Route and request settings resolved for one invocation.
struct ResolvedInvocation {
    route: routing::ResolvedRoute,
    generation: config::GenerationOverridesConfig,
    /// Explicit selection's effort, or the chain entry's.
    reasoning_effort: Option<String>,
    /// The role's chain and selected member; `None` for an explicit selection.
    chain: Option<ChainChoice>,
    /// Whether the member that answers becomes the run's pin; summaries leave it alone.
    pin_on_success: bool,
    /// The run's pinned member before this request, to detect a switch.
    pinned_before: Option<routing::MemberKey>,
}

/// A role's expanded chain and the member chosen for this request.
struct ChainChoice {
    chain: routing::Chain,
    position: usize,
}

/// Saved affinity keys identify roles, not user-defined routing.routes names.
/// Normalize only the role segment; a category named `oracle` stays unchanged.
fn normalize_chain_key(key: &str) -> String {
    let (role, category) = key
        .split_once('/')
        .map_or((key, None), |(role, category)| (role, Some(category)));
    if role == "oracle" {
        chain_key(Role::Advisor, category)
    } else {
        key.to_owned()
    }
}

/// Affinity key of a role's chain: the role, or role and category.
fn chain_key(role: Role, category: Option<&str>) -> String {
    match category {
        Some(category) => format!("{}/{category}", role_key(role)),
        None => role_key(role).to_owned(),
    }
}

fn route_resolution_error(
    error: routing::RoutingError,
    role: Role,
    category: Option<&str>,
    chain: &[config::ChainEntryConfig],
) -> RuntimeError {
    let role = role_key(role);
    let category = category.map_or_else(String::new, |category| format!(", category={category}"));
    let tables = chain
        .iter()
        .map(|entry| format!("[[routing.routes.{}]]", entry.route))
        .collect::<Vec<_>>()
        .join(", ");
    let reason = match &error {
        RoutingError::UnknownLogicalModel(route) => format!(
            "no route configured for `{route}` in the model chain (role={role}{category}); \
             add a [[routing.routes.{route}]] entry: {error}"
        ),
        RoutingError::NoAvailableCandidate(_) => format!(
            "the model chain exists but has no available candidate (role={role}{category}); \
             check the candidate profiles/models under {tables}: {error}"
        ),
        _ => format!(
            "could not resolve the model chain (role={role}{category}); check {tables}: {error}"
        ),
    };
    RuntimeError::Model {
        reason: reason.chars().take(500).collect(),
    }
}

fn replay_service_tier(speed: config::ModelSpeed) -> Option<providers::ServiceTier> {
    match speed {
        config::ModelSpeed::Standard => None,
        config::ModelSpeed::Fast => Some(providers::ServiceTier::Priority),
        config::ModelSpeed::Ultrafast => Some(providers::ServiceTier::Ultrafast),
    }
}

fn access_program(daybreak: config::DaybreakAccess) -> Option<providers::DaybreakProgram> {
    match daybreak {
        config::DaybreakAccess::Off => None,
        config::DaybreakAccess::Blue => Some(providers::DaybreakProgram::Blue),
        config::DaybreakAccess::Red => Some(providers::DaybreakProgram::Red),
    }
}

fn replay_metadata(route: &routing::ResolvedRoute) -> providers::ResponsesReplayContext {
    providers::ResponsesReplayContext {
        route_model: route.model_id.clone(),
        speed: match route.attributes.speed {
            config::ModelSpeed::Standard => providers::ResponsesSpeed::Standard,
            config::ModelSpeed::Fast => providers::ResponsesSpeed::Fast,
            config::ModelSpeed::Ultrafast => providers::ResponsesSpeed::Ultrafast,
        },
        expected_scope: None,
    }
}

/// The speed and Daybreak of a member for events and diagnostics (`fast`, `blue`,
/// `fast+blue`); `None` for standard / off, which names no attribute.
pub fn attributes_label(attributes: config::ModelAttributes) -> Option<String> {
    let parts: Vec<&str> = [
        (!attributes.speed.is_default()).then(|| attributes.speed.as_str()),
        (!attributes.daybreak.is_default()).then(|| attributes.daybreak.as_str()),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join("+"))
}

fn provider_error(error: providers::ProviderError) -> RuntimeError {
    match error {
        providers::ProviderError::ResponsesScopeChanged { actual } => {
            let selected = format!("{}/{}", actual.profile, actual.route_model);
            RuntimeError::ResponsesScopeChanged {
                actual: Some(actual),
                selected,
            }
        }
        other => model_error(other),
    }
}

fn model_error(error: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::Model {
        reason: error.to_string(),
    }
}

const fn routed_roles() -> [Role; 4] {
    [
        Role::Orchestrator,
        Role::Explorer,
        Role::Worker,
        Role::Reviewer,
    ]
}

const fn role_key(role: Role) -> &'static str {
    match role {
        Role::Orchestrator => "orchestrator",
        Role::Explorer => "explorer",
        Role::Worker => "worker",
        Role::Reviewer => "reviewer",
        Role::WebResearcher => "web_researcher",
        Role::Planner => "planner",
        Role::Advisor => "advisor",
        Role::MultimodalLooker => "multimodal_looker",
        Role::Evaluator => "evaluator",
    }
}

fn sdk_rejection_release_error(error: RuntimeError) -> RuntimeError {
    match error {
        RuntimeError::Model { reason } => RuntimeError::Model { reason },
        cause => RuntimeError::SdkRejectionReleaseFailed {
            cause: Box::new(cause),
        },
    }
}

#[cfg(test)]
mod tests;

mod fallback;
mod live;
mod resident_launch;
mod structured;
mod verification;
pub use live::{SwitchableModel, UnconfiguredModel};
pub use output_limits::OutputLimitCatalogs;
pub use reasoning_pins::ReasoningPins;

/// Windows fixed by configuration: `[compaction.model_overrides]`, then each model's
/// manual or preset window. The catalog, provider listings and Cursor's docs table fill
/// in the rest, in that order, so none of them is stored here.
fn configured_windows(config: &config::Config) -> BTreeMap<String, u64> {
    let mut windows = config.compaction.model_overrides.clone();
    for (name, profile) in &config.providers {
        for entry in profile.models.iter().filter(|entry| entry.enabled) {
            let resolved = crate::model_resolve::resolve_model_metadata(
                entry,
                &config.model_presets,
                None,
                Some(name),
                Some(profile.provider_type),
            );
            let fixed = matches!(
                resolved.origin,
                crate::model_resolve::MetadataOrigin::Manual
                    | crate::model_resolve::MetadataOrigin::Preset
            );
            if let Some(window) = resolved.context_window.filter(|_| fixed) {
                windows
                    .entry(format!("{name}/{}", entry.id))
                    .or_insert(window);
                windows.entry(entry.id.clone()).or_insert(window);
            }
        }
    }
    windows.retain(|_, window| *window > 0);
    windows
}

/// Builds the routed model. `model_catalog_dir` locates the models.dev cache;
/// `None` uses [`catalog::default_cache_dir`].
pub fn compose_routed_model(
    config: &config::Config,
    deps: ComposeDeps,
    model_catalog_dir: Option<PathBuf>,
) -> Result<Arc<RoutedModel>, CompositionError> {
    compose_routed_model_shared(
        config,
        deps,
        model_catalog_dir,
        ProviderCapacity::from_config(config),
    )
}

/// [`compose_routed_model`] counting requests in `capacity`, which the caller shares with
/// the other models of the same core. The limits in `config` are not applied to it: whoever
/// owns the registry decides when its limits change.
pub fn compose_routed_model_shared(
    config: &config::Config,
    deps: ComposeDeps,
    model_catalog_dir: Option<PathBuf>,
    capacity: ProviderCapacity,
) -> Result<Arc<RoutedModel>, CompositionError> {
    let event_bus = deps.event_bus.clone();
    let composed = routing::compose_providers(config, deps).map_err(|error| match error {
        RoutingError::NoProviders => CompositionError::NoProvidersConfigured,
        other => CompositionError::Routing(other),
    })?;
    let mut model = RoutedModel::new(composed, config.agents.clone())
        .with_cooldown(config.routing.cooldown.clone())
        .with_capacity(capacity);
    // Image routes serve the image generator, not conversations, so admission never
    // reports them as unverified conversation fallbacks (ADR 0038).
    model.admission_routes = config
        .routing
        .routes
        .values()
        .flatten()
        .filter(|candidate| candidate.kind(&config.providers) == Some(config::ModelKind::Chat))
        .filter_map(|candidate| {
            let provider = model.providers.get(&candidate.profile)?;
            Some(routing::ResolvedRoute {
                profile: candidate.profile.clone(),
                model_id: candidate
                    .model
                    .clone()
                    .unwrap_or_else(|| provider.profile.default_model.clone()),
                attributes: candidate.attributes(),
            })
        })
        .collect();
    model.effort_levels = config
        .providers
        .iter()
        .map(|(name, profile)| (name.clone(), profile.effort_levels_by_model()))
        .collect();
    model.max_retry_after_wait =
        std::time::Duration::from_secs(config.routing.fallback.max_retry_after_wait_secs);
    model.configured_windows = configured_windows(config);
    model.provider_configs = config.providers.clone();
    model.prompt_config = Some(config.clone());
    model.model_presets = config.model_presets.clone();
    model.metadata_catalog_dir = model_catalog_dir;
    model.event_bus = event_bus;
    Ok(Arc::new(model))
}
