//! ロール実行ランタイム (role-execution runtime)。
//!
//! ADR 0002 の capability boundary を持つロール (Orchestrator / Explorer / Worker /
//! Reviewer) を実行する基盤である。
//!
//! - **event-sourced 状態遷移**: AgentRun の位相は
//!   [`LifecycleEvent::AgentRunStateChanged`](event_bus::LifecycleEvent) のみを
//!   通じて変化する。[`state::RunState::transition`] が生成した遷移イベントは
//!   `event-bus` の [`EventBus`](event_bus::EventBus) へ emit される。
//! - **independent contexts**: 各 run は [`context::AgentContext`] を専有所有し、
//!   複数 AgentRun の文脈独立性は所有権によって構成上保証される。
//! - **capability 強制**: [`policy::ExecutionPolicy`] が ADR 0002 の境界を
//!   ツール認可とモデルへのツール公開の 2 点で強制する。
//! - **ルーティング境界**: kernel の agent loop は [`model::AgentModel`] だけを参照し、
//!   role → model 解決を行わない。edge の [`compose`] が設定・routing・provider を接続する。

mod agent_loop;
pub mod allowed_directories;
pub mod allowed_instructions;
pub mod artifacts;
pub mod attachments;
pub mod base_context;
pub mod btw;
pub mod budget_tracker;
pub mod checkpoint;
pub mod cloud_exec;
pub(crate) mod compaction;
pub mod compose;
pub mod context;
mod edit_tools;
mod end_cause;
pub mod entry_routing;
pub mod error;
pub mod escalation;
pub mod escalation_review;
pub mod federation_link;
pub(crate) mod file_touch;
pub(crate) mod git_read;
pub mod idle_compaction;
pub mod image_generation;
pub mod lane_close;
pub mod lane_delivery;
pub mod lane_instructions;
pub mod lane_management;
mod lane_monitor;
mod lane_reports;
pub mod lane_verification;
pub mod lanes;
pub mod learning;
pub mod learning_boundary;
pub mod learning_jobs;
pub mod learning_manual;
pub mod learning_suspend;
pub use memory_lifecycle::ResumedLearning;
pub use runtime::DisposalAuthority;
pub use runtime::{
    ActivatedReservation, ActivationFailure, ActivationReservation, ActivationReservationProblem,
    AutomaticActivationReservation, ManualActivationReservation,
};
mod cache_boot;
mod conversation_plan;
pub mod discord_candidates;
pub mod discord_delivery;
pub mod discord_intake;
pub mod discord_tools;
pub mod github_candidate_tools;
pub mod github_candidates;
pub mod github_delivery;
pub mod github_intake;
pub(crate) mod github_replies;
pub mod github_tools;
pub mod mailbox;
pub mod mcp;
pub mod memory;
mod memory_lifecycle;
pub mod memory_queue;
mod meta;
pub mod model;
pub mod model_grouping;
pub mod model_resolve;
pub mod network;
mod output_attachments;
pub mod panic_capture;
pub mod policy;
pub mod producer;
pub mod prompt;
pub mod pull_requests;
pub mod quiesce;
#[cfg(test)]
#[path = "../shared-test-support/recovery_cache.rs"]
mod recovery_cache_test_support;
pub mod repository;
mod request_turn;
pub mod restore;
mod review_prompt;
pub mod rules;
pub mod run;
mod run_ids;
pub mod run_store;
pub mod runtime;
mod sandbox_settings;
mod scheduled_reminders;
pub mod scope;
pub mod scratch;
mod sdk_boundary;
mod sdk_entry;
mod sdk_finished;
mod sdk_rejection;
pub mod self_improvement;
pub mod setup;
pub mod skill;
pub mod skill_source;
pub mod state;
mod thread_context;
pub mod thread_goals;
mod thread_lineage;
pub mod thread_read_dirs;
pub mod thread_retention;
mod thread_start;
pub mod thread_title;
pub mod tool_descriptions;
mod tool_input_secret;
mod wake;

pub use compose::{
    ComposedRuntime, CompositionError, InitialProviderSelection, ModelIdentity, ModelSource,
    ProviderCapacity, ProviderReservation, QuotaHold, QuotaWaitRegistration, RoutedModel,
    RuntimeComposition, WorkspaceSeam, apply_resident_session_limit, attributes_label,
    compose_routed_model_shared, compose_runtime, compose_runtime_with_catalog_cache,
};
pub use context::{
    AgentContext, CompactionCheckpoint, ResponsesReplayBinding, ResponsesReplayState,
};
pub use entry_routing::{
    COORDINATION_KEYWORDS, DIRECT_KEYWORDS, EntryRouter, LocalVerdict, RoutingDecision,
    UncertainReason, classify_local,
};
pub use error::{
    CorruptContextError, CorruptContextKind, RunRestoreFailure, RunRestoreFailureKind,
    RuntimeError, SavedCompactionRefusal, SdkRecordUnreadable,
};
pub use escalation::{EscalationMemo, EscalationSettings};
pub use event_bus::{AgentRunPhase, RoutingSource};
pub use restore::ChatForkSeed;
// Role は delegate API の引数型として既に露出しており、呼出側が agents crate 直接依存なしに使えるようにする。
pub use agents::Role;
pub use mailbox::{MAILBOX_CAPACITY, RunMailbox};
pub use meta::{HOST_SEARCH_MAX_LIMIT, HostSearchIndex, HostThreadHit, HostThreadSearch};
pub use model::{
    AgentInvocationContext, AgentModel, MainCall, ModelPreference, ModelPreferenceUpdate,
    PreparedSdkBoundary, RecoveryModelSnapshot, ResidentYield, RestartPlace, ReviewCandidates,
    RoutePinRecord, SdkBoundaryRefusal, SdkBoundaryRequest, SdkFirstRequest, SendMark,
    SummaryStage,
};
pub use network::{NetworkAccessDecision, build_sandbox, judge_web_network_access};
pub use policy::{ExecutionPolicy, META_OPS, is_meta_op};
/// GPT-family delegate tool descriptions append this instruction for spawned subagents.
pub const SUBAGENT_CONTEXT_NOTE: &str = " Subagents receive no shared memory or context from the caller: the task prompt you pass is their entire world. Include the goal, context, constraints, and expected output.";
pub use prompt::{
    AvailableAgent, AvailableSkill, CatalogBuildInput, ModelFamily, PromptCompositionError,
    SystemPromptCatalog, SystemPromptCatalogError, TriggerSource, build_catalog,
};
pub use rules::{ProjectTrust, RulesSession, RulesSettings, RulesSource};
pub use run::{
    AgentInspection, AgentSummary, IntakeKind, ParseRunIdError, PromptOrigin, ReviewBasis,
    RunConfig, RunContextUsage, RunId, RunPurpose, WaitingObservation, WorkspaceInspection,
};
pub use run_store::{RunStore, RunStoreOpenError};
pub use runtime::{
    AgentRuntime, AnswerQuestionError, ChatResumeObservation, ColdComponentRejection,
    ColdRestartAdoptionError, ColdRestartBoot, CurrentRecoveryAuthority, EvaluationGroupWatch,
    FollowUpStatus, FollowUpWithdrawalError, GroupAnswerOutcome, HostCompletedOutput, HostSkill,
    PausedRecoveryComponent, ProjectModelPeek, ProjectModelResolver, ProjectSlugResolver,
    RecoveryClaimHandle, RecoveryCleanupHandle, RecoveryCleanupState, RecoveryModels, RunWait,
    SandboxFactory, WeakAgentRuntime, WorkspaceMounts, production_executor,
    production_executor_with_config, production_executor_with_host_tools,
    production_executor_with_prepared_sandbox,
    production_executor_with_prepared_sandbox_and_ledger,
};
pub use runtime::{
    RestartAdoptionError, RestartAdoptionFailure, RestartCaptureSession, RestartPreflight,
    RestartRecipeDiagnosticMember, RestartRecipeMember, RestartRecipeObservation,
};
pub use skill::{
    SkillDiagnostic, SkillEntry, SkillFrontmatter, SkillLoadError, SkillRegistry,
    SkillResourceError, SkillScope, SkillValidationError, default_skill_dirs, discover_skills,
    parse_and_validate, read_skill_resource, split_frontmatter,
};
pub use skill_source::{SkillCatalogSource, SourceSnapshot};
pub use state::{InterruptKind, RunInterrupt, RunState, StopScope, is_valid_transition};

mod continuity;

#[cfg(feature = "recovery-test-support")]
pub use runtime::{RecoveryActivationBoundary, TerminalTailLease};

/// Pure compiled standard-tool metadata, without a runtime/executor or side effects.
pub fn compiled_standard_tool_catalog() -> Vec<providers::ToolSpec> {
    tools::compiled_catalog::standard_tools()
        .into_iter()
        .map(|s| {
            providers::ToolSpec {
                description_overridden: false,
                codex_nullable_closed_v1: false,
                name: s.name,
                description: s.description,
                input_schema: s.input_schema,
            }
            .with_codex_nullable_closed_mark()
        })
        .collect()
}
#[doc(hidden)]
pub use prompt::model_preset::{FrozenModelSystem, InitialPromptSelection, ModelPresetSource};

#[cfg(test)]
mod codex_nullable_catalog_tests;
#[cfg(test)]
mod golden;
#[cfg(test)]
mod intake_parity_tests;
#[cfg(test)]
mod sdk_test_support;

#[cfg(test)]
use config::types::provider as corpus_defaults;
#[cfg(test)]
#[path = "../../config/shared-test-support/model_id_corpus.rs"]
mod model_id_corpus;
