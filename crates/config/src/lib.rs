//! 設定ファイルの型定義とエラー型を提供するリーフクレートです。
//!
//! このクレートは設定スキーマ (バージョン 2) を型として表現します。
//! ファイル読み込み・マージ・マイグレーションは後続タスクで別モジュールとして
//! 追加されます (ADR 0014)。model クレートに依存しないリーフ構造を維持するため、
//! 列挙型はこのクレート内で独自に定義します (ADR 0004)。

pub mod agent_categories;
pub mod agent_roles;
pub mod binding_change;
#[cfg(test)]
mod capability_parity_tests;
pub mod delegation_targets;
pub mod discord_contract;
pub mod discord_epoch;
pub mod discord_trust;
mod editor_catalog;
mod env;
pub mod error;
pub mod eval_candidate;
mod github_generation;
mod github_read;
mod include;
pub mod load;
mod main_file_identity;
pub mod mcp;
mod merge;
mod merged_diag;
mod migrate;
pub mod model_capabilities;
pub mod model_tool_descriptions;
pub mod presets;
pub mod prompt_overrides;
pub mod prompt_sources;
mod route_append_edit;
pub mod save;
mod save_agent_features;
mod save_agents;
mod save_codex;
mod save_context;
mod save_discord;
mod save_feature_settings;
mod save_resident;
mod save_role_profiles;
mod save_routing;
mod save_sandbox;
mod save_self_improvement;
mod save_subscription;
mod schema;
mod strict;
mod toml_decor;
pub mod types;

pub use discord_contract::{
    AuthorKind, CANDIDATE_ID_PREFIX, CandidateId, CandidateOutcome, CandidateStatus,
    CandidateWarrant, ConfirmedReply, DetectedMessage, IntakeKey, IntakeService, NoticeCandidate,
    REF_TABLE_CAPACITY, REF_TTL_MS, RefKind, RefTable, RefUnavailable, ReplyRejected, ScopedRef,
    ThreadTarget, current_visibility,
};
pub use discord_epoch::{
    ConnectionGeneration, DiscordEpochLedger, DiscordEpochs, IntakeGeneration, LEDGER_FORMAT,
    LedgerLayoutMismatch, PolicyVersion, deserialize_saved_intake,
};
pub use discord_trust::{
    GuildRoleOrder, MessageMentions, OriginAuthor, RankedDecision, RoleResolution, ThreadJudgement,
    ThreadOrigin, TopRole, TrustDecision, Visibility,
};
pub use editor_catalog::editor_catalog_json;
pub use error::ConfigError;
pub use eval_candidate::EvalCandidate;
pub use github_generation::GithubGeneration;
pub use github_read::{
    GithubRead, GithubUnobservable, parse_github_text, read_github, read_main_text,
};
pub use include::{IncludeReport, legacy_step as legacy_include_step};
pub use load::{
    LoadOptions, PROJECT_CONFIG_DIR, discord_binding_defining_files, inspect_includes,
    project_cloud_config, project_cpu_limit, project_main_config_path, project_role_profile,
    role_profile_defining_files, routes_defining_files, user_config_dir, user_main_config_path,
};
pub use main_file_identity::MainFileIdentity;
pub use presets::{PresetOrigin, PresetStore};
pub use prompt_overrides::{
    PROMPT_ROLE_KEYS, PromptBody, PromptOverrides, PromptSource, role_baseline_key,
};
pub use prompt_sources::{AgentPromptSources, resolve_prompt_sources};
pub use route_append_edit::{append_new_routes, append_route_candidate, is_single_insertion};
pub use save::{
    MaxConcurrentEdit, OpenAiCompatibleProviderInput, ProfileKeyEdits, ProviderCredentialInput,
    ShowQuotaEdit, StopRuleEdit, UnchangedKeys, provider_models_in_text,
    save_openai_compatible_provider, validate_openai_compatible_provider_input,
};
pub use save_agent_features::{AgentFeatures, save_agent_features};
pub use save_agents::save_agent_bindings;
pub use save_codex::{
    CodexModelIntent, CodexProviderInput, delete_provider, save_codex_provider,
    save_codex_provider_edit, save_codex_provider_edit_with_options,
};
pub use save_context::{LayeredSaveContext, StandaloneSaveContext};
pub use save_discord::{
    DiscordBindingChange, DiscordChannelChange, DiscordGuildChange, discord_binding_text,
};
pub use save_feature_settings::{
    FeatureSettingsEdit, IdleCompactionEdit, IdleDelayEdit, RunJsEdit, WebEdit,
    edit_feature_settings_text,
};
pub use save_role_profiles::{
    RoleProfileBindings, delete_role_profile, preview_role_profiles_bindings, role_profile_text,
    role_profiles_bindings_text, save_project_role_profile, save_role_profile,
    save_role_profile_bindings, save_role_profile_bindings_with_options,
    save_role_profiles_bindings, without_role_profile_text,
};
pub use save_routing::{save_routing, save_routing_and_agents};
pub use save_sandbox::save_sandbox;
pub use save_self_improvement::save_self_improvement;
pub use save_subscription::{
    SubscriptionProviderInput, save_subscription_provider_edit,
    save_subscription_provider_edit_with_options,
};
pub use schema::json_schema;
pub use types::BudgetConfig;
pub use types::OrchestrationConfig;
pub use types::PullRequestsConfig;
pub use types::ReasoningReplay;
pub use types::{
    AgentSdkLive, AgentSdkOfflineMock, AgentSdkSetup, AgentsConfig, ApiProtocolConfig,
    CURRENT_VERSION, CategorizedRoleBindingConfig, CategoryBindingConfig, ChainEntryConfig,
    ChainWhenUnavailable, CommentCheckerConfig, CompactionConfig, Config, CooldownConfig,
    CredentialRefConfig, DEFAULT_MAX_RESIDENT_SESSIONS, DiagnosticPersistence, DiagnosticsConfig,
    EditToolConfig, EditToolSelection, EscalationApproval, EvalBudgetConfig, EvalConfig,
    FallbackConfig, GenerationOverridesConfig, MetadataSource, MetricsConfig, ModelEntryConfig,
    ModelKind, ModelPresetConfig, PanelConfig, PermissionConfig, ProviderBackendConfig,
    ProviderProfileConfig, ProviderTypeConfig, ResolvedAgentBinding, ReviewRouteOverlap,
    RoleBindingConfig, RouteCandidateConfig, RoutingConfig, RulesConfig, SandboxConfig,
    SandboxMacosConfig, SdkFallbackConfig, SelfImprovementConfig, SubscriptionBackend,
    SummarizerKind, WorkerBindingConfig, WorkerCategoryBindingConfig, gpt_generation,
};
pub use types::{
    BrowserToolsConfig, DEFAULT_RUN_JS_SCOPES, RUN_JS_PLATFORM_SUPPORTED, RUN_JS_SCOPE_ROLES,
    RunJsConfig, ToolsConfig, validate_run_js_scope,
};
pub use types::{
    CLOUD_ACCOUNT_PREFIX, CloudAtCap, CloudConfig, CloudProviderKind, EffectiveCloudSettings,
    ProjectCloudConfig, is_cloud_account, project_cloud_settings,
};
pub use types::{
    ChainPurpose, DaybreakAccess, ModelAttributes, ModelSpeed, chain_kind_problems,
    route_attribute_problems, route_mixing_problems, scope_kind_problems,
};
pub use types::{
    ClosedDiscordBinding, ClosedReason, ConnectionFingerprint, DISCORD_KEYRING_SERVICE,
    DiscordBinding, DiscordChannelFile, DiscordConfig, DiscordCredentialKind, DiscordCredentialRef,
    DiscordFile, DiscordGuildFile, DiscordId, DiscordIntakeFile, DiscordRule, DiscordStanding,
    DiscordVisibility, MAX_CHANNELS_PER_BINDING, MAX_GUILDS_PER_BINDING, PolicyFingerprint,
    binding_of_source, source_name,
};
pub use types::{ClosedGithubBinding, GithubBinding, GithubClosedReason, GithubSettings};
pub use types::{
    CoreConfig, DEFAULT_UPDATE_HOLD_SECS, RestartConfig, RestartTargetConfig,
    UPDATE_OUT_LINK_PLACEHOLDER, reject_restart_target_changes, validate_restart_target_id,
};
pub use types::{
    DEFAULT_ARCHIVED_DELETE_AFTER_DAYS, DEFAULT_THREAD_INDEX_MAX_BYTES, MAX_THREAD_INDEX_MAX_BYTES,
    MIN_THREAD_INDEX_MAX_BYTES, StorageConfig, ThreadIndexConfig, ThreadRetentionConfig,
};
pub use types::{DEFAULT_ROLE_PROFILE, RoleProfileConfig, is_valid_role_profile_name};
pub use types::{FederationCluster, FederationClusterKind, FederationConfig, FederationProject};
pub use types::{
    IDLE_DELAY_MAX_MINUTES, IDLE_DELAY_MIN_MINUTES, IDLE_LATE_TOLERANCE_SECS,
    IDLE_THRESHOLD_PERCENT_DEFAULT, IDLE_THRESHOLD_PERCENT_MAX, IDLE_THRESHOLD_PERCENT_MIN,
    IdleCompactionConfig, IdleDelay, IdleProviderConfig, idle_default_delay_minutes,
};
pub use types::{IssueRepository, IssueSubmissionConfig, IssueSubmissionMode};
