//! 設定ファイルのルート構造と各セクション型の再エクスポートを行います。

pub mod agents;
pub mod budget;
pub mod cloud;
pub mod comment_checker;
pub mod compaction;
pub mod core;
pub mod cursor_model;
pub mod discord;
pub mod discord_file;
pub mod edit_tool;
pub mod eval;
pub mod federation;
pub mod github;
pub mod idle_compaction;
pub mod issue_submission;
pub mod misc;
pub mod model_attributes;
pub mod model_preset;
pub mod orchestration;
pub mod panel;
pub mod provider;
pub mod provider_backend;
pub mod pull_requests;
pub mod reasoning_replay;
pub mod role_profile;
pub mod routing;
pub mod rules;
pub mod sandbox;
pub mod storage;
pub mod tools;

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use agents::{
    AgentsConfig, CategorizedRoleBindingConfig, CategoryBindingConfig, ChainEntryConfig,
    ChainWhenUnavailable, GenerationOverridesConfig, ResolvedAgentBinding, ReviewRouteOverlap,
    RoleBindingConfig, WorkerBindingConfig, WorkerCategoryBindingConfig,
};
pub use budget::BudgetConfig;
pub use cloud::{
    CLOUD_ACCOUNT_PREFIX, CloudAtCap, CloudConfig, CloudProviderKind, EffectiveCloudSettings,
    ProjectCloudConfig, is_cloud_account, project_cloud_settings,
};
pub use comment_checker::CommentCheckerConfig;
pub use compaction::{CompactionConfig, SummarizerKind};
pub use core::{
    CoreConfig, DEFAULT_UPDATE_HOLD_SECS, RestartConfig, RestartTargetConfig,
    UPDATE_OUT_LINK_PLACEHOLDER, WebConfig, reject_restart_target_changes,
    validate_restart_target_id,
};
pub use discord::{
    ConnectionFingerprint, DISCORD_KEYRING_SERVICE, DiscordBinding, DiscordConfig,
    DiscordCredentialKind, DiscordCredentialRef, DiscordId, DiscordRule, DiscordStanding,
    DiscordVisibility, PolicyFingerprint,
};
pub use discord_file::{
    ClosedDiscordBinding, ClosedReason, DiscordChannelFile, DiscordFile, DiscordGuildFile,
    DiscordIntakeFile, MAX_CHANNELS_PER_BINDING, MAX_GUILDS_PER_BINDING, binding_of_source,
    source_name,
};
pub use edit_tool::{EditToolConfig, EditToolSelection, gpt_generation};
pub use eval::{EvalBudgetConfig, EvalConfig};
pub use federation::{
    FederationCluster, FederationClusterKind, FederationConfig, FederationProject,
};
pub use github::{ClosedGithubBinding, GithubBinding, GithubClosedReason, GithubSettings};
pub use idle_compaction::{
    IDLE_DELAY_MAX_MINUTES, IDLE_DELAY_MIN_MINUTES, IDLE_LATE_TOLERANCE_SECS,
    IDLE_THRESHOLD_PERCENT_DEFAULT, IDLE_THRESHOLD_PERCENT_MAX, IDLE_THRESHOLD_PERCENT_MIN,
    IdleCompactionConfig, IdleDelay, IdleProviderConfig, idle_default_delay_minutes,
};
pub use issue_submission::{IssueRepository, IssueSubmissionConfig, IssueSubmissionMode};
pub use misc::{
    DiagnosticPersistence, DiagnosticsConfig, MetricsConfig, PermissionConfig,
    SelfImprovementConfig,
};
pub use model_attributes::{DaybreakAccess, ModelAttributes, ModelSpeed};
pub use model_preset::ModelPresetConfig;
pub use orchestration::OrchestrationConfig;
pub use panel::PanelConfig;
pub use provider::{
    ApiProtocolConfig, CredentialRefConfig, MetadataSource, ModelEntryConfig, ModelKind,
    ProviderProfileConfig, ProviderTypeConfig,
};
pub use provider_backend::{
    AgentSdkLive, AgentSdkOfflineMock, AgentSdkSetup, DEFAULT_MAX_RESIDENT_SESSIONS,
    ProviderBackendConfig, SdkFallbackConfig, SubscriptionBackend,
};
pub use pull_requests::PullRequestsConfig;
pub use reasoning_replay::ReasoningReplay;
pub use role_profile::{
    DEFAULT_ROLE_PROFILE, RoleProfileConfig, chain_kind_problems, is_valid_role_profile_name,
    route_attribute_problems, route_mixing_problems, scope_kind_problems,
};
pub use routing::{
    ChainPurpose, CooldownConfig, FallbackConfig, RouteCandidateConfig, RoutingConfig,
};
pub use rules::RulesConfig;
pub use sandbox::{EscalationApproval, SandboxConfig, SandboxMacosConfig};
pub use storage::{
    DEFAULT_ARCHIVED_DELETE_AFTER_DAYS, DEFAULT_THREAD_INDEX_MAX_BYTES, MAX_THREAD_INDEX_MAX_BYTES,
    MIN_THREAD_INDEX_MAX_BYTES, StorageConfig, ThreadIndexConfig, ThreadRetentionConfig,
};
pub use tools::{
    BrowserToolsConfig, DEFAULT_RUN_JS_SCOPES, RUN_JS_PLATFORM_SUPPORTED, RUN_JS_SCOPE_ROLES,
    RunJsConfig, ToolsConfig, validate_run_js_scope,
};

/// 現在の設定スキーマバージョン (ADR 0014)。
pub const CURRENT_VERSION: u32 = 3;

/// Root structure of the configuration file.
///
/// Every section may be omitted thanks to [`serde(default)`].
/// The normal [`Config::load`] warns about and ignores unknown keys, while [`Config::load_strict`]
/// rejects them with the dotted configuration path. Direct serde parsing also rejects them
/// through `deny_unknown_fields`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Exact provider profile / routing model ID / builtin tool descriptions.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub model_tool_descriptions: super::model_tool_descriptions::ModelToolDescriptions,
    /// Version of the configuration schema.
    pub version: u32,
    pub core: CoreConfig,
    pub web: WebConfig,
    /// Provider profiles (the map key is the profile name).
    pub providers: BTreeMap<String, ProviderProfileConfig>,
    #[serde(default)]
    pub model_presets: BTreeMap<String, ModelPresetConfig>,
    /// Per-role agent bindings.
    pub agents: AgentsConfig,
    /// Routing settings.
    pub routing: RoutingConfig,
    /// Name of the selected role configuration profile. `None` and `"default"` use the top-level
    /// `agents` / `routing`. The only key the project layer can set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role_profile: Option<String>,
    /// Named role configuration profiles (the map key is the profile name).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub role_profiles: BTreeMap<String, RoleProfileConfig>,
    /// Panel UI settings.
    pub panel: PanelConfig,
    /// Diagnostics (logging) settings.
    pub diagnostics: DiagnosticsConfig,
    /// Permission settings.
    pub permissions: PermissionConfig,
    /// Metrics settings.
    pub metrics: MetricsConfig,
    /// Self-improvement draft settings (disabled by default. Phase A produces only candidates and local drafts).
    pub self_improvement: SelfImprovementConfig,
    /// Project rule injection settings.
    pub rules: RulesConfig,
    /// Context compaction settings.
    pub compaction: CompactionConfig,
    /// Per-run tool execution budget.
    pub budget: BudgetConfig,
    /// Orchestration settings.
    pub orchestration: OrchestrationConfig,
    pub sandbox: SandboxConfig,
    /// External comment check after a successful Write/Edit.
    pub comment_checker: CommentCheckerConfig,
    pub tools: ToolsConfig,
    /// Thread replay evaluation (ADR 0036).
    pub eval: EvalConfig,
    /// Storage layer settings (full-text conversation index, ADR 0041).
    pub storage: StorageConfig,
    /// Tracking of pull requests linked to threads (ADR 0043, disabled by default. Trusted section).
    pub pull_requests: PullRequestsConfig,
    /// Explicit GitHub issue reporting (trusted user configuration only).
    pub issue_submission: IssueSubmissionConfig,
    /// Project Discord intake bindings (ADR 0047). Trusted user configuration only,
    /// and off until a binding is enabled.
    pub discord: DiscordConfig,
    /// Phase 1 bindings of the text that were taken out instead of being read (ADR 0049 §1). They
    /// are never part of the text a load builds.
    #[serde(skip)]
    #[schemars(skip)]
    pub discord_closed: Vec<ClosedDiscordBinding>,
    /// The file `sandbox.auto_review_prompt` was read from, when the load could confirm it. Not
    /// part of the text; without it the guidance is not put in effect.
    #[serde(skip)]
    #[schemars(skip)]
    pub auto_review_prompt_source: Option<crate::main_file_identity::MainFileIdentity>,
    /// What an evaluation replaces on its candidate side (ADR 0036). Never read from a
    /// configuration: only the evaluation sets it.
    #[serde(skip)]
    #[schemars(skip)]
    pub eval_candidate: Option<std::sync::Arc<crate::eval_candidate::EvalCandidate>>,
    /// Core federation (ADR 0050). Trusted user configuration only, and off by default.
    pub federation: FederationConfig,
    /// Cloud lanes (ADR 0056). Trusted user configuration only; a project may only narrow it.
    pub cloud: CloudConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model_tool_descriptions: BTreeMap::new(),
            version: CURRENT_VERSION,
            core: CoreConfig::default(),
            web: WebConfig::default(),
            providers: BTreeMap::new(),
            model_presets: BTreeMap::new(),
            agents: AgentsConfig::default(),
            routing: RoutingConfig::default(),
            role_profile: None,
            role_profiles: BTreeMap::new(),
            panel: PanelConfig::default(),
            diagnostics: DiagnosticsConfig::default(),
            permissions: PermissionConfig::default(),
            metrics: MetricsConfig::default(),
            self_improvement: SelfImprovementConfig::default(),
            rules: RulesConfig::default(),
            compaction: CompactionConfig::default(),
            budget: BudgetConfig::default(),
            orchestration: OrchestrationConfig::default(),
            sandbox: SandboxConfig::default(),
            comment_checker: CommentCheckerConfig::default(),
            tools: ToolsConfig::default(),
            eval: EvalConfig::default(),
            storage: StorageConfig::default(),
            pull_requests: PullRequestsConfig::default(),
            issue_submission: IssueSubmissionConfig::default(),
            discord: DiscordConfig::default(),
            discord_closed: Vec::new(),
            auto_review_prompt_source: None,
            eval_candidate: None,
            federation: FederationConfig::default(),
            cloud: CloudConfig::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: バージョン 2 の全セクションを含む設定 TOML / When: Config にパースする
    // Then: 各値が意図どおり読み取れる
    #[test]
    fn deserialize_full_config_toml() {
        let doc = r#"
version = 2

[providers.anthropic-main]
provider_type = "anthropic"
api_protocol = "anthropic-messages"
base_url = "https://api.anthropic.com"
credential = { type = "keyring", service = "evorch", account = "anthropic-main" }
models = ["claude-sonnet-4-5", "claude-opus-4-1"]
default_model = "claude-sonnet-4-5"

[providers.openrouter-main]
provider_type = "openrouter"
api_protocol = "openai-completions"
base_url = "https://openrouter.ai/api/v1"
credential = { type = "env", var = "OPENROUTER_API_KEY" }
models = ["gpt-5.2"]
default_model = "gpt-5.2"

[[routing.routes.fast]]
profile = "anthropic-main"
model = "claude-opus-4-1"

[[routing.routes.fast]]
profile = "openrouter-main"

[[routing.routes.cheap]]
profile = "openrouter-main"

[panel]
layout = "compact"

[panel.keybinds]
quit = "q"
new_task = "n"

[diagnostics]
log_level = "debug"
log_dir = "/tmp/evorch-logs"

[permissions]
preset = "strict"

[metrics]
enabled = false
retention_days = 90
"#;

        let config: Config = toml::from_str(doc).expect("フル設定をパースできる");

        assert_eq!(config.version, 2);

        let anthropic = config
            .providers
            .get("anthropic-main")
            .expect("anthropic-main プロファイルが存在する");
        assert_eq!(anthropic.provider_type, ProviderTypeConfig::Anthropic);
        assert_eq!(anthropic.api_protocol, ApiProtocolConfig::AnthropicMessages);
        assert_eq!(anthropic.base_url, "https://api.anthropic.com");
        assert_eq!(
            anthropic.credential,
            CredentialRefConfig::Keyring {
                service: "evorch".to_string(),
                account: "anthropic-main".to_string(),
            }
        );
        assert_eq!(anthropic.models, ["claude-sonnet-4-5", "claude-opus-4-1"]);
        assert_eq!(anthropic.default_model, "claude-sonnet-4-5");

        let openrouter = config
            .providers
            .get("openrouter-main")
            .expect("openrouter-main プロファイルが存在する");
        assert_eq!(openrouter.provider_type, ProviderTypeConfig::Openrouter);
        assert_eq!(
            openrouter.api_protocol,
            ApiProtocolConfig::OpenAiCompletions
        );
        assert_eq!(
            openrouter.credential,
            CredentialRefConfig::Env {
                var: "OPENROUTER_API_KEY".to_string(),
            }
        );

        let fast = config
            .routing
            .routes
            .get("fast")
            .expect("fast ルートが存在する");
        assert_eq!(fast.len(), 2);
        assert_eq!(fast[0].profile, "anthropic-main");
        assert_eq!(fast[0].model.as_deref(), Some("claude-opus-4-1"));
        assert_eq!(fast[1].profile, "openrouter-main");
        assert_eq!(fast[1].model, None);

        let cheap = config
            .routing
            .routes
            .get("cheap")
            .expect("cheap ルートが存在する");
        assert_eq!(cheap.len(), 1);
        assert_eq!(cheap[0].profile, "openrouter-main");
        assert_eq!(cheap[0].model, None);

        assert_eq!(config.panel.layout, "compact");
        assert_eq!(
            config.panel.keybinds.get("quit").map(String::as_str),
            Some("q")
        );
        assert_eq!(
            config.panel.keybinds.get("new_task").map(String::as_str),
            Some("n")
        );

        assert_eq!(config.diagnostics.log_level, "debug");
        assert_eq!(
            config.diagnostics.log_dir.as_deref(),
            Some("/tmp/evorch-logs")
        );
        assert_eq!(config.permissions.preset, "strict");
        assert!(!config.metrics.enabled);
        assert_eq!(config.metrics.retention_days, 90);
    }

    // Given: 既定の Config / When: TOML に直列化して再度パースする
    // Then: 元の設定と等しく、バージョンは CURRENT_VERSION
    #[test]
    fn default_config_serializes_and_reparses() {
        let config = Config::default();
        assert_eq!(config.version, CURRENT_VERSION);

        let serialized = toml::to_string(&config).expect("既定設定を TOML に直列化できる");
        let reparsed: Config = toml::from_str(&serialized).expect("直列化結果をパースできる");

        assert_eq!(reparsed, config);
    }

    // Given: ルートに不明なキーを含む設定 TOML / When: Config にパースする
    // Then: エラーとして拒否される
    #[test]
    fn unknown_root_field_rejected() {
        let doc = "version = 2\nunknown_key = 1";

        let result = toml::from_str::<Config>(doc);

        assert!(
            result.is_err(),
            "ルートの不明なキーは拒否される: {result:?}"
        );
    }

    // Given: 不明な provider_type 値を含む TOML / When: パースを試みる
    // Then: エラーとして拒否される
    #[test]
    fn unknown_provider_type_value_is_rejected() {
        let doc = r#"
provider_type = "not-a-provider"
api_protocol = "anthropic-messages"
base_url = "https://api.anthropic.com"
models = []
default_model = "claude-sonnet-4-5"

[credential]
type = "env"
var = "ANTHROPIC_API_KEY"
"#;

        let result = toml::from_str::<ProviderProfileConfig>(doc);
        assert!(
            result.is_err(),
            "不明な provider_type は拒否される: {result:?}"
        );
    }
}
