//! AgentRun の登録と公開操作を提供するランタイム表層。

mod admission;
mod artifacts;
mod browser_observation;
mod cancellation;
pub use browser_observation::{BrowserExecutionObservation, BrowserExecutionReader};
#[cfg(feature = "recovery-test-support")]
mod restart_test_support;
#[cfg(test)]
pub(crate) use cancellation::HookPoint;
pub(crate) use cancellation::{ExecutionControl, PublicationToken};
#[cfg(feature = "recovery-test-support")]
pub use restart_test_support::TerminalTailLease;
mod chat_restore;
pub use chat_restore::ChatResumeObservation;
mod child_renewal;
mod clean_stop;
mod cold_restart;
pub use cold_restart::{ColdRestartAdoptionError, ColdRestartBoot};
mod completion_relay;
use completion_relay::CompletionRelay;
pub(crate) use completion_relay::{ForegroundCompletion, TerminalSnapshot};
/// Stable filter key for release diagnostics with fixed reason categories.
pub const RELEASE_RUN_LOG_TARGET: &str = "runtime::completion_relay::release_run";
mod disposal_authority;
mod disposal_support;
mod follow_up_recovery;
pub mod graph_observation;
mod held_messages;
mod host_prompt;
mod recovery_activation;
mod recovery_control;
pub use disposal_authority::DisposalAuthority;
pub use recovery_control::{
    ActivatedReservation, ActivationFailure, ActivationReservation, ActivationReservationProblem,
    AutomaticActivationReservation, ManualActivationReservation,
};
pub mod recovery_disposal;
#[cfg(any(test, feature = "recovery-test-support"))]
mod recovery_fixture;
mod recovery_graph;
mod restart_handoff;
mod restart_transaction;
mod restored_catalog;
pub(crate) use host_prompt::HostPrompt;
pub use host_prompt::HostSkill;
#[cfg(feature = "recovery-test-support")]
pub use recovery_activation::RecoveryActivationBoundary;
pub use recovery_activation::{
    ColdComponentRejection, CurrentRecoveryAuthority, PausedRecoveryComponent, RecoveryClaimHandle,
    RecoveryCleanupHandle, RecoveryCleanupState, RecoveryModels,
};
pub use restart_handoff::PlannedToolSchemaBoundary;
pub(crate) use restart_handoff::tools_differ_on_the_wire;
pub use restart_transaction::{
    RestartAdoptionError, RestartAdoptionFailure, RestartCaptureSession, RestartPreflight,
    RestartRecipeDiagnosticMember, RestartRecipeMember, RestartRecipeObservation,
};
mod nested_orchestrator;
pub(crate) mod output;
pub use output::HostCompletedOutput;
pub(crate) use output::{plan_ended, plan_status};
mod project;
pub(crate) mod questions;
pub(crate) mod saved_children;
use saved_children::RunRegistry;
mod candidate_leads;
pub(crate) mod evaluation_waits;
mod saved_compaction;
mod wait_sources;
pub use evaluation_waits::EvaluationGroupWatch;
pub use project::{ProjectModelPeek, ProjectModelResolver, ProjectSlugResolver};
pub use questions::{AnswerQuestionError, GroupAnswerOutcome, RunWait};
#[cfg(test)]
mod handoff_tests;
mod restore_delivery;
use restore_delivery::is_live;
mod run_panic;
mod shell_handle_restore;
use chat_restore::RunContinuation;
pub(crate) use chat_restore::SnapshotReservation;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, Weak};
#[cfg(test)]
use std::time::Duration;

use agents::Role;
use event_bus::{
    AgentMessage, AgentMessageEvent, AgentMessageKind, AgentRunPhase, DeliveryDisposition, Event,
    EventBus, EventKind, FaultEvent, LifecycleEvent,
};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tools::ToolExecutor;

use crate::agent_loop::{LoopChannels, LoopShared, RunHandoff, RunTask, run_agent};
use crate::compaction::policy::CompactionSettings;
use crate::entry_routing::EntryRouter;
use crate::escalation::{EscalationMemo, EscalationSettings};
use crate::mailbox::{PushError, RunMailbox};
use crate::prompt::{
    CatalogBuildInput, PromptCompositionError, SystemPromptCatalog, build_catalog,
};
use crate::quiesce::dispatch::DispatchGuard;
use crate::rules::RulesSource;
use crate::run::{RunConfig, WorkspaceInspection};

use crate::skill::{SkillRegistry, SkillScope, discover_skills};
use crate::skill_source::SkillCatalogSource;
use crate::state::{RunInterrupt, StopScope};
use crate::{AgentInspection, AgentModel, AgentSummary, ExecutionPolicy, RunId, RuntimeError};

/// Published together so a loop cannot combine policy and metadata from
/// different settings saves. Existing loops own the snapshot they captured.
#[derive(Clone, Default)]
pub(crate) struct ModelSettings {
    tool_descriptions: config::model_tool_descriptions::ModelToolDescriptions,
    compaction: Option<CompactionSettings>,
    resolution: Option<Arc<crate::model_resolve::ModelResolution>>,
}

impl ModelSettings {
    /// The compaction settings a run starts with, and whether the lookups that complete them
    /// (the model catalog, the providers' own limits) were already made. They are applied only
    /// when they were; this never starts one, so a read of it has no cost.
    pub(crate) fn compaction_snapshot(&self) -> (CompactionSettings, bool) {
        let mut settings = self.compaction.clone().unwrap_or_default();
        let resolved = self
            .resolution
            .as_ref()
            .is_none_or(|resolution| resolution.apply_if_resolved(&mut settings));
        (settings, resolved)
    }
}

#[cfg(test)]
mod model_settings_tests;

#[cfg(test)]
mod host_input_tests;
#[cfg(test)]
mod root_only_orchestrator_tests;
#[cfg(test)]
mod sdk_followup_tests;
#[cfg(test)]
mod snapshot_conflict_tests;
pub(crate) mod user_inbox;
use user_inbox::UserInbox;
pub use user_inbox::{FollowUpStatus, FollowUpWithdrawalError};

const INBOX_CAPACITY: usize = 32;

/// Test hook of the final registration check; see
/// [`AgentRuntime::set_registration_check_hook_for_test`].
#[cfg(any(test, feature = "test-support"))]
pub type RegistrationCheckHook = Arc<dyn Fn(RunId) -> Option<RuntimeError> + Send + Sync>;

struct RunAdmission {
    run: RunId,
    execution: Arc<ExecutionControl>,
}

/// Tokio タスクとして AgentRun を実行するランタイム。
///
/// 呼び出し側は [`AgentRuntime::new`] に渡した同一の `Arc<EventBus>` を共有することで
/// ライフサイクルを観測する。run タスクは内部状態への `Weak` のみを保持するため循環
/// 参照は作らない。`AgentRuntime` の drop は実行中タスクを abort せず、run は正常終了
/// または明示的な [`AgentRuntime::cancel`] まで継続する。
#[derive(Clone)]
pub struct AgentRuntime {
    pub(crate) shared: Arc<Shared>,
}

/// See [`AgentRuntime::downgrade`].
#[derive(Clone)]
pub struct WeakAgentRuntime(Weak<Shared>);

/// A host send held between its channel permit and its persistence, for tests.
#[doc(hidden)]
#[cfg(any(test, feature = "idle-test-support"))]
pub struct HostSendPause {
    /// Receives once the send is held.
    pub reached: std::sync::mpsc::Receiver<()>,
    /// Lets the send continue.
    pub resume: std::sync::mpsc::Sender<()>,
}

impl WeakAgentRuntime {
    pub fn upgrade(&self) -> Option<AgentRuntime> {
        AgentRuntime::from_weak(&self.0)
    }
}

type LearningRunReceivers = Mutex<HashMap<RunId, watch::Receiver<Option<Result<(), String>>>>>;

pub(crate) struct Shared {
    pub(crate) retention_gate: Arc<crate::thread_retention::gate::RetentionGate>,
    pub(crate) quiesce: crate::quiesce::Coordinator,
    pub(crate) dispatch_tails: Arc<crate::quiesce::dispatch::DispatchTails>,
    pub(crate) stop_boundary: OnceLock<Arc<dyn crate::quiesce::StopBoundary>>,
    /// Where bound runs execute their environment tools. Nothing in the product sets it.
    #[cfg(unix)]
    pub(crate) cloud_execution: OnceLock<crate::cloud_exec::CloudExecution>,
    pub(crate) thread_goals: Mutex<crate::thread_goals::ThreadGoals>,
    pub(crate) plan_authority: crate::conversation_plan::AuthorityGates,
    pub(crate) plan_links: crate::conversation_plan::link::PlanLinks,
    /// Pull request tracking (ADR 0043), once the host started it.
    pub(crate) pull_requests: OnceLock<crate::pull_requests::PullRequestService>,
    /// Frozen request context per run for `/btw` side questions.
    pub(crate) btw: crate::btw::BtwRegistry,
    pub(crate) restart_shell_executors: Mutex<HashMap<RunId, Weak<ToolExecutor>>>,
    pub(crate) question_version: watch::Sender<u64>,
    pub(crate) evaluation_waits: evaluation_waits::EvaluationWaits,
    pub(crate) turn_version: watch::Sender<u64>,
    pub(crate) lesson_staging: Mutex<crate::learning::LearningStaging>,
    admissions: admission::Admissions,
    lane_admissions: admission::LaneAdmissions,
    #[cfg(test)]
    pub(crate) admission_registration_hook: Mutex<Option<admission::RegistrationHook>>,
    #[cfg(any(test, feature = "test-support"))]
    registration_check_hook: Mutex<Option<RegistrationCheckHook>>,
    #[cfg(any(test, feature = "test-support"))]
    wake_capture_for_test: Mutex<Option<(bool, usize)>>,
    spawn_intents: Mutex<HashMap<RunId, cancellation::SpawnIntent>>,
    #[cfg(test)]
    execution_hooks: cancellation::TestHooks,
    /// What each published end knew of its terminal snapshot.
    #[cfg(test)]
    terminal_snapshots: Mutex<Vec<(RunId, TerminalSnapshot)>>,
    /// Stop and chat renewal serialize per run, not behind other chats' storage work.
    stop_restore_gates: Mutex<HashMap<RunId, Weak<Mutex<()>>>>,
    saved_compactions: Mutex<HashSet<RunId>>,
    /// Runs the operator stopped. Neither agent messages nor answers continue them
    /// until the operator resumes their thread root, which lifts the whole tree.
    pub(crate) operator_stops: Mutex<HashSet<RunId>>,
    /// Monotonic receipt IDs, including same-run-ID restores and idle turns.
    next_completion_generation: AtomicU64,
    /// Messages for finished or stopped runs, released when the run is registered again.
    pub(crate) held_messages: Mutex<HashMap<RunId, Vec<crate::mailbox::QueuedMessage>>>,
    /// Automatic wakes per conversation root since the last user input.
    pub(crate) auto_wakes: Mutex<HashMap<RunId, u32>>,
    pub(crate) wake_reset_generations: Mutex<HashMap<RunId, u64>>,
    pub(crate) question_delivery: Mutex<questions::delivery::QuestionDelivery>,
    pub(crate) producers: crate::producer::ProducerGate,
    /// Learning pipelines start behind this gate. Pausing it stops only new learning
    /// pipelines (their jobs stay `Pending`), never lanes or chats, which use `producers`.
    pub(crate) learning_gate: crate::producer::ProducerGate,
    pub(crate) learning_origin: OnceLock<storage::learning_jobs::LearningOrigin>,
    pub(crate) learning: OnceLock<crate::memory_queue::LearningSettings>,
    pub(crate) self_improvement: OnceLock<crate::self_improvement::ImprovementSettings>,
    pub(crate) self_improvement_task: OnceLock<crate::self_improvement::lifecycle::ObserverTask>,
    pub(crate) learning_runs: LearningRunReceivers,
    pub(crate) learning_sources: Mutex<HashMap<RunId, String>>,
    pub(crate) learning_jobs_changed: watch::Sender<u64>,
    pub(crate) boundary: crate::learning_boundary::BoundaryState,
    pub(crate) input_adoption_changed: Arc<tokio::sync::Notify>,
    pub(crate) learning_executions: crate::learning_suspend::LearningExecutions,
    pub(crate) bus: Arc<EventBus>,
    pub(crate) executor: Mutex<Arc<ToolExecutor>>,
    pub(crate) artifacts: OnceLock<Arc<crate::artifacts::ArtifactStore>>,
    pub(crate) artifact_pages: OnceLock<Arc<dyn crate::artifacts::ArtifactPages>>,
    pub(crate) model: Arc<dyn AgentModel>,
    pub(crate) system_prompts: OnceLock<Arc<SystemPromptCatalog>>,
    pub(crate) mcp_service: OnceLock<Arc<dyn crate::mcp::McpRunService>>,
    /// Text that opens every run's system message, ahead of the catalog.
    pub(crate) system_prompt_preamble: OnceLock<String>,
    pub(crate) skills: OnceLock<Arc<SkillRegistry>>,
    pub(crate) skill_source: OnceLock<Arc<SkillCatalogSource>>,
    pub(crate) rules: Mutex<Option<Arc<RulesSource>>>,
    pub(crate) model_settings: RwLock<Arc<ModelSettings>>,
    budget: OnceLock<crate::budget_tracker::BudgetSettings>,
    pub(crate) run_store: OnceLock<crate::RunStore>,
    /// The registry that counts the model requests of this core, whose waits `list_agents`
    /// shows. Set by the composition root that shares it; unset leaves the model to answer.
    pub(crate) provider_capacity: OnceLock<crate::ProviderCapacity>,
    pub(crate) lanes: crate::lanes::LaneRuntime,
    /// Existing root writer authority and retention binding used by scratch disposal.
    pub(super) disposal_context: OnceLock<disposal_authority::DisposalContext>,
    /// Test-injected uncollected-lane creation threshold; unset is the default.
    pub(crate) uncollected_lane_open_limit: OnceLock<u32>,
    pub(crate) comment_checker: OnceLock<config::CommentCheckerConfig>,
    pub(crate) orchestration: OnceLock<config::OrchestrationConfig>,
    pub(crate) web_tools_enabled: AtomicBool,
    /// `[tools.run_js]` (ADR 0039): whether `run_js` is offered and its limits.
    pub(crate) run_js: Mutex<config::RunJsConfig>,
    pub(crate) sandbox_escalation: Arc<crate::sandbox_settings::ReviewSettings>,
    pub(crate) thread_replay_web_fetch_review: OnceLock<()>,
    /// Variables added to every shell command, including run-built executors'.
    pub(crate) shell_environment: OnceLock<Vec<(String, String)>>,
    pub(crate) shell_cpu_budget: OnceLock<crate::sandbox_settings::ShellCpuBinding>,
    pub(crate) sandbox_root: Mutex<Option<PathBuf>>,
    pub(crate) thread_scratch: Mutex<Option<Arc<crate::scratch::ThreadScratch>>>,
    /// Threads and runs deleted by retention, set once after the startup phase.
    pub(crate) tombstones: OnceLock<crate::thread_retention::TombstoneGuard>,
    pub(crate) compaction_configured: AtomicBool,
    pub(crate) idle_compaction: crate::idle_compaction::IdleShared,
    pub(crate) escalation_settings: OnceLock<EscalationSettings>,
    pub(crate) escalations: Mutex<HashMap<RunId, EscalationMemo>>,
    pub(crate) review_runs: Mutex<HashMap<RunId, crate::escalation_review::ReviewRunContext>>,
    /// Consecutive automatic review denials per run; see `escalation_review::DenialStreaks`.
    pub(crate) escalation_denials: crate::escalation_review::DenialStreaks,
    /// What each run's own `gh pr view` and `gh pr checks` calls showed, for a merge review.
    pub(crate) run_verifications: crate::escalation_review::RunVerifications,
    pub(crate) sandbox_factory: Option<Arc<dyn SandboxFactory>>,
    pub(crate) workspaces: Mutex<HashMap<RunId, WorkspaceInspection>>,
    /// Files runs know the contents of, to report another thread's changes to them.
    pub(crate) file_touch: Arc<crate::file_touch::FileTouchRegistry>,
    pub(crate) run_ids: crate::run_ids::RunIds,
    /// Project that root runs bind to when their config names none.
    pub(crate) active_project_root: Mutex<Option<PathBuf>>,
    pub(crate) projects: Mutex<HashMap<PathBuf, Arc<project::ProjectContext>>>,
    pub(crate) project_models: OnceLock<project::ProjectModelResolver>,
    pub(crate) project_model_peek: OnceLock<project::ProjectModelPeek>,
    pub(crate) project_slugs: OnceLock<project::ProjectSlugResolver>,
    /// The core's spawn ledger, once the host handed it over: the git reads of
    /// the runtime (thread start, lane verification, checkout lookup) register
    /// in it.
    pub(crate) spawn_ledger: OnceLock<sandbox::SpawnLedger>,
    /// Trust the host declared per canonical project root; undeclared roots keep the shared rules' trust.
    pub(crate) setup: OnceLock<(PathBuf, Arc<dyn crate::setup::SetupProposalSink>)>,
    pub(crate) discord_intake: OnceLock<Arc<dyn crate::discord_intake::DiscordIntakeAuthority>>,
    /// Intake runs whose admission is being checked right now: their thread already names
    /// them as its root, but they are neither registered nor saved yet.
    pub(crate) discord_intake_admitting: Mutex<Vec<RunId>>,
    pub(crate) github_intake: OnceLock<Arc<dyn crate::github_intake::GithubIntakeAuthority>>,
    pub(crate) discord_tools: OnceLock<Arc<dyn crate::discord_tools::DiscordToolSink>>,
    /// Declared by test builds only.
    pub(crate) github_delivery: OnceLock<Arc<dyn crate::github_delivery::GithubDeliverySink>>,
    pub(crate) setup_guide: OnceLock<Arc<dyn crate::setup::SetupGuideSource>>,
    pub(crate) project_trust: Mutex<HashMap<PathBuf, project::ProjectTrustEntry>>,
    /// Allowed directories per canonical project root; runs hold the same live list.
    pub(crate) allowed_directories: Mutex<HashMap<PathBuf, sandbox::LivePaths>>,
    /// Read-only directories per thread id (ADR 0051), read when a run builds its sandbox.
    pub(crate) thread_read_dirs: Mutex<HashMap<String, Vec<PathBuf>>>,
    next_message_id: AtomicU64,
    active_restart_capture: OnceLock<String>,
    planned_adoption: OnceLock<core_instance::InheritedHandoffProof>,
    cold_adoption: OnceLock<cold_restart::AdoptedCleanStop>,
    /// The build this process was started as, once a clean cold boot proof of it passed its
    /// checks (see `prepare_clean_cold_boot`). A planned handoff names its own successor build.
    boot_build: OnceLock<String>,
    graph_observer: OnceLock<Arc<dyn graph_observation::GraphObserver>>,
    graph_reservations: Mutex<recovery_control::GraphReservations>,
    #[cfg(any(test, feature = "recovery-test-support"))]
    restart_builtin_catalog_fixture: OnceLock<Vec<providers::ToolSpec>>,
    /// A `run_js` worker launcher for the executors this runtime builds for sandboxed runs
    /// (tests cannot start the production worker). Absent in every shipped build.
    #[cfg(feature = "recovery-test-support")]
    pub(crate) run_js_launcher_fixture: OnceLock<::tools::tools::run_js::WorkerLauncher>,
    recovery_message_ids_safe: AtomicBool,
    /// Identity of this runtime instance (one process). A saved cache observation written under
    /// another identity proves the run was restored by a different process.
    pub(crate) boot_id: String,
    /// Runs whose restart tool evidence (planned handoff or cold start) was consumed in this
    /// process, with what that restart changed. Cache observation only.
    pub(crate) handoff_tool_runs:
        Mutex<std::collections::BTreeMap<RunId, providers::sdk_boundary::RestartFact>>,
    /// The restart each run was activated by in this process, until the run's first loop takes
    /// it for the Claude Agent SDK boundary. Keyed to the activation's incarnation.
    pub(crate) sdk_restarts: Mutex<crate::sdk_boundary::ActivatedRestarts>,
    #[cfg(feature = "recovery-test-support")]
    recovery_probe: OnceLock<recovery_activation::RecoveryActivationProbe>,
    #[cfg(feature = "recovery-test-support")]
    terminal_probe: OnceLock<restart_test_support::TerminalProbe>,
    /// Completed attempts to wake each finished subagent for its held messages.
    #[cfg(feature = "recovery-test-support")]
    subagent_wakes: watch::Sender<std::collections::BTreeMap<RunId, usize>>,
    next_reference_token: AtomicU64,
    pub(crate) runs: Mutex<RunRegistry>,
    sent: Mutex<HashMap<String, SentRecord>>,
}

impl Shared {
    pub(crate) fn rules(&self) -> Option<Arc<RulesSource>> {
        self.rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// run の sandbox を構築するための mount policy 入力。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceMounts {
    /// run が作業するプロジェクトルート。
    pub workspace_root: PathBuf,
    /// 読み取り専用で公開する path。
    pub ro_binds: Vec<PathBuf>,
    /// Run-start identities for thread entries in `ro_binds`; ordinary binds stay live.
    pub thread_ro_identities: Vec<sandbox::ThreadReadDirectory>,
    pub attachment_directories: Vec<sandbox::ThreadReadDirectory>,
    /// 読み書き可能で公開する path。
    pub rw_binds: Vec<PathBuf>,
    /// shell の `TMPDIR`。`None` なら sandbox ごとの一時領域を使う。
    pub scratch: Option<PathBuf>,
    /// The project's allowed directories, read again on every command, with this run's access.
    pub allowed: Option<sandbox::AllowedRegions>,
    /// The scratch is the only writable region; everything else is read-only and
    /// `rw_binds` are ignored (see [`sandbox::SandboxBoundary::scratch_only_writes`]).
    pub scratch_only_writes: bool,
    /// While on, `workspace_root` is read-only
    /// (see [`sandbox::SandboxBoundary::with_read_only_project`]).
    pub read_only_project: Option<sandbox::LiveFlag>,
}

impl WorkspaceMounts {
    /// A run in the project root without extra mounts.
    pub fn shared(workspace_root: PathBuf) -> Self {
        Self {
            workspace_root,
            ro_binds: Vec::new(),
            thread_ro_identities: Vec::new(),
            attachment_directories: Vec::new(),
            rw_binds: Vec::new(),
            scratch: None,
            allowed: None,
            scratch_only_writes: false,
            read_only_project: None,
        }
    }
}

/// run ごとの sandbox 構築境界。
pub trait SandboxFactory: Send + Sync {
    /// policy と mount set から sandbox を構築する。
    ///
    /// # Errors
    /// sandbox の検出または構成に失敗した場合に [`sandbox::SandboxError`] を返す。
    fn build(
        &self,
        policy: &ExecutionPolicy,
        mounts: &WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError>;
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum HostProvenance {
    FreshHostSubmission,
    PersistedHostSubmission { run_id: RunId },
}

pub(crate) struct ReviewSeed {
    provenance: HostProvenance,
    context: crate::escalation_review::ReviewRunContext,
}

/// An unconsumed assistant reply reference. Its token prevents consuming a newer reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReference {
    pub token: u64,
    pub context: String,
    pub reference_id: String,
    pub source_run_id: String,
    pub turn_end: usize,
    storage: ReferenceStorage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReferenceStorage {
    Ephemeral { created_at_ns: i64 },
    Durable,
}

impl PendingReference {
    fn evidence_context(&self) -> crate::escalation_review::ReferenceContext {
        crate::escalation_review::ReferenceContext {
            text: self.context.clone(),
            source_run_id: self.source_run_id.clone(),
            turn_end: self.turn_end,
        }
    }

    fn annotate(&self, row: &mut storage::ReviewEvidenceRow) {
        use sha2::{Digest, Sha256};
        row.reference_kind = Some("assistant_turn".into());
        let reference =
            serde_json::to_string(&self.evidence_context()).expect("reference serializes");
        row.id = format!("{:x}", Sha256::digest(format!("{}|{reference}", row.id)));
        row.reference_context = Some(reference);
    }
}

// Candidates own execution channels without being visible in runs/admissions.
// A recovery activation builds every member before publishing any of them.
struct PreparedRunCandidate {
    task: RunTask,
    channels: LoopChannels,
    entry: RunEntry,
    start_capture: Option<(String, std::path::PathBuf)>,
    prompt_origin: Option<crate::PromptOrigin>,
    review_run: crate::escalation_review::ReviewRunContext,
}

#[derive(Default)]
struct RunReturn {
    learning: Option<Arc<crate::learning_suspend::LearningExecution>>,
    dispatch: Option<DispatchGuard>,
}

pub(crate) struct RunEntry {
    pub(crate) role: Role,
    name: String,
    model: String,
    pub(crate) config: RunConfig,
    pub(crate) parent: Option<RunId>,
    escalated_from: Option<RunId>,
    /// The conversation this run belongs to, fixed when it was registered: from the trusted
    /// root binding, else inherited from its parent, so a run keeps the thread whose review
    /// settings judge it after a hand-off has removed the live binding.
    pub(crate) review_thread: Option<String>,
    /// Whether the entry's current output comes from this process: true for a new start (or a
    /// same-ID re-registration with a new input after one), false for a restored or hand-off
    /// registration. Never persisted; used to keep old outputs out of final-review evidence.
    pub(crate) review_source_current: bool,
    completion_relay: CompletionRelay,
    completion_notice: Arc<crate::mailbox::CompletionNotice>,
    terminal_reason: Option<String>,
    idle_turn: Option<output::IdleTurn>,
    /// The observed typed cause of the current `Waiting`. Meaningful only while the phase is
    /// `Waiting` (`list_agents` gates on it) and never carried over a re-registration.
    pub(crate) waiting: Option<crate::run::WaitingObservation>,
    phase_tx: watch::Sender<AgentRunPhase>,
    pub(crate) phase_rx: watch::Receiver<AgentRunPhase>,
    pub(crate) message_count_rx: watch::Receiver<usize>,
    inbox_tx: mpsc::Sender<crate::runtime::user_inbox::UserInput>,
    user_inbox: Arc<UserInbox>,
    pending_reference: Arc<Mutex<Option<PendingReference>>>,
    execution: Arc<ExecutionControl>,
    compact_tx: watch::Sender<u64>,
    model_preference_tx: watch::Sender<Option<crate::ModelPreference>>,
    /// run の最終 assistant テキスト (loop 側 result_tx と対になる観測口)。
    result_rx: watch::Receiver<Option<String>>,
    /// 実行中の圧縮を loop 側と共有するフラグ (compact() の in-flight 拒否判定用)。
    compaction_busy: Arc<AtomicBool>,
    pub(crate) mailbox: Arc<RunMailbox>,
    archived_waiting: Option<storage::recovery::restart::ArchivedWaitingReceipt>,
    _join: Option<JoinHandle<()>>,
}

type MessageDelivery = (String, AgentMessage, DeliveryDisposition);

struct SentRecord {
    sender: RunId,
    recipient: RunId,
}

impl RunEntry {
    /// Replaces the entry's current phase and completed output, as a finished run leaves them.
    #[cfg(test)]
    pub(crate) fn set_completed_for_test(&mut self, phase: AgentRunPhase, output: Option<String>) {
        self.phase_tx.send_replace(phase);
        let (_, rx) = watch::channel(output);
        self.result_rx = rx;
        self.idle_turn = None;
    }

    #[cfg(test)]
    pub(crate) fn set_phase_for_test(&mut self, phase: AgentRunPhase) {
        self.phase_tx.send_replace(phase);
    }

    /// Replaces the completion generation without touching the output or its `output_ref`.
    #[cfg(test)]
    pub(crate) fn set_completion_generation_for_test(&mut self, generation: u64) {
        let recipient = self.completion_notice.recipient;
        let child = self.completion_notice.child;
        self.completion_notice =
            crate::mailbox::CompletionNotice::new(recipient, child, generation);
    }
}

impl AgentRuntime {
    pub(crate) fn lane_compaction_busy(&self, run: RunId) -> bool {
        lock_runs(&self.shared.runs)
            .get(&run)
            .is_some_and(|entry| entry.compaction_busy.load(Ordering::Acquire))
    }
    pub(crate) fn review_error(run_id: RunId, reason: impl ToString) -> RuntimeError {
        RuntimeError::ReviewEvidence {
            run_id: run_id.to_string(),
            reason: reason.to_string(),
        }
    }

    /// Store a new reference and issue a fresh token while holding the same mutex.
    pub fn capture_pending_reference(
        &self,
        run_id: RunId,
        context: String,
    ) -> Result<u64, RuntimeError> {
        self.capture_pending_reference_at(run_id, context, 0)
    }

    pub(crate) fn capture_pending_reference_at(
        &self,
        run_id: RunId,
        context: String,
        turn_end: usize,
    ) -> Result<u64, RuntimeError> {
        let entry = self.entry(run_id)?;
        let mut pending = entry
            .pending_reference
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let token = self
            .shared
            .next_reference_token
            .fetch_add(1, Ordering::Relaxed);
        let created_at_ns = crate::run_store::review_time_ns();
        let reference_id = format!("assistant:{run_id}:{created_at_ns}:{token}");
        let store = self.shared.run_store.get();
        if let Some(store) = store {
            let saved = (|| {
                if let Some(previous) = pending.as_ref()
                    && store
                        .handle
                        .assistant_reference(&previous.reference_id)?
                        .is_some_and(|row| !row.consumed)
                {
                    store
                        .handle
                        .append_review_evidence_with_reference_consumption(
                            &[],
                            &[],
                            Some(&previous.reference_id),
                        )?;
                }
                store
                    .handle
                    .save_assistant_reference(&storage::AssistantReferenceRow {
                        reference_id: reference_id.clone(),
                        source_run_id: run_id.to_string(),
                        turn_end,
                        text: context.clone(),
                        consumed: false,
                        created_at_ns,
                    })
            })();
            if let Err(error) = saved {
                *pending = None;
                drop(pending);
                drop(entry);
                if let Some(review) = self
                    .shared
                    .review_runs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&run_id)
                {
                    review.mark_unsynced();
                }
                return Err(Self::review_error(run_id, error));
            }
        }
        *pending = Some(PendingReference {
            token,
            context,
            reference_id,
            source_run_id: run_id.to_string(),
            turn_end,
            storage: if store.is_some() {
                ReferenceStorage::Durable
            } else {
                ReferenceStorage::Ephemeral { created_at_ns }
            },
        });
        Ok(token)
    }

    fn resolve_pending_reference(
        &self,
        id: Option<&str>,
    ) -> Result<Option<PendingReference>, RuntimeError> {
        let (Some(id), Some(store)) = (id, self.shared.run_store.get()) else {
            return Ok(None);
        };
        let row =
            store
                .handle
                .assistant_reference(id)
                .map_err(|error| RuntimeError::ReviewEvidence {
                    run_id: id.into(),
                    reason: error.to_string(),
                })?;
        let row = row.ok_or_else(|| RuntimeError::ReviewEvidence {
            run_id: id.into(),
            reason: "assistant reference is missing".into(),
        })?;
        Ok((!row.consumed).then(|| PendingReference {
            token: self
                .shared
                .next_reference_token
                .fetch_add(1, Ordering::Relaxed),
            context: row.text,
            reference_id: row.reference_id,
            source_run_id: row.source_run_id,
            turn_end: row.turn_end,
            storage: ReferenceStorage::Durable,
        }))
    }

    /// A mismatching token leaves the newer reference unconsumed.
    pub fn take_pending_reference(
        &self,
        run_id: RunId,
        token: u64,
    ) -> Result<Option<PendingReference>, RuntimeError> {
        let entry = self.entry(run_id)?;
        let mut pending = entry
            .pending_reference
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(
            if pending
                .as_ref()
                .is_some_and(|pending| pending.token == token)
            {
                if let Some(store) = self.shared.run_store.get() {
                    let id = &pending.as_ref().expect("matched token").reference_id;
                    if store
                        .handle
                        .assistant_reference(id)
                        .map_err(|error| Self::review_error(run_id, error))?
                        .is_some_and(|row| !row.consumed)
                    {
                        store
                            .handle
                            .append_review_evidence_with_reference_consumption(&[], &[], Some(id))
                            .map_err(|error| Self::review_error(run_id, error))?;
                    }
                }
                pending.take()
            } else {
                None
            },
        )
    }

    pub fn peek_pending_reference(
        &self,
        run_id: RunId,
    ) -> Result<Option<PendingReference>, RuntimeError> {
        let entry = self.entry(run_id)?;
        let pending = entry
            .pending_reference
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(pending.clone())
    }

    /// Materialize under the map fence and reuse an existing lineage's shared Arc.
    /// Promote a runtime-only capture before referring to it from durable state.
    pub(crate) fn persist_pending_reference(
        &self,
        run_id: RunId,
    ) -> Result<Option<PendingReference>, RuntimeError> {
        let entry = self.entry(run_id)?;
        let mut pending = entry
            .pending_reference
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let (Some(reference), Some(store)) = (pending.as_mut(), self.shared.run_store.get())
            && let ReferenceStorage::Ephemeral { created_at_ns } = reference.storage
        {
            store
                .handle
                .save_assistant_reference(&storage::AssistantReferenceRow {
                    reference_id: reference.reference_id.clone(),
                    source_run_id: reference.source_run_id.clone(),
                    turn_end: reference.turn_end,
                    text: reference.context.clone(),
                    consumed: false,
                    created_at_ns,
                })
                .map_err(|error| Self::review_error(run_id, error))?;
            // A later evidence failure must not make this row eligible for recreation.
            reference.storage = ReferenceStorage::Durable;
        }
        Ok(pending.clone())
    }

    fn materialize_review_locked(
        &self,
        store: &crate::RunStore,
        run_id: RunId,
        runs: &mut HashMap<RunId, crate::escalation_review::ReviewRunContext>,
    ) -> Result<crate::escalation_review::ReviewRunContext, RuntimeError> {
        let mut review =
            crate::run_store::materialize_review_context(store, run_id).map_err(|error| {
                if let Some(run) = runs.get(&run_id) {
                    run.mark_unsynced();
                }
                Self::review_error(run_id, error)
            })?;
        // Skills are not stored in the evidence graph; the replaced entry keeps them.
        if let Some(previous) = runs.get(&run_id) {
            review.loaded_skills = previous.loaded_skills.clone();
        }
        let (review, resync) = Self::share_review_locked(store, review, runs);
        resync.map_err(|error| Self::review_error(run_id, error))?;
        Ok(review)
    }

    /// Binds `review` to the requests of a live run of the same root, resyncing them from
    /// storage over the union of every lineage sharing them. The shared requests are kept
    /// (never replaced) even when the resync fails: they are then unsynced for every holder,
    /// so the caller that keeps `review` does not end up with an independent synced copy.
    /// The caller holds `review_runs`.
    fn share_review_locked(
        store: &crate::RunStore,
        mut review: crate::escalation_review::ReviewRunContext,
        runs: &HashMap<RunId, crate::escalation_review::ReviewRunContext>,
    ) -> (
        crate::escalation_review::ReviewRunContext,
        Result<(), storage::StorageError>,
    ) {
        let Some(existing) = runs
            .values()
            .find(|run| run.root_run_id == review.root_run_id)
        else {
            return (review, Ok(()));
        };
        let mut lineage = review.lineage_run_ids.clone();
        for run in runs
            .values()
            .filter(|run| Arc::ptr_eq(&run.user_requests, &existing.user_requests))
        {
            lineage.extend(run.lineage_run_ids.clone());
        }
        lineage.sort();
        lineage.dedup();
        let resync = crate::run_store::resync_review_context(store, existing, &lineage);
        review.user_requests = existing.user_requests.clone();
        (review, resync)
    }

    /// Gives a restored delegated child the review context its saved lineage proves (#1538).
    /// A restore registers the run without one, and nothing else builds it before the child's
    /// first escalation request, which Auto review would refuse before reaching the model.
    ///
    /// Only the stored graph is evidence: the child needs a saved edge to the parent it was
    /// restored under and the graph must have a unique root. Otherwise no entry is made and
    /// review keeps refusing. A child that already has an entry is left as it is. Failure
    /// never stops the child; it only stays without review context.
    pub(crate) fn prepare_restored_child_review(&self, run_id: RunId, parent: RunId) {
        let Some(store) = self.shared.run_store.get() else {
            return;
        };
        let mut runs = self
            .shared
            .review_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if runs.contains_key(&run_id) {
            return;
        }
        let child = run_id.to_string();
        let saved_parent = store.review_lineage_edges(&child).map(|edges| {
            edges
                .iter()
                .any(|edge| edge.parent_run_id == parent.to_string())
        });
        let built = match saved_parent {
            Ok(true) => crate::run_store::materialize_review_context(store, run_id)
                .map(|review| Self::share_review_locked(store, review, &runs)),
            Ok(false) => Err(storage::StorageError::Serialization(
                "restored run has no saved review edge to its parent".into(),
            )),
            Err(error) => Err(error),
        };
        match built {
            Ok((review, resync)) => {
                if let Err(error) = resync {
                    tracing::warn!(%run_id, %error, "restored run review evidence could not be resynchronized");
                }
                runs.insert(run_id, review);
            }
            Err(error) => {
                tracing::warn!(%run_id, %error, "restored run review context could not be established");
            }
        }
    }

    fn record_host_input(
        &self,
        run_id: RunId,
        host: &HostPrompt,
        reference: Option<&PendingReference>,
        prompt_id: &str,
    ) -> Result<(), RuntimeError> {
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| Self::review_error(run_id, "storage is not configured"))?;
        let mut runs = self
            .shared
            .review_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let review = match runs.get(&run_id) {
            Some(run) if run.stamp().synced => run.clone(),
            _ => {
                let review = self.materialize_review_locked(store, run_id, &mut runs)?;
                runs.insert(run_id, review.clone());
                review
            }
        };
        let mut row = crate::run_store::evidence_row_with_attachments(
            &review.root_run_id,
            &run_id.to_string(),
            "host_chat",
            &host.typed,
            host.attachments.clone(),
        );
        if let Some(reference) = reference {
            row.reference_kind = Some("assistant_turn".into());
            row.reference_context = Some(
                serde_json::to_string(&reference.evidence_context())
                    .map_err(|error| Self::review_error(run_id, error))?,
            );
        }
        // Equal text responding to different assistant turns is distinct evidence.
        // Keep plain host input's key unchanged; references are non-authoritative.
        if let Some(reference) = &row.reference_context {
            use sha2::{Digest, Sha256};
            row.id = format!("{:x}", Sha256::digest(format!("{}|{reference}", row.id)));
        }
        let mut shared = review
            .user_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Evidence, approval consumption and the delivery receipt commit together:
        // a refused send leaves none of them.
        let now = crate::run_store::review_time_ns();
        let skipped_guards = store
            .handle
            .append_host_input_accepted(
                std::slice::from_ref(&row),
                &[],
                reference.map(|pending| pending.reference_id.as_str()),
                &storage::HostInputReceipt {
                    provenance: storage::HostInputProvenance::User,
                    prompt_id: prompt_id.into(),
                    run_id: run_id.to_string(),
                    root_run_id: review.root_run_id.clone(),
                    text: host.typed.clone(),
                    status: storage::HostInputStatus::Accepted,
                    reason: None,
                    accepted_at_ns: now,
                    status_at_ns: now,
                    evidence_id: Some(row.id.clone()),
                },
            )
            .map_err(|error| Self::review_error(run_id, error))?;
        shared.add_request(crate::run_store::request_from_evidence(row));
        drop(shared);
        drop(runs);
        if skipped_guards > 0
            && let Some(thread) = self.goal_thread(run_id)
        {
            self.announce_pr_guard_skips(Some(&run_id.to_string()), &thread, skipped_guards);
        }
        if let Err(error) = self.record_lane_user_intervention(run_id, prompt_id) {
            self.lane_delivery_diagnostic(
                Some(run_id),
                "lane_user_input_schedule_failed",
                &error.to_string(),
            );
        }
        Ok(())
    }

    pub fn set_default_cwd(&self, root: PathBuf) -> Result<(), RuntimeError> {
        if let Some(current) = self
            .shared
            .sandbox_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            *current = root.clone();
        }
        self.shared
            .executor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_default_cwd(root);
        Ok(())
    }

    /// Rebind every project-scoped input to `root` for runs started afterwards:
    /// the shell sandbox and cwd, project rules and repository skills. Running
    /// runs keep the root they started with.
    ///
    /// # Errors
    /// Propagates [`AgentRuntime::set_default_cwd`] failures.
    pub fn set_project_root(&self, root: PathBuf) -> Result<(), RuntimeError> {
        self.set_default_cwd(root.clone())?;
        *self
            .shared
            .active_project_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(root.clone());
        {
            let mut rules = self
                .shared
                .rules
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(current) = rules.as_ref() {
                *rules = Some(Arc::new(current.with_project_root(Some(root.clone()))));
            }
        }
        if let Some(source) = self.shared.skill_source.get() {
            source.set_repo_root(&root);
        }
        Ok(())
    }

    pub(crate) fn from_weak(shared: &Weak<Shared>) -> Option<Self> {
        shared.upgrade().map(|shared| Self { shared })
    }

    /// A handle for hosts the runtime's own tools hold, which must not keep it alive.
    pub fn downgrade(&self) -> WeakAgentRuntime {
        WeakAgentRuntime(Arc::downgrade(&self.shared))
    }

    /// 共有イベントバス・ツール実行器・モデル境界からランタイムを生成する。
    pub fn new(
        bus: Arc<EventBus>,
        executor: Arc<ToolExecutor>,
        model: Arc<dyn AgentModel>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                retention_gate: crate::thread_retention::gate::RetentionGate::install(&bus),
                thread_goals: Mutex::new(crate::thread_goals::ThreadGoals::default()),
                plan_authority: crate::conversation_plan::AuthorityGates::default(),
                plan_links: crate::conversation_plan::link::PlanLinks::default(),
                pull_requests: OnceLock::new(),
                btw: crate::btw::BtwRegistry::default(),
                restart_shell_executors: Mutex::new(HashMap::new()),
                question_version: watch::channel(0).0,
                evaluation_waits: Default::default(),
                turn_version: watch::channel(0).0,
                lesson_staging: Mutex::new(crate::learning::LearningStaging::default()),
                quiesce: Default::default(),
                dispatch_tails: Arc::new(Default::default()),
                stop_boundary: OnceLock::new(),
                #[cfg(unix)]
                cloud_execution: OnceLock::new(),
                admissions: Mutex::new(HashMap::new()),
                lane_admissions: Default::default(),
                #[cfg(test)]
                admission_registration_hook: Mutex::new(None),
                #[cfg(any(test, feature = "test-support"))]
                registration_check_hook: Mutex::new(None),
                #[cfg(any(test, feature = "test-support"))]
                wake_capture_for_test: Mutex::new(None),
                spawn_intents: Mutex::new(HashMap::new()),
                #[cfg(test)]
                execution_hooks: Default::default(),
                #[cfg(test)]
                terminal_snapshots: Default::default(),
                stop_restore_gates: Mutex::new(HashMap::new()),
                saved_compactions: Mutex::new(HashSet::new()),
                operator_stops: Mutex::new(HashSet::new()),
                next_completion_generation: AtomicU64::new(1),
                held_messages: Mutex::new(HashMap::new()),
                auto_wakes: Mutex::new(HashMap::new()),
                wake_reset_generations: Mutex::new(HashMap::new()),
                question_delivery: Mutex::new(Default::default()),
                producers: crate::producer::ProducerGate::default(),
                learning_gate: crate::producer::ProducerGate::default(),
                learning_origin: OnceLock::new(),
                learning: OnceLock::new(),
                self_improvement: OnceLock::new(),
                self_improvement_task: OnceLock::new(),
                learning_runs: Mutex::new(HashMap::new()),
                learning_sources: Mutex::new(HashMap::new()),
                learning_jobs_changed: watch::channel(0).0,
                boundary: Default::default(),
                input_adoption_changed: Arc::default(),
                learning_executions: crate::learning_suspend::LearningExecutions::default(),
                bus,
                executor: Mutex::new(executor),
                artifacts: OnceLock::new(),
                artifact_pages: OnceLock::new(),
                model,
                system_prompts: OnceLock::new(),
                mcp_service: OnceLock::new(),
                system_prompt_preamble: OnceLock::new(),
                skills: OnceLock::new(),
                skill_source: OnceLock::new(),
                rules: Mutex::new(None),
                model_settings: RwLock::new(Arc::new(ModelSettings::default())),
                budget: OnceLock::new(),
                run_store: OnceLock::new(),
                provider_capacity: OnceLock::new(),
                lanes: crate::lanes::LaneRuntime::default(),
                disposal_context: OnceLock::new(),
                uncollected_lane_open_limit: OnceLock::new(),
                comment_checker: OnceLock::new(),
                orchestration: OnceLock::new(),
                web_tools_enabled: AtomicBool::new(true),
                run_js: Mutex::new(config::RunJsConfig::default()),
                sandbox_escalation: Arc::new(crate::sandbox_settings::ReviewSettings::new(
                    config::EscalationApproval::Auto,
                    false,
                )),
                thread_replay_web_fetch_review: OnceLock::new(),
                shell_environment: OnceLock::new(),
                shell_cpu_budget: OnceLock::new(),
                sandbox_root: Mutex::new(None),
                thread_scratch: Mutex::new(None),
                tombstones: OnceLock::new(),
                compaction_configured: AtomicBool::new(false),
                idle_compaction: Default::default(),
                escalation_settings: OnceLock::new(),
                escalations: Mutex::new(HashMap::new()),
                review_runs: Mutex::new(HashMap::new()),
                escalation_denials: crate::escalation_review::DenialStreaks::default(),
                run_verifications: crate::escalation_review::RunVerifications::default(),
                sandbox_factory: None,
                workspaces: Mutex::new(HashMap::new()),
                file_touch: Arc::default(),
                run_ids: crate::run_ids::RunIds::default(),
                active_project_root: Mutex::new(None),
                projects: Mutex::new(HashMap::new()),
                setup: OnceLock::new(),
                discord_intake: OnceLock::new(),
                discord_intake_admitting: Mutex::default(),
                github_intake: OnceLock::new(),
                discord_tools: OnceLock::new(),
                github_delivery: OnceLock::new(),
                setup_guide: OnceLock::new(),
                project_trust: Mutex::new(HashMap::new()),
                allowed_directories: Mutex::new(HashMap::new()),
                thread_read_dirs: Mutex::new(HashMap::new()),
                project_models: OnceLock::new(),
                project_model_peek: OnceLock::new(),
                project_slugs: OnceLock::new(),
                spawn_ledger: OnceLock::new(),
                next_message_id: AtomicU64::new(1),
                active_restart_capture: OnceLock::new(),
                planned_adoption: OnceLock::new(),
                cold_adoption: OnceLock::new(),
                boot_build: OnceLock::new(),
                graph_observer: OnceLock::new(),
                graph_reservations: Mutex::new(Default::default()),
                #[cfg(any(test, feature = "recovery-test-support"))]
                restart_builtin_catalog_fixture: OnceLock::new(),
                #[cfg(feature = "recovery-test-support")]
                run_js_launcher_fixture: OnceLock::new(),
                recovery_message_ids_safe: AtomicBool::new(true),
                boot_id: crate::cache_boot::new_boot_id(),
                handoff_tool_runs: Mutex::new(Default::default()),
                sdk_restarts: Mutex::new(Default::default()),
                #[cfg(feature = "recovery-test-support")]
                recovery_probe: OnceLock::new(),
                #[cfg(feature = "recovery-test-support")]
                terminal_probe: OnceLock::new(),
                #[cfg(feature = "recovery-test-support")]
                subagent_wakes: Default::default(),
                next_reference_token: AtomicU64::new(1),
                runs: Mutex::new(RunRegistry::default()),
                sent: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// 新規 run に `run-1` からの連番 ID を割り当てる。
    ///
    /// スクリプト化したテストやデモで ID を固定する用途。run の採番や
    /// [`AgentRuntime::with_run_store`] より前に呼ぶ必要があり、後から呼んだ場合は無視する。
    #[must_use]
    pub fn with_sequential_run_ids(self) -> Self {
        let _ = self.shared.run_ids.use_sequential();
        self
    }

    /// Open every run's system message, delegated children included, with
    /// `preamble`. A run-unique value keeps provider prompt caches from being
    /// shared across runtimes while each run's own prefix stays cacheable.
    /// The first value set wins.
    #[must_use]
    pub fn with_system_prompt_preamble(self, preamble: String) -> Self {
        let _ = self.shared.system_prompt_preamble.set(preamble);
        self
    }

    /// Connects the registry of model request slots whose waits [`Self::list_agents`] shows.
    /// The first one set stays.
    #[must_use]
    pub fn with_provider_capacity(self, capacity: crate::ProviderCapacity) -> Self {
        let _ = self.shared.provider_capacity.set(capacity);
        self
    }

    /// The registry of request slots and quota stops the composition root connected, if any.
    #[must_use]
    pub fn provider_capacity(&self) -> Option<crate::ProviderCapacity> {
        self.shared.provider_capacity.get().cloned()
    }

    /// 終端保存先を接続する。設定済みの場合は先勝ちで変更しない。
    pub fn with_run_store(self, store: crate::RunStore) -> Self {
        if self.shared.run_store.get().is_some() {
            return self;
        }
        // Reserve all committed components before the first new send. A late
        // store attachment cannot prove earlier IDs were disjoint: keep normal
        // operation available, but refuse recovery rather than miscorrelating.
        if self
            .shared
            .next_message_id
            .compare_exchange(
                1,
                store.next_recovery_message_id,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            self.shared
                .recovery_message_ids_safe
                .store(false, Ordering::Release);
        }
        if let Some(latest) = store.latest_run_id {
            self.shared.run_ids.observe(latest);
        }
        let gate = self.shared.retention_gate.clone();
        store
            .handle
            .install_request_admission(Arc::new(move |scope| Box::new(gate.enter_scope(scope))));
        let _ = self.shared.run_store.set(store);
        self
    }

    /// Override the uncollected-lane creation threshold
    /// (`UNCOLLECTED_LANE_OPEN_LIMIT`, 100). For tests only, so they can compare
    /// thresholds without 100 real lanes. Production keeps the default. First
    /// setting wins.
    #[doc(hidden)]
    pub fn with_uncollected_lane_open_limit(self, limit: u32) -> Self {
        let _ = self.shared.uncollected_lane_open_limit.set(limit);
        self
    }

    /// コンテキスト圧縮設定を接続したランタイムを返す。
    pub fn with_compaction(self, settings: config::CompactionConfig) -> Self {
        {
            let mut current = self
                .shared
                .model_settings
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::make_mut(&mut current)
                .compaction
                .get_or_insert_with(|| CompactionSettings::from(&settings));
        }
        self.shared
            .compaction_configured
            .store(true, Ordering::Release);
        self
    }

    /// Catalog cache selected by composition, if metadata resolution is configured.
    /// Inspecting its identity does not acquire or alter a catalog.
    pub fn codex_catalog_cache(&self) -> Option<Arc<providers::CodexCatalogCache>> {
        self.shared
            .model_settings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resolution
            .as_ref()
            .map(|resolution| resolution.catalog_cache.clone())
    }

    /// Publish policy and model metadata for loops started after a successful
    /// settings reload. Running loops retain their captured settings and prefix.
    pub fn reload_model_settings(&self, config: &config::Config) {
        let mut current = self
            .shared
            .model_settings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resolution = current.resolution.as_ref().map_or_else(
            || {
                crate::model_resolve::ModelResolution::new(
                    config,
                    None,
                    None,
                    providers::default_codex_catalog_cache(),
                )
            },
            |resolution| resolution.reconfigured(config),
        );
        *current = Arc::new(ModelSettings {
            tool_descriptions: config.model_tool_descriptions.clone(),
            compaction: Some(CompactionSettings::from(&config.compaction)),
            resolution: Some(Arc::new(resolution)),
        });
        drop(current);
        self.set_idle_compaction(config);
    }

    pub(crate) fn with_model_resolution_and_catalog_cache(
        self,
        config: &config::Config,
        credential_store: Option<Arc<dyn sandbox::CredentialStore>>,
        catalog_dir: Option<std::path::PathBuf>,
        cache: Arc<providers::CodexCatalogCache>,
    ) -> Self {
        let _ = self
            .shared
            .comment_checker
            .set(config.comment_checker.clone());
        let _ = self.shared.orchestration.set(config.orchestration.clone());
        let _ = self.shared.budget.set((&config.budget).into());
        self.set_web_tools_enabled(config.sandbox.web_tools_enabled);
        self.set_run_js_settings(config.tools.run_js.clone());
        self.set_sandbox_escalation(
            config.sandbox.escalation_approval,
            config.sandbox.escalate_to_user_on_deny,
        );
        {
            let mut current = self
                .shared
                .model_settings
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let settings = Arc::make_mut(&mut current);
            settings.tool_descriptions = config.model_tool_descriptions.clone();
            settings.resolution.get_or_insert_with(|| {
                Arc::new(crate::model_resolve::ModelResolution::new(
                    config,
                    credential_store,
                    catalog_dir,
                    cache,
                ))
            });
            settings
                .compaction
                .get_or_insert_with(|| CompactionSettings::from(&config.compaction));
        }
        self.set_idle_compaction(config);
        self
    }

    /// エスカレーション検出設定を接続したランタイムを返す。
    ///
    /// 設定済みの場合は 2 回目以降の呼び出しを無視する先勝ち契約である。
    pub fn with_escalation_settings(self, settings: EscalationSettings) -> Self {
        let _ = self.shared.escalation_settings.set(settings);
        self
    }

    /// システムプロンプトカタログを設定したランタイムを返すビルダーメソッド。
    ///
    /// `new` / `production` に鎖でつなげて呼ぶ。設定済みの場合は 2 回目以降の
    /// 呼び出しは無視される (先勝ち)。カタログ未設定の run は v0.1 と同じ
    /// System メッセージなしの履歴で開始する。
    pub fn with_system_prompts(self, system_prompts: Arc<SystemPromptCatalog>) -> Self {
        let _ = self.shared.system_prompts.set(system_prompts);
        self
    }

    /// run 境界で再読み込みする skill/catalog 供給元を接続する (先勝ち)。
    ///
    /// 既存の `with_skills` / `with_system_prompts` とは独立して設定でき、
    /// 両方が接続されている場合はこの供給元が優先する。
    pub fn with_skill_source(self, source: Arc<SkillCatalogSource>) -> Self {
        let _ = self.shared.skill_source.set(source);
        self
    }

    /// プロジェクトルール読み込み元を設定したランタイムを返すビルダーメソッド。
    ///
    /// 設定済みの場合は 2 回目以降の呼び出しを無視する先勝ち契約で、実際のルール
    /// 注入は agent loop 統合を行う後続 Wave が担う。
    pub fn with_project_rules(self, rules: Arc<RulesSource>) -> Self {
        self.shared
            .rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(rules);
        self
    }

    /// config から system prompt catalog を組み立てて接続するビルダーメソッド。
    ///
    /// fail-closed: プリセット解決やカタログ完全性検証に失敗した場合、カタログは
    /// ランタイムに接続されずにそのままエラーを返す。成功時は
    /// [`AgentRuntime::with_system_prompts`] と同じ先勝ちで接続する。
    ///
    /// # Errors
    /// [`build_catalog`] の失敗をそのまま伝播する。
    pub fn with_config_prompts(
        self,
        input: &CatalogBuildInput<'_>,
    ) -> Result<Self, PromptCompositionError> {
        let catalog = build_catalog(input)?;
        Ok(self.with_system_prompts(Arc::new(catalog)))
    }

    /// skill レジストリを設定したランタイムを返すビルダーメソッド。
    ///
    /// `new` / `production` に鎖でつなげて呼ぶ。設定済みの場合は 2 回目以降の
    /// 呼び出しは無視される (先勝ち)。初回接続時に限り、レジストリが発見時に
    /// 記録した診断 1 件ごとに [`FaultEvent::SkillDiagnostic`] を 1 件バスへ
    /// 発行する (ADR 0010: 失敗は静かにしない)。レジストリ未設定の run からは
    /// `skill_load` メタ操作はモデルに見せない (tool_specs 可視性フィルタ)。
    pub fn with_skills(self, skills: Arc<SkillRegistry>) -> Self {
        if self.shared.skills.set(Arc::clone(&skills)).is_ok() {
            for diagnostic in &skills.diagnostics {
                self.shared
                    .bus
                    .emit(Event::new(FaultEvent::SkillDiagnostic {
                        kind: diagnostic.kind.clone(),
                        skill: diagnostic.skill.clone(),
                        scope: diagnostic.scope.as_str().to_owned(),
                        detail: diagnostic.detail.clone(),
                    }));
            }
        }
        self
    }

    /// config から system prompt catalog を組み立て、skill の 2 スコープ発見
    /// 結果を metadata として組み込み、registry と catalog を同時に接続する
    /// composition root (issue #53 / AC4)。run 開始時は name+description の
    /// metadata のみが Orchestrator の keyTriggers へ露出し、本体は load されない。
    ///
    /// skill metadata は [`discover_skills`] の発見結果から構成されるため、
    /// `input.available_skills` はこの経路では使用しない (呼び出し側の契約:
    /// この builder に渡した availability の skill 部分は発見結果で意図的に
    /// 置き換えられる)。診断の観測経路は [`AgentRuntime::with_skills`] の Fault
    /// 発行に一本化され、この builder で重複発行はしない。
    ///
    /// # Errors
    /// [`build_catalog`] の失敗をそのまま伝播する。
    pub fn with_config_prompts_and_skills(
        self,
        input: &CatalogBuildInput<'_>,
        skill_dirs: &[(SkillScope, PathBuf)],
    ) -> Result<Self, PromptCompositionError> {
        let registry = discover_skills(skill_dirs);
        let available_skills = registry.available_skills();
        let catalog = build_catalog(&CatalogBuildInput {
            config: input.config,
            user_presets_dir: input.user_presets_dir,
            available_agents: input.available_agents,
            available_skills: &available_skills,
        })?;
        Ok(self
            .with_system_prompts(Arc::new(catalog))
            .with_skills(Arc::new(registry)))
    }

    /// production 構成のランタイムを生成する。
    ///
    /// `build_sandbox(&ExecutionPolicy, workspace)` 経由で role の network
    /// capability を bwrap policy へ伝播し、標準ツールを持つ ToolExecutor に注入する
    /// composition root (PR #22 の fail-closed 経路 / implementation.md:48)。
    /// 標準ツールに加えて web_search / web_fetch を [`ToolExecutor::with_web_tools`]
    /// で登録し、NetworkGuard 初期化の失敗はフォールバックせずエラーを返す。
    /// bwrap の検出・検証に失敗した場合はエラーをそのまま伝播する。
    /// DirectSandbox へのフォールバック経路は存在しない (ADR 0021)。
    pub fn production(
        bus: Arc<EventBus>,
        policy: &ExecutionPolicy,
        workspace_root: PathBuf,
        model: Arc<dyn AgentModel>,
    ) -> Result<Self, RuntimeError> {
        let executor = production_executor(Arc::clone(&bus), policy, workspace_root)?;
        Ok(Self::new(bus, executor, model))
    }

    /// production sandbox と run ごとの sandbox factory を持つランタイムを生成する。
    ///
    /// baseline executor は [`AgentRuntime::production`] と同様に web_search /
    /// web_fetch を [`ToolExecutor::with_web_tools`] で登録する。
    ///
    /// # Errors
    /// project 検証、baseline sandbox 構築、または NetworkGuard 初期化に失敗した
    /// 場合に [`RuntimeError`] を返す。
    pub fn production_with_project(
        bus: Arc<EventBus>,
        policy: &ExecutionPolicy,
        project_root: PathBuf,
        model: Arc<dyn AgentModel>,
    ) -> Result<Self, RuntimeError> {
        let seam = crate::compose::WorkspaceSeam::production(project_root)?;
        let executor =
            production_executor(Arc::clone(&bus), policy, seam.project_root().to_path_buf())?;
        Ok(Self::with_sandbox_factory(
            bus,
            executor,
            model,
            seam.into_factory(),
        ))
    }

    /// Inject a privileged host-owned service before starting runs. This does not
    /// resolve credentials, load MCP config or perform discovery. Runtime/tools do
    /// not select a native keychain backend.
    pub fn with_mcp_service(self, service: Arc<dyn crate::mcp::McpRunService>) -> Self {
        assert!(
            self.shared.mcp_service.set(service).is_ok(),
            "MCP service already configured"
        );
        self
    }

    /// run ごとの sandbox を明示的な factory で構築するランタイムを生成する。
    ///
    /// production は [`AgentRuntime::production_with_project`] を使用する。隔離なし sandbox
    /// は既存の [`AgentRuntime::new`] とこの明示的 seam のテスト実装でのみ許可する。
    pub fn with_sandbox_factory(
        bus: Arc<EventBus>,
        executor: Arc<ToolExecutor>,
        model: Arc<dyn AgentModel>,
        factory: Arc<dyn SandboxFactory>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                retention_gate: crate::thread_retention::gate::RetentionGate::install(&bus),
                thread_goals: Mutex::new(crate::thread_goals::ThreadGoals::default()),
                plan_authority: crate::conversation_plan::AuthorityGates::default(),
                plan_links: crate::conversation_plan::link::PlanLinks::default(),
                pull_requests: OnceLock::new(),
                btw: crate::btw::BtwRegistry::default(),
                restart_shell_executors: Mutex::new(HashMap::new()),
                question_version: watch::channel(0).0,
                evaluation_waits: Default::default(),
                turn_version: watch::channel(0).0,
                quiesce: Default::default(),
                dispatch_tails: Arc::new(Default::default()),
                stop_boundary: OnceLock::new(),
                #[cfg(unix)]
                cloud_execution: OnceLock::new(),
                admissions: Mutex::new(HashMap::new()),
                lane_admissions: Default::default(),
                #[cfg(test)]
                admission_registration_hook: Mutex::new(None),
                #[cfg(any(test, feature = "test-support"))]
                registration_check_hook: Mutex::new(None),
                #[cfg(any(test, feature = "test-support"))]
                wake_capture_for_test: Mutex::new(None),
                spawn_intents: Mutex::new(HashMap::new()),
                #[cfg(test)]
                execution_hooks: Default::default(),
                #[cfg(test)]
                terminal_snapshots: Default::default(),
                stop_restore_gates: Mutex::new(HashMap::new()),
                saved_compactions: Mutex::new(HashSet::new()),
                operator_stops: Mutex::new(HashSet::new()),
                next_completion_generation: AtomicU64::new(1),
                held_messages: Mutex::new(HashMap::new()),
                auto_wakes: Mutex::new(HashMap::new()),
                wake_reset_generations: Mutex::new(HashMap::new()),
                question_delivery: Mutex::new(Default::default()),
                bus,
                executor: Mutex::new(executor),
                model,
                system_prompts: OnceLock::new(),
                mcp_service: OnceLock::new(),
                system_prompt_preamble: OnceLock::new(),
                skills: OnceLock::new(),
                skill_source: OnceLock::new(),
                rules: Mutex::new(None),
                model_settings: RwLock::new(Arc::new(ModelSettings::default())),
                budget: OnceLock::new(),
                run_store: OnceLock::new(),
                provider_capacity: OnceLock::new(),
                lanes: crate::lanes::LaneRuntime::default(),
                disposal_context: OnceLock::new(),
                uncollected_lane_open_limit: OnceLock::new(),
                comment_checker: OnceLock::new(),
                orchestration: OnceLock::new(),
                web_tools_enabled: AtomicBool::new(true),
                run_js: Mutex::new(config::RunJsConfig::default()),
                sandbox_escalation: Arc::new(crate::sandbox_settings::ReviewSettings::new(
                    config::EscalationApproval::Auto,
                    false,
                )),
                thread_replay_web_fetch_review: OnceLock::new(),
                shell_environment: OnceLock::new(),
                shell_cpu_budget: OnceLock::new(),
                sandbox_root: Mutex::new(None),
                thread_scratch: Mutex::new(None),
                tombstones: OnceLock::new(),
                compaction_configured: AtomicBool::new(false),
                idle_compaction: Default::default(),
                escalation_settings: OnceLock::new(),
                escalations: Mutex::new(HashMap::new()),
                review_runs: Mutex::new(HashMap::new()),
                escalation_denials: crate::escalation_review::DenialStreaks::default(),
                run_verifications: crate::escalation_review::RunVerifications::default(),
                lesson_staging: Mutex::new(crate::learning::LearningStaging::default()),
                sandbox_factory: Some(factory),
                producers: crate::producer::ProducerGate::default(),
                learning_gate: crate::producer::ProducerGate::default(),
                learning_origin: OnceLock::new(),
                learning: OnceLock::new(),
                self_improvement: OnceLock::new(),
                self_improvement_task: OnceLock::new(),
                learning_runs: Mutex::new(HashMap::new()),
                learning_sources: Mutex::new(HashMap::new()),
                learning_jobs_changed: watch::channel(0).0,
                boundary: Default::default(),
                input_adoption_changed: Arc::default(),
                learning_executions: crate::learning_suspend::LearningExecutions::default(),
                artifacts: OnceLock::new(),
                artifact_pages: OnceLock::new(),
                workspaces: Mutex::new(HashMap::new()),
                file_touch: Arc::default(),
                run_ids: crate::run_ids::RunIds::default(),
                active_project_root: Mutex::new(None),
                projects: Mutex::new(HashMap::new()),
                setup: OnceLock::new(),
                discord_intake: OnceLock::new(),
                discord_intake_admitting: Mutex::default(),
                github_intake: OnceLock::new(),
                discord_tools: OnceLock::new(),
                github_delivery: OnceLock::new(),
                setup_guide: OnceLock::new(),
                project_trust: Mutex::new(HashMap::new()),
                allowed_directories: Mutex::new(HashMap::new()),
                thread_read_dirs: Mutex::new(HashMap::new()),
                project_models: OnceLock::new(),
                project_model_peek: OnceLock::new(),
                project_slugs: OnceLock::new(),
                spawn_ledger: OnceLock::new(),
                next_message_id: AtomicU64::new(1),
                active_restart_capture: OnceLock::new(),
                planned_adoption: OnceLock::new(),
                cold_adoption: OnceLock::new(),
                boot_build: OnceLock::new(),
                graph_observer: OnceLock::new(),
                graph_reservations: Mutex::new(Default::default()),
                #[cfg(any(test, feature = "recovery-test-support"))]
                restart_builtin_catalog_fixture: OnceLock::new(),
                #[cfg(feature = "recovery-test-support")]
                run_js_launcher_fixture: OnceLock::new(),
                recovery_message_ids_safe: AtomicBool::new(true),
                boot_id: crate::cache_boot::new_boot_id(),
                handoff_tool_runs: Mutex::new(Default::default()),
                sdk_restarts: Mutex::new(Default::default()),
                #[cfg(feature = "recovery-test-support")]
                recovery_probe: OnceLock::new(),
                #[cfg(feature = "recovery-test-support")]
                terminal_probe: OnceLock::new(),
                #[cfg(feature = "recovery-test-support")]
                subagent_wakes: Default::default(),
                next_reference_token: AtomicU64::new(1),
                runs: Mutex::new(RunRegistry::default()),
                sent: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub(crate) fn record_escalation_memo(&self, run_id: RunId, memo: EscalationMemo) {
        self.shared
            .escalations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id, memo);
    }

    /// 指定 run に記録されたエスカレーションメモを返す。
    pub fn escalation_memo(&self, run_id: RunId) -> Option<EscalationMemo> {
        self.shared
            .escalations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run_id)
            .cloned()
    }

    /// entry pre-routing 判定器を返す。
    ///
    /// 再分類にはこの runtime のモデル (= 起動予定の Orchestrator と同じモデル) が
    /// 構造的に使われる (issue #71 / AC3)。
    pub fn entry_router(&self) -> EntryRouter {
        EntryRouter::new(Arc::clone(&self.shared.model), Arc::clone(&self.shared.bus))
    }

    /// run を登録してバックグラウンド実行を開始し、その ID を返す。
    pub fn delegate_background(&self, role: Role, prompt: String, config: RunConfig) -> RunId {
        let _retention_admission = self.retention_admission();
        self.spawn_run(None, role, prompt, config)
    }

    /// Prepare the exact final input before attachment validation or registration.
    pub(crate) fn prepare_child_initial_prompt(prompt: String, config: &RunConfig) -> String {
        augment_initial_prompt(prompt, config.memory.as_ref())
    }

    /// 指定した親 run の子として run を登録してバックグラウンド実行を開始し、その ID を返す。
    ///
    /// # Errors
    /// 親 run が存在しない場合 [`RuntimeError::UnknownRun`] を返す。
    pub fn delegate_background_as_child(
        &self,
        parent: RunId,
        role: Role,
        prompt: impl Into<String>,
        config: RunConfig,
    ) -> Result<RunId, RuntimeError> {
        let _retention_admission = self.retention_run_admission(parent);
        self.delegate_background_as_child_with(parent, role, prompt, config, |_| Ok(()))
    }

    /// As [`Self::delegate_background_as_child`], calling `before` with the reserved run ID
    /// before the child is started. An error from `before` ends the call with nothing
    /// registered; the reserved ID stays unused.
    pub(crate) fn delegate_background_as_child_with(
        &self,
        parent: RunId,
        role: Role,
        prompt: impl Into<String>,
        config: RunConfig,
        before: impl FnOnce(RunId) -> Result<(), RuntimeError>,
    ) -> Result<RunId, RuntimeError> {
        let _retention_admission = self.retention_run_admission(parent);
        crate::policy::authorize_child_role(Some(parent), role)?;
        let run_id = self.reserve_child_run_id(parent)?;
        before(run_id)?;
        self.spawn_reserved_child(parent, run_id, role, prompt, config)
    }

    /// 親 run の存在を検証したうえで、次の run ID を事前採番する。
    ///
    /// child 起動前に run ID を確定させ、イベント発行との happens-before を
    /// 組む用途 (issue #83)。採番後は
    /// [`AgentRuntime::spawn_reserved_child`] で必ず起動すること (採番だけして
    /// 起動しないと run ID に欠番が生じる)。
    ///
    /// # Errors
    /// 親 run が存在しない場合 [`RuntimeError::UnknownRun`] を返す。
    pub fn reserve_child_run_id(&self, parent: RunId) -> Result<RunId, RuntimeError> {
        let _retention_admission = self.retention_run_admission(parent);
        self.deny_deleted_run(&parent.to_string())?;
        {
            let runs = lock_runs(&self.shared.runs);
            if !runs.contains_key(&parent) {
                return Err(unknown_run(parent));
            }
        }
        Ok(self.reserve_run_id())
    }

    /// 次の run ID を事前採番する。
    ///
    /// root run のように親を持たない run でも、起動前に ID を確定させて
    /// イベント発行との happens-before を組む用途 (issue #83)。採番後は
    /// [`AgentRuntime::spawn_reserved`] で必ず起動すること。
    pub fn reserve_run_id(&self) -> RunId {
        self.shared.run_ids.next()
    }

    /// [`AgentRuntime::reserve_run_id`] / [`AgentRuntime::reserve_child_run_id`]
    /// で事前採番した ID を使って run を登録し、バックグラウンド実行を開始する。
    ///
    /// 呼び出し側が起動前に run ID 確定のイベントを emit 済みでも、bus 上の
    /// 順序が run の活動より必ず先行するよう、登録・起動はこの呼び出しで
    /// 一括して行う。
    pub fn spawn_reserved(
        &self,
        run_id: RunId,
        parent: Option<RunId>,
        role: Role,
        prompt: impl Into<String>,
        config: RunConfig,
    ) -> Result<RunId, RuntimeError> {
        let _retention = self.deny_deleted_spawn(run_id, parent, &config)?;
        Ok(self.spawn_run_with_handoff(
            run_id,
            parent,
            role,
            prompt.into(),
            config,
            RunContinuation::Fresh,
            None,
        ))
    }

    /// [`AgentRuntime::reserve_child_run_id`] で事前採番した ID を使って
    /// child run を登録し、バックグラウンド実行を開始する。
    /// parent の存在検証は reserve 時に済んでいる前提。
    ///
    /// # Errors
    /// Orchestrator は root 専用のため、[`RuntimeError::OrchestratorChildDenied`] を返す
    /// (ADR 0044 §2)。この場合 run は登録されず、採番済みの ID は未使用のまま残る。
    pub fn spawn_reserved_child(
        &self,
        parent: RunId,
        run_id: RunId,
        role: Role,
        prompt: impl Into<String>,
        config: RunConfig,
    ) -> Result<RunId, RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        crate::policy::authorize_child_role(Some(parent), role)?;
        self.deny_deleted_run(&parent.to_string())?;
        self.deny_deleted_run(&run_id.to_string())?;
        self.spawn_reserved(run_id, Some(parent), role, prompt, config)
    }

    fn spawn_run(
        &self,
        parent: Option<RunId>,
        role: Role,
        prompt: String,
        config: RunConfig,
    ) -> RunId {
        let run_id = self.shared.run_ids.next();
        self.spawn_run_with_handoff(
            run_id,
            parent,
            role,
            prompt,
            config,
            RunContinuation::Fresh,
            None,
        )
    }

    /// Every registration path, including cached/provider admission, fences before effects.
    fn deny_deleted_spawn(
        &self,
        run: RunId,
        parent: Option<RunId>,
        config: &RunConfig,
    ) -> Result<Vec<Box<dyn storage::MutationAdmission>>, RuntimeError> {
        let mut permits: Vec<Box<dyn storage::MutationAdmission>> =
            vec![Box::new(self.retention_run_admission(run))];
        if let Some(parent) = parent {
            permits.push(Box::new(self.retention_run_admission(parent)));
        }
        let thread = config.name.as_deref().and_then(|n| {
            n.strip_prefix("chat:")?
                .split_once(':')
                .map(|(_, thread)| thread)
        });
        if let Some(thread) = thread {
            permits.push(Box::new(self.retention_thread_admission(thread)));
        }
        let bound_thread =
            self.registration_thread_context(run, parent, &lock_runs(&self.shared.runs));
        if let Some(thread) = &bound_thread {
            permits.push(Box::new(
                self.retention_thread_admission(thread.thread_id()),
            ));
        }
        self.deny_deleted_run(&run.to_string())?;
        if let Some(parent) = parent {
            self.deny_deleted_run(&parent.to_string())?;
        }
        if let Some(thread) = thread {
            self.deny_deleted_thread(thread)?;
        }
        if let Some(thread) = &bound_thread {
            self.deny_deleted_thread(thread.thread_id())?;
        }
        Ok(permits)
    }

    /// Make the final registration check refuse runs for tests. The hook runs at
    /// the head of `build_run_candidate` while the registration caller holds the
    /// spawn-intent and admission locks (activation holds the intent lock), so it
    /// may only touch atomics, test-owned state and a [`crate::scratch::ThreadScratch`]
    /// through `archive_snapshot` and `register_execution`. It must never call back
    /// into the runtime. `Some(error)` refuses the registration with that error;
    /// `None` lets the real check run.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_registration_check_hook_for_test(&self, hook: Option<RegistrationCheckHook>) {
        *self
            .shared
            .registration_check_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Whether a root that starts now records its wake sources, and how many it keeps.
    pub(crate) fn wake_capture(&self) -> (bool, usize) {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(seam) = *self
            .shared
            .wake_capture_for_test
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return seam;
        }
        (true, crate::wake::WAKE_ID_CAP)
    }

    /// Turns the wake record off, or bounds it lower, for roots that start from now on: the
    /// control run of a comparison, and overflow tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_wake_capture_for_test(&self, enabled: bool, cap: usize) {
        *self
            .shared
            .wake_capture_for_test
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((enabled, cap));
    }

    #[cfg(any(test, feature = "test-support"))]
    fn registration_check_refusal(&self, run_id: RunId) -> Option<RuntimeError> {
        let hook = self
            .shared
            .registration_check_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        hook.and_then(|hook| hook(run_id))
    }

    #[allow(clippy::too_many_arguments)]
    fn register_run(
        &self,
        run_id: RunId,
        parent: Option<RunId>,
        role: Role,
        prompt: String,
        config: RunConfig,
        continuation: RunContinuation,
        review_seed: Option<ReviewSeed>,
        execution: Arc<ExecutionControl>,
        intents: &HashMap<RunId, cancellation::SpawnIntent>,
        admissions: &HashMap<RunId, admission::Admission>,
    ) -> Result<RunId, RuntimeError> {
        let mut candidate = self.build_run_candidate(
            run_id,
            parent,
            role,
            prompt,
            config,
            continuation,
            review_seed,
            execution,
            intents,
        )?;
        if let Some(restored) = candidate.task.restored.as_mut() {
            restored.saved_children.fence(intents, admissions);
        }
        Ok(self.publish_run_candidate(candidate, None))
    }

    // Keep host provenance explicit at this installation boundary.
    #[allow(clippy::too_many_arguments)]
    fn spawn_run_with_handoff(
        &self,
        run_id: RunId,
        parent: Option<RunId>,
        role: Role,
        prompt: String,
        config: RunConfig,
        continuation: RunContinuation,
        review_seed: Option<ReviewSeed>,
    ) -> RunId {
        match self.try_spawn_run_with_handoff(
            run_id,
            parent,
            role,
            prompt,
            config,
            continuation,
            review_seed,
        ) {
            Ok(admission) => admission.run,
            Err(_) => {
                // The fallible boundary records rejected registrations, including
                // closed dispatch, so wait observes a settled admission, not a hang.
                tracing::debug!(%run_id, "background registration rejected");
                run_id
            }
        }
    }

    // Keep host provenance explicit at this installation boundary.
    #[allow(clippy::too_many_arguments)]
    fn try_spawn_run_with_handoff(
        &self,
        run_id: RunId,
        parent: Option<RunId>,
        role: Role,
        prompt: String,
        config: RunConfig,
        continuation: RunContinuation,
        review_seed: Option<ReviewSeed>,
    ) -> Result<RunAdmission, RuntimeError> {
        self.try_spawn_run_preadmitted(
            run_id,
            parent,
            role,
            prompt,
            config,
            continuation,
            review_seed,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn try_spawn_run_preadmitted(
        &self,
        run_id: RunId,
        parent: Option<RunId>,
        role: Role,
        prompt: String,
        mut config: RunConfig,
        continuation: RunContinuation,
        review_seed: Option<ReviewSeed>,
        preadmitted: Option<Arc<ExecutionControl>>,
    ) -> Result<RunAdmission, RuntimeError> {
        let _retention = self.deny_deleted_spawn(run_id, parent, &config)?;
        let _dispatch = self.dispatch_registration_guard().inspect_err(|error| {
            // A retained wake may have won the writer CAS just before shutdown
            // closed registration. The old passive endpoint is still the Stop
            // target; creating an admission for the new one would shadow it.
            if !(preadmitted.is_some() && self.is_retained_waiting(run_id)) {
                self.fail_admission(run_id, parent, &config, error.clone());
            }
        })?;
        // Every spawn path ends here: an infallible entry point (`delegate_background`)
        // still cannot start a child Orchestrator. Its admission fails instead.
        if let Err(error) = crate::policy::authorize_child_role(parent, role) {
            let reason = error.to_string();
            self.fail_admission(run_id, parent, &config, error);
            return Err(RuntimeError::Model { reason });
        }
        if let Some(store) = self.shared.run_store.get() {
            let edges = parent
                .into_iter()
                .filter(|id| *id != run_id)
                .map(|source| storage::LineageEdge {
                    child_run_id: run_id.to_string(),
                    parent_run_id: source.to_string(),
                    created_at_ns: crate::run_store::review_time_ns(),
                })
                .collect::<Vec<_>>();
            if !edges.is_empty()
                && let Err(error) = store.handle.record_review_lineage_edge(&edges)
            {
                let reason = error.to_string();
                self.fail_review_admission(run_id, parent, &config, reason.clone());
                return Err(RuntimeError::Model { reason });
            }
        }
        config.lane_scope = parent
            .and_then(|id| {
                lock_runs(&self.shared.runs)
                    .get(&id)
                    .and_then(|entry| entry.config.lane_scope)
            })
            .or(config.lane_scope);
        self.shared.bind_project(parent, &mut config);
        if let Err(error) = self.shared.validate_setup_project(parent, role, &config) {
            self.fail_admission(run_id, parent, &config, error.clone());
            return Err(error);
        }
        // No closure here: the dylint baseline keys sites in this function by closure number.
        let intake_thread = if config.purpose.is_intake() {
            match &continuation {
                RunContinuation::FreshThread(thread) => Some(thread.clone()),
                _ => self.goal_thread(run_id),
            }
        } else {
            None
        };
        if let Err(error) =
            self.validate_intake_for(run_id, parent, role, &config, intake_thread.as_deref())
        {
            self.fail_admission_dropping(
                run_id,
                parent,
                &config,
                error.clone(),
                admission::UnstartedDrop::IntakeUnverified,
            );
            return Err(error);
        }
        let scratch_admission = if self
            .shared
            .sandbox_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            let key = if config.planner_scratch {
                crate::scratch::ScratchKey::Run(run_id)
            } else {
                self.scratch_key(parent.unwrap_or(run_id))
            };
            Some((
                self.thread_scratch().map_err(|error| RuntimeError::Model {
                    reason: format!("scratch admission failed: {error}"),
                })?,
                key,
            ))
        } else {
            None
        };
        let mut intents = self
            .shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let RunContinuation::Resume {
            after_stop: Some(fence),
            ..
        } = &continuation
        {
            let admissions = self
                .shared
                .admissions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let runs = lock_runs(&self.shared.runs);
            let current = cancellation::current_execution(run_id, &intents, &admissions, &runs);
            if !fence.is_current(current.as_ref(), intents.get(&run_id)) {
                drop(intents);
                return Err(RuntimeError::RunTerminated {
                    run_id: run_id.to_string(),
                });
            }
        }
        if intents
            .get(&run_id)
            .is_some_and(|intent| intent.paused_recovery.is_some())
        {
            return Err(RuntimeError::Model {
                reason: "run belongs to a paused recovery component".into(),
            });
        }
        // An explicitly validated conversation restore starts a new generation of
        // this root. Keep old descendants fenced, but preserve discard-then-resume
        // in place; fresh/in-flight spawns must still inherit cancellation.
        let resets_cancellation = parent.is_none()
            && (matches!(
                &continuation,
                RunContinuation::Restored(_) | RunContinuation::Resume { .. }
            ) || matches!(&continuation, RunContinuation::Handoff(handoff) if handoff.restored.is_some()));
        if resets_cancellation && let Some(intent) = intents.get_mut(&run_id) {
            intent.cancelled = false;
        }
        let cancelled = intents.get(&run_id).is_some_and(|intent| intent.cancelled)
            || parent
                .and_then(|parent| intents.get(&parent))
                .is_some_and(|intent| intent.cancelled);
        let owner = intents
            .get(&run_id)
            .and_then(|intent| intent.parent)
            .or(parent);
        if preadmitted.is_none() && self.shared.quiesce.active(run_id) {
            return Err(RuntimeError::Model {
                reason: "durable intent is still active".into(),
            });
        }
        // Pre-admission reservations and registration share a single execution.
        // An explicit resume or replacement of a registered run starts a new one.
        let execution = preadmitted
            .clone()
            .or_else(|| {
                if !resets_cancellation && !lock_runs(&self.shared.runs).contains_key(&run_id) {
                    intents.get(&run_id).and_then(|i| i.execution.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| ExecutionControl::new(cancelled));
        let execution = if cancelled && !execution.cancelled() {
            ExecutionControl::new(true)
        } else {
            execution
        };
        if matches!(
            &continuation,
            RunContinuation::Resume {
                automatic: true,
                ..
            }
        ) {
            execution.mark_automatic_wake();
        }
        let cancellation_generation = intents
            .get(&run_id)
            .map(|intent| Arc::clone(&intent.cancellation_generation))
            .unwrap_or_default();
        intents.insert(
            run_id,
            cancellation::SpawnIntent {
                parent: owner,
                cancelled,
                cancellation_generation,
                execution: Some(Arc::clone(&execution)),
                paused_recovery: None,
            },
        );
        if let Some((scratch, key)) = scratch_admission {
            scratch
                .register_execution(&key, run_id, &execution.publication().incarnation())
                .map_err(|error| RuntimeError::Model {
                    reason: format!("scratch admission failed: {error}"),
                })?;
        }
        match if preadmitted.is_some() {
            // Durable recovery intent is already admitted, not a queued launch.
            // The original I/dispatch fence owns initial provider admission.
            Ok(true)
        } else {
            self.admit_intent(
                run_id,
                execution.publication().incarnation(),
                parent,
                role,
                &prompt,
                &config,
                matches!(&continuation, RunContinuation::Resume { .. }),
                true,
            )
        } {
            Ok(true) => {}
            Ok(false) => {
                self.reserve_admission_for(
                    run_id,
                    parent,
                    Arc::clone(&execution),
                    parent.is_none() && config.lane_scope == Some(event_bus::LaneScope::Lane),
                );
                self.shared
                    .admissions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_mut(&run_id)
                    .expect("reserved queued admission")
                    .queued = Some(admission::QueuedLaunch {
                    parent,
                    role,
                    prompt,
                    config,
                    continuation,
                    review_seed,
                });
                return Ok(RunAdmission {
                    run: run_id,
                    execution,
                });
            }
            Err(error) => {
                // Register only an Error diagnostic incarnation, never provider
                // admission or an executing turn. Infallible callers still receive
                // the terminal lifecycle event when persistence is unavailable.
                *execution
                    .startup_failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error.to_string());
                // A diagnostic registration never carries the automatic-wake mark: the wake
                // did not start a run, so there is no automatically restarted failure to show.
                execution.clear_automatic_wake();
                // The diagnostic registration may itself be refused by the final
                // check. Its reason belongs to the admission; the caller still
                // receives the startup error. Nothing registered, so this
                // execution's scratch use is released outside I.
                if self
                    .register_without_admission(
                        run_id,
                        parent,
                        role,
                        prompt,
                        config,
                        continuation,
                        review_seed,
                        Arc::clone(&execution),
                        &intents,
                    )
                    .is_err()
                {
                    drop(intents);
                    self.release_scratch_execution(run_id, &execution.publication().incarnation());
                }
                return Err(error);
            }
        }
        let run = if execution
            .model_for(&self.shared, &config)
            .requires_admission()
        {
            let failure_config = config.clone();
            let admitted = self.admit_run(
                run_id,
                parent,
                role,
                prompt,
                config,
                continuation,
                review_seed,
                Arc::clone(&execution),
                &intents,
            );
            match admitted {
                Ok(run) => run,
                Err(error) => {
                    drop(intents);
                    self.release_scratch_execution(run_id, &execution.publication().incarnation());
                    self.fail_admission(run_id, parent, &failure_config, error.clone());
                    return Err(error);
                }
            }
        } else {
            // `Ok(RunAdmission)` means the input was accepted and this execution
            // reserved, as on the asynchronous path. A cancelled or refused
            // registration settles its own admission (observe it with `wait` or
            // `admission_failure`) and releases the scratch use it never started.
            if self
                .register_without_admission(
                    run_id,
                    parent,
                    role,
                    prompt,
                    config,
                    continuation,
                    review_seed,
                    Arc::clone(&execution),
                    &intents,
                )
                .is_err()
            {
                drop(intents);
                self.release_scratch_execution(run_id, &execution.publication().incarnation());
                return Ok(RunAdmission {
                    run: run_id,
                    execution,
                });
            }
            run_id
        };
        drop(intents);

        Ok(RunAdmission { run, execution })
    }

    // Keep host provenance explicit at this installation boundary.
    #[allow(clippy::too_many_arguments)]
    fn build_run_candidate(
        &self,
        run_id: RunId,
        parent: Option<RunId>,
        role: Role,
        prompt: String,
        mut config: RunConfig,
        continuation: RunContinuation,
        review_seed: Option<ReviewSeed>,
        execution: Arc<ExecutionControl>,
        intents: &HashMap<RunId, cancellation::SpawnIntent>,
    ) -> Result<PreparedRunCandidate, RuntimeError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(error) = self.registration_check_refusal(run_id) {
            return Err(error);
        }
        let _retention = self.deny_deleted_spawn(run_id, parent, &config)?;
        // I and A are held by the registration caller. Observing cancellation
        // is nonblocking: only G may change this flag, monotonically.
        if intents.get(&run_id).is_none_or(|intent| {
            intent
                .execution
                .as_ref()
                .is_none_or(|current| !Arc::ptr_eq(current, &execution))
        }) {
            return Err(RuntimeError::RunTerminated {
                run_id: run_id.to_string(),
            });
        }
        debug_assert!(!intents.get(&run_id).is_some_and(|i| i.cancelled) || execution.cancelled());
        let completion_relay = match &continuation {
            RunContinuation::Awaited => CompletionRelay::Suppressed,
            RunContinuation::Foreground(active) => CompletionRelay::Foreground(active.clone()),
            _ => CompletionRelay::Automatic,
        };
        let history_only = matches!(continuation, RunContinuation::Resume { .. });
        let review_source_current = matches!(
            continuation,
            RunContinuation::Fresh
                | RunContinuation::FreshThread(_)
                | RunContinuation::Awaited
                | RunContinuation::Foreground(_)
        );
        let original_prompt = prompt.clone();
        let mut start_thread = None;
        let (handoff, restored) = match continuation {
            RunContinuation::Fresh => (None, None),
            RunContinuation::FreshThread(thread_id) => {
                start_thread = Some(thread_id);
                (None, None)
            }
            RunContinuation::Awaited | RunContinuation::Foreground(_) => (None, None),
            RunContinuation::Handoff(mut handoff) => {
                let restored = handoff.restored.take();
                (Some(handoff), restored)
            }
            RunContinuation::Restored(restored) => (None, Some(restored)),
            RunContinuation::Resume {
                restored, handoff, ..
            } => (handoff, Some(*restored)),
        };
        let ancestry = crate::request_turn::RequestAncestry::new(
            parent,
            parent.is_some_and(|parent| {
                lock_runs(&self.shared.runs)
                    .get(&parent)
                    .is_some_and(|entry| entry.parent.is_some())
            }),
        );
        let mut turn = crate::request_turn::initial(
            ancestry,
            !history_only && review_seed.is_some(),
            restored.is_none() && handoff.is_none(),
            history_only,
            restored.as_ref().and_then(|state| state.turn.as_ref()),
        );
        // A host prompt keeps its submission ID as the request turn's prompt ID.
        // Taken here, so the stored config never passes it to a delegated child.
        if config.lane_scope.is_some() && start_thread.is_some() && restored.is_none() {
            turn.origin = Some("agent_brief".into());
        }
        let initial_prompt_id = config
            .initial_prompt_id
            .take()
            .filter(|id| !id.is_empty() && !history_only);
        let prompt_origin = config.prompt_origin.take();
        if let Some(id) = &initial_prompt_id
            && turn.origin.as_deref() == Some("human")
        {
            turn.prompt_id.clone_from(id);
        }
        if (config.budget == crate::budget_tracker::BudgetSettings::default()
            || (parent.is_none()
                && config.lane_scope.is_some()
                && config.budget == crate::budget_tracker::BudgetSettings::lane_scope()))
            && let Some(budget) = self.shared.budget.get()
        {
            config.budget = budget.clone();
        }
        if parent.is_none() && config.lane_scope.is_some() {
            config.conversation = true;
            config.budget = config.budget.clone().with_unlimited_resources();
        }
        self.shared.bind_project(parent, &mut config);
        self.shared.validate_setup_project(parent, role, &config)?;
        let intake_thread = if config.purpose.is_intake() {
            match &start_thread {
                Some(thread) => Some(thread.clone()),
                None => self.goal_thread(run_id),
            }
        } else {
            None
        };
        self.validate_intake_for(run_id, parent, role, &config, intake_thread.as_deref())?;
        let start_capture = start_thread.zip(
            self.shared
                .run_project(&config)
                .map(|project| project.root.clone()),
        );
        let escalated_from = handoff.as_ref().map(|handoff| handoff.source_run_id);
        // Handoff provenance is not a review parent. Only delegated children
        // share evidence; a detached handoff materializes its own durable seed.
        let inherited_review = parent.and_then(|source| {
            self.shared
                .review_runs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&source)
                .cloned()
        });
        // Installation only: all durable preparation belongs to the Result entry points.
        let review_run = if let Some(seed) = review_seed {
            match seed.provenance {
                HostProvenance::FreshHostSubmission => {}
                HostProvenance::PersistedHostSubmission { run_id: source } => {
                    debug_assert!(seed.context.lineage_run_ids.contains(&source.to_string()));
                }
            }
            // chat_review_context already registered this same Arc before any
            // admission await, so answers received while waiting remain visible.
            seed.context
        } else if let Some(mut inherited) = inherited_review {
            inherited.lineage_run_ids.push(run_id.to_string());
            if !history_only {
                inherited
                    .delegation_chain
                    .push(crate::escalation_review::bounded(&original_prompt, 1500));
            }
            if inherited.delegation_chain.len() > 4 {
                inherited.delegation_chain.remove(0);
            }
            inherited
        } else {
            crate::escalation_review::ReviewRunContext::empty(&run_id.to_string())
        };
        let prompt = config.prepared_initial_prompt.take().unwrap_or_else(|| {
            augment_initial_prompt(
                prompt,
                config
                    .memory
                    .as_ref()
                    .filter(|_| handoff.is_none() && !history_only),
            )
        });
        let name = config
            .name
            .clone()
            .unwrap_or_else(|| role.name().to_string());
        let route_model = execution.model_for(&self.shared, &config);
        let model = if let Some(basis) = &config.review_basis {
            route_model.selected_model_for_invocation(
                &crate::AgentInvocationContext {
                    run_id: run_id.to_string(),
                    category: config.category.clone(),
                    review_basis: Some(basis.clone()),
                    ..Default::default()
                },
                role,
            )
        } else {
            route_model.selected_model(role, config.category.as_deref())
        };
        let (phase_tx, phase_rx) = watch::channel(AgentRunPhase::Pending);
        let (message_count_tx, message_count_rx) = watch::channel(0);
        let (inbox_tx, inbox_rx) = mpsc::channel(INBOX_CAPACITY);
        let user_inbox = Arc::new(UserInbox::with_adoption_notifier(
            self.shared.input_adoption_changed.clone(),
        ));
        let inbox_rx = crate::runtime::user_inbox::InboxReceiver::new(inbox_rx, &user_inbox);
        let cancel_rx = execution.cancel_tx.subscribe();
        let (compact_tx, compact_rx) = watch::channel(0_u64);
        let (model_preference_tx, model_preference_rx) =
            watch::channel(config.model_preference.clone());
        let (result_tx, result_rx) = watch::channel(None::<String>);
        let compaction_busy = Arc::new(AtomicBool::new(false));
        let phase_tx_entry = phase_tx.clone();
        let mailbox = Arc::new(RunMailbox::new());
        let mailbox_version_rx = mailbox.subscribe_version();
        let pending_reference_id = restored
            .as_ref()
            .and_then(|state| state.pending_reference_id.as_deref())
            .or_else(|| {
                handoff
                    .as_ref()
                    .and_then(|handoff| handoff.pending_reference_id.as_deref())
            });
        let pending_reference = match self.resolve_pending_reference(pending_reference_id) {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(%run_id, %error, "assistant reference restore failed");
                None
            }
        };
        let task = RunTask {
            recovery_model: Some(Arc::clone(&route_model)),
            startup_failure: execution
                .startup_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take(),
            publication: execution.publication(),
            ancestry,
            turn,
            run_id,
            role,
            prompt,
            start: if history_only {
                crate::agent_loop::RunStart::Resume
            } else {
                crate::agent_loop::RunStart::WithInput
            },
            config: config.clone(),
            parent,
            mailbox: Arc::clone(&mailbox),
            handoff,
            restored: None,
            initial_prompt_id,
        };
        let task = match restored {
            Some(restored) => restored.attach_to(task),
            None => task,
        };
        let channels = LoopChannels {
            phase_tx,
            message_count_tx,
            inbox_rx,
            user_inbox: Arc::clone(&user_inbox),
            cancel_rx,
            mailbox_version_rx,
            compact_rx,
            model_preference_rx,
            compaction_busy: compaction_busy.clone(),
            result_tx,
        };
        let entry = RunEntry {
            terminal_reason: None,
            idle_turn: None,
            waiting: None,
            role,
            name: name.clone(),
            model,
            config: config.clone(),
            review_thread: None,
            review_source_current,
            parent,
            escalated_from,
            completion_relay,
            completion_notice: crate::mailbox::CompletionNotice::new(
                parent,
                run_id,
                self.shared
                    .next_completion_generation
                    .fetch_add(1, Ordering::Relaxed),
            ),
            phase_tx: phase_tx_entry,
            phase_rx,
            message_count_rx,
            inbox_tx,
            user_inbox,
            pending_reference: Arc::new(Mutex::new(pending_reference)),
            execution,
            compact_tx,
            model_preference_tx,
            result_rx,
            compaction_busy: Arc::clone(&compaction_busy),
            mailbox: Arc::clone(&mailbox),
            archived_waiting: None,
            _join: None,
        };
        Ok(PreparedRunCandidate {
            task,
            channels,
            entry,
            start_capture,
            prompt_origin,
            review_run,
        })
    }

    fn publish_run_candidate(
        &self,
        candidate: PreparedRunCandidate,
        start_gate: Option<watch::Receiver<bool>>,
    ) -> RunId {
        let PreparedRunCandidate {
            mut task,
            channels,
            mut entry,
            start_capture,
            prompt_origin,
            review_run,
        } = candidate;
        let run_id = task.run_id;
        let parent = entry.parent;
        let role = entry.role;
        let name = entry.name.clone();
        entry.config = task.config.clone();
        let config = entry.config.clone();
        let mailbox = Arc::clone(&entry.mailbox);
        let thread =
            self.registration_thread_context(run_id, parent, &lock_runs(&self.shared.runs));
        entry.review_thread =
            self.registration_review_thread(run_id, parent, &lock_runs(&self.shared.runs));
        self.bind_approval_owner(run_id, &config, &entry.execution, thread);
        self.shared
            .review_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id, review_run);
        {
            let mut runs = lock_runs(&self.shared.runs);
            runs.insert(run_id, entry);
            if let Some(restored) = task.restored.as_mut() {
                runs.publish_saved_children(std::mem::take(&mut restored.saved_children));
            }
            // The host wake may have been delayed while the question was answered.
            // Recheck receipts at registration, without any storage read or prefix edit.
            let automatic = self
                .shared
                .question_delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .root_requests
                .contains(&run_id);
            if automatic {
                let has_input = self
                    .shared
                    .held_messages
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&run_id)
                    .is_some_and(|q| {
                        q.iter().any(|m| {
                            !m.observed()
                                && m.question_notice()
                                    .is_none_or(|n| !n.paused.load(Ordering::Acquire))
                        })
                    });
                if !has_input && let Some(restored) = task.restored.as_mut() {
                    restored.turn_completed = true;
                }
            }
            self.release_held_messages(run_id, &mailbox);
            drop(runs);
            if start_gate.is_none() {
                self.schedule_question_recovery(run_id);
            }
        }
        if let Some(parent) = parent {
            // Admission and registration succeeded. Failed/pending admissions
            // never earn credit; the parent consumes this before its next budget check.
            self.shared
                .lanes
                .started
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(parent)
                .or_default()
                .push(run_id.to_string());
        }
        // Registration is the consumption boundary, not provider completion.
        if let Some(reservation) = task
            .restored
            .as_mut()
            .and_then(|state| state.admission_reservation.as_mut())
        {
            reservation.commit();
        }
        if task.restored.is_some() {
            // Lifecycle notices must still be emitted when numeric delivery IDs
            // are exhausted; this separate namespace cannot grant reply authority.
            let message_id = self.allocate_message_id().unwrap_or_else(|_| {
                format!("restored-{}-{}", run_id, task.publication.incarnation())
            });
            self.shared
                .bus
                .emit(Event::new(LifecycleEvent::AgentRunRestored {
                    run_id: run_id.to_string(),
                    restored_by: "user".into(),
                    message_id,
                }));
        }
        self.shared
            .bus
            .emit(Event::new(LifecycleEvent::AgentRunStarted {
                run_id: run_id.to_string(),
                parent_run_id: parent.map(|parent| parent.to_string()),
                agent_name: name.clone(),
                role: role.name().to_lowercase(),
            }));
        // 復元時は保存済みの指示イベントを再生するため、ここでは重複発行しない。
        if task.restored.is_none() {
            self.shared
                .bus
                .emit(Event::new(LifecycleEvent::TaskPromptPublished {
                    run_id: run_id.to_string(),
                    parent_run_id: parent.map(|parent| parent.to_string()),
                    agent_name: name,
                    role: role.name().to_lowercase(),
                    prompt: task.prompt.clone(),
                    user_text: prompt_origin.as_ref().map(|origin| origin.typed.clone()),
                    skills: prompt_origin
                        .map(|origin| origin.skills)
                        .unwrap_or_default(),
                }));
        }
        self.shared
            .bus
            .emit(Event::new(LifecycleEvent::AgentRunStateChanged {
                run_id: run_id.to_string(),
                from: AgentRunPhase::Pending,
                to: AgentRunPhase::Pending,
                reason: Some("registered".to_string()),
                waiting: None,
            }));
        self.shared
            .bus
            .emit(Event::new(LifecycleEvent::BackgroundTaskStarted {
                task_id: run_id.to_string(),
            }));
        let weak = Arc::downgrade(&self.shared);
        let learning = start_gate
            .is_none()
            .then(|| self.prepare_learning(&task))
            .flatten();
        if task.config.learning_internal {
            self.shared.learning_executions.internal_started(run_id);
        }
        let finish = weak.clone();
        let join = tokio::spawn(async move {
            let RunReturn { learning, dispatch: _dispatch } = async move {
            let learning = if let Some(mut gate) = start_gate {
                while !*gate.borrow_and_update() {
                    if gate.changed().await.is_err() {
                        return RunReturn::default();
                    }
                }
                let Some(shared) = weak.upgrade() else {
                    return RunReturn::default();
                };
                let runtime = AgentRuntime { shared };
                let model = task
                    .recovery_model
                    .clone()
                    .unwrap_or_else(|| runtime.shared.model_for(&task.config));
                if model.requires_admission() {
                    let invocation = crate::AgentInvocationContext { sdk_boundary: None,
            summary_stage: Default::default(),
            video_history: Default::default(),
                        model_system_destination: None,
                        btw: None,
                        attempts: None,
                        turn: None,
                        run_id: run_id.to_string(),
                        model_preference: task.config.model_preference.clone(),
                        category: task.config.category.clone(),
                        review_basis: task.config.review_basis.clone(),
                        purpose: event_bus::RequestPurpose::Agent,
                        cache_observation: None,
                    };
                    let mut cancellation = channels.cancel_rx.clone();
                    let admission = crate::panic_capture::catch_panic(async {
                        tokio::select! {
                            biased;
                            _ = cancellation.wait_for(|signal| matches!(signal, RunInterrupt::Stop | RunInterrupt::Cancel)) =>
                                Err(RuntimeError::RunTerminated { run_id: run_id.to_string() }),
                            result = model.admit(&invocation, task.role) => result,
                        }
                    }).await.unwrap_or_else(|panic| Err(RuntimeError::Model { reason: format!("provider admission panicked: {}", panic.message) }));
                    if let Err(error) = admission {
                        task.startup_failure = Some(error.to_string());
                    }
                }
                runtime.schedule_question_recovery(run_id);
                runtime.prepare_learning(&task)
            } else {
                learning
            };
            // Recorded before the agent loop, so no model request or tool call can
            // change the tree first.
            if let Some((thread_id, root)) = start_capture {
                crate::thread_start::record(&weak, thread_id, task.run_id, root).await;
            }
            Self::run_guarded_learning_tail(weak, task, channels, learning).await
            }.await;
            // The run body has returned, but the
            // terminal dispatch guard must outlive the receipts and their
            // runtime reference. Shared can hold the exclusive DB writer lease.
            if let Some(shared) = finish.upgrade() {
                let runtime = AgentRuntime { shared };
                #[cfg(test)]
                if let Ok(execution) = runtime.execution_snapshot(run_id) {
                    runtime.execution_hook(HookPoint::RunReturning, &execution);
                }
                if let Some(entry) = learning {
                    runtime.learning_returned(&entry).await;
                }
                runtime.shared.learning_executions.internal_returned(run_id);
            }
        });
        if let Some(entry) = lock_runs(&self.shared.runs).get_mut(&run_id) {
            entry._join = Some(join);
        }
        run_id
    }

    // Kept for the restore dispatcher; no restore wiring changes in 2b.
    async fn run_guarded(
        weak: Weak<Shared>,
        task: RunTask,
        channels: LoopChannels,
        learning: Option<crate::memory_lifecycle::PendingLearning>,
    ) {
        let RunReturn {
            learning,
            dispatch: _dispatch,
        } = Self::run_guarded_learning_tail(weak.clone(), task, channels, learning).await;
        if let Some(entry) = learning
            && let Some(shared) = weak.upgrade()
        {
            AgentRuntime { shared }.learning_returned(&entry).await;
        }
    }

    async fn run_guarded_learning_tail(
        weak: Weak<Shared>,
        task: RunTask,
        channels: LoopChannels,
        learning: Option<crate::memory_lifecycle::PendingLearning>,
    ) -> RunReturn {
        let run_id = task.run_id;
        let plan_authority = task.mailbox.clone();
        match crate::panic_capture::catch_panic(run_agent(weak.clone(), task, channels)).await {
            Ok(dispatch) => {
                let learning = match (learning, &dispatch) {
                    (Some(learning), Some(dispatch)) => {
                        dispatch
                            .clone()
                            .scope(learning.complete(weak, run_id))
                            .await
                    }
                    (Some(_), None) => {
                        tracing::warn!(%run_id,"learning skipped without terminal dispatch lineage");
                        None
                    }
                    (None, _) => None,
                };
                RunReturn { learning, dispatch }
            }
            Err(panic) => {
                let dispatch = if let Some(shared) = weak.upgrade() {
                    AgentRuntime { shared }
                        .run_panicked(run_id, panic, plan_authority)
                        .await
                } else {
                    None
                };
                RunReturn {
                    learning: None,
                    dispatch,
                }
            }
        }
    }

    pub(crate) fn spawn_lane_root(
        &self,
        run_id: RunId,
        thread_id: &str,
        prompt: String,
        config: RunConfig,
    ) -> Result<(), String> {
        let _retention_admission = self.retention_run_admission(run_id);
        let _dispatch = self
            .dispatch_registration_guard()
            .map_err(|e| e.to_string())?;
        self.bind_thread_root(thread_id, run_id)?;
        crate::thread_lineage::record_chat_root(
            self,
            thread_id,
            run_id,
            Role::Orchestrator,
            &config,
            None,
        );
        self.spawn_run_with_handoff(
            run_id,
            None,
            Role::Orchestrator,
            prompt,
            config,
            RunContinuation::FreshThread(thread_id.into()),
            None,
        );
        Ok(())
    }

    pub(crate) fn reserve_handoff_admission(
        &self,
        source: RunId,
        target: RunId,
    ) -> Arc<ExecutionControl> {
        let _retention_admission = self.retention_run_admission(target);
        #[cfg(test)]
        {
            let execution = lock_runs(&self.shared.runs)
                .get(&source)
                .map(|run| Arc::clone(&run.execution));
            if let Some(execution) = execution {
                self.execution_hook(cancellation::HookPoint::HandoffBeforeReserve, &execution);
            }
        }
        let _ = source;
        {
            let mut intents = self
                .shared
                .spawn_intents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut admissions = self
                .shared
                .admissions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if admissions
                .get(&target)
                .is_some_and(|admission| admission.snapshot().result.is_some())
            {
                let execution = ExecutionControl::new(false);
                AgentRuntime::install_restored_execution(
                    target,
                    None,
                    &mut intents,
                    &mut admissions,
                    &execution,
                );
            }
        }
        self.reserve_admission(target, None)
    }

    pub(crate) fn spawn_prepared_handoff(&self, target: RunId) -> Result<(), String> {
        let _retention_admission = self.retention_run_admission(target);
        if self.inspect_agent(target).is_ok() {
            return Ok(());
        }
        self.restore_committed_handoff(target)?;
        let store = self
            .shared
            .run_store
            .get()
            .ok_or("handoff storage is unavailable")?;
        let bundle = store
            .restore_bundle(target)
            .map_err(|e| e.to_string())?
            .ok_or("handoff seed is missing")?;
        let descriptor: crate::restore::RunRestoreDescriptor =
            serde_json::from_str(&bundle.record.config_json).map_err(|e| e.to_string())?;
        let pending = descriptor.pending_escalation.ok_or("not a handoff seed")?;
        let messages: Vec<providers::Message> =
            serde_json::from_str(&bundle.record.messages_json).map_err(|e| e.to_string())?;
        let prompt = messages
            .first()
            .and_then(|m| m.content.first())
            .and_then(|b| {
                if let providers::ContentBlock::Text { text } = b {
                    Some(text.clone())
                } else {
                    None
                }
            })
            .ok_or("invalid handoff prompt")?;
        let thread = event_bus::escalation_thread_id(&target.to_string());
        self.bind_thread_root(&thread, target)?;
        let config = RunConfig {
            budget: pending.budget.clone().normalize_persisted(),
            lane_scope: descriptor.lane_scope,
            interactive: descriptor.interactive,
            keep_alive: descriptor.keep_alive,
            conversation: true,
            project_root: descriptor.project_root,
            name: descriptor.name,
            ..RunConfig::default()
        };
        self.spawn_run_with_handoff(
            target,
            None,
            Role::Orchestrator,
            prompt,
            config,
            RunContinuation::Handoff(RunHandoff {
                continuity: descriptor.continuity,
                pending_reference_id: descriptor.pending_reference_id,
                source_run_id: pending.source_run_id,
                restored: None,
                seed_revision: bundle.snapshot_revision,
            }),
            Some(ReviewSeed {
                provenance: HostProvenance::PersistedHostSubmission { run_id: target },
                context: self
                    .chat_review_context(store, target)
                    .map_err(|e| e.to_string())?,
            }),
        );
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn spawn_escalated_root(
        &self,
        memo: EscalationMemo,
        source_config: &RunConfig,
        continuity: crate::continuity::Continuity,
        before_spawn: impl FnOnce(),
    ) -> Result<RunId, String> {
        let _retention_admission = self.retention_admission();
        let publication = cancellation::ExecutionControl::new(false).publication();
        let target =
            self.prepare_handoff_to_lane(&memo, source_config, continuity, &publication)?;
        before_spawn();
        self.start_committed_handoff(
            memo.source_run_id,
            &publication.incarnation(),
            source_config,
        )?;
        Ok(target)
    }

    /// エスカレーションで生成された run の移譲元を返す。
    ///
    /// # Errors
    /// run_id が存在しない場合 [`RuntimeError::UnknownRun`] を返す。
    pub fn escalation_source(&self, run_id: RunId) -> Result<Option<RunId>, RuntimeError> {
        Ok(self.entry(run_id)?.escalated_from)
    }

    /// 対話待機中の run へユーザーメッセージを送る。
    pub fn send_message(&self, run_id: RunId, text: String) -> Result<(), RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        self.send_user_input(run_id, text, None)
    }

    /// Send host input. `submission_id` is the host's ID for it (a UUID); the
    /// runtime generates one when absent. Its delivery receipt uses that ID.
    ///
    /// # Errors
    /// [`RuntimeError::RunTerminated`] once the run stopped accepting input, or
    /// a persistence error; a refused message leaves no evidence or receipt.
    pub fn send_user_input(
        &self,
        run_id: RunId,
        text: String,
        submission_id: Option<String>,
    ) -> Result<(), RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        self.send_inbox_message(
            run_id,
            HostPrompt::plain(text),
            true,
            None,
            submission_id,
            crate::ModelPreferenceUpdate::Keep,
            None,
        )
    }

    pub(crate) fn send_internal_message(
        &self,
        run_id: RunId,
        text: String,
    ) -> Result<(), RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        self.send_inbox_message(
            run_id,
            HostPrompt::plain(text),
            false,
            None,
            None,
            crate::ModelPreferenceUpdate::Keep,
            None,
        )
    }

    /// [`Self::send_internal_message`] for a finished-evaluation notice, tied to its group.
    fn send_internal_notice(
        &self,
        run_id: RunId,
        text: String,
        link: Option<&evaluation_waits::NoticeLink<'_>>,
    ) -> Result<(), RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        self.send_inbox_message(
            run_id,
            HostPrompt::plain(text),
            false,
            None,
            None,
            crate::ModelPreferenceUpdate::Keep,
            link,
        )
    }

    /// Deliver a host notice, such as a finished evaluation (ADR 0036), to the
    /// first live interactive run among `run_id`, its ancestors and then newer
    /// runs of the same conversation, so a run that would end without reading
    /// it is skipped. The notice wakes a waiting run without user authority.
    ///
    /// # Errors
    /// [`RuntimeError::UnknownRun`] for an unregistered run, otherwise the
    /// last delivery error, [`RuntimeError::RunTerminated`] when none was tried.
    pub fn deliver_notice(&self, run_id: RunId, text: &str) -> Result<RunId, RuntimeError> {
        self.deliver_notice_linked(run_id, text, None)
    }

    pub(crate) fn deliver_notice_linked(
        &self,
        run_id: RunId,
        text: &str,
        link: Option<&evaluation_waits::NoticeLink<'_>>,
    ) -> Result<RunId, RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        self.deny_deleted_run(&run_id.to_string())?;
        let candidates = {
            let runs = lock_runs(&self.shared.runs);
            if !runs.contains_key(&run_id) {
                return Err(unknown_run(run_id));
            }
            let mut lineage = Vec::new();
            let mut next = Some(run_id);
            while let Some(id) = next {
                let Some(entry) = runs.get(&id) else { break };
                lineage.push(id);
                next = entry.parent;
            }
            let conversation = lineage
                .last()
                .and_then(|root| runs.get(root))
                .map(|root| root.name.clone())
                .filter(|name| name.starts_with("chat:"));
            let mut later: Vec<RunId> = runs
                .iter()
                .filter(|(id, entry)| {
                    entry.parent.is_none()
                        && Some(&entry.name) == conversation.as_ref()
                        && !lineage.contains(id)
                })
                .map(|(id, _)| *id)
                .collect();
            later.sort_by(|a, b| b.cmp(a));
            lineage
                .into_iter()
                .chain(later)
                .filter(|id| {
                    runs.get(id).is_some_and(|entry| {
                        entry.config.interactive
                            && !matches!(
                                *entry.phase_rx.borrow(),
                                AgentRunPhase::Stopped | AgentRunPhase::Done | AgentRunPhase::Error
                            )
                    })
                })
                .collect::<Vec<_>>()
        };
        let mut failure = RuntimeError::RunTerminated {
            run_id: run_id.to_string(),
        };
        for candidate in candidates {
            // Only the starter's own copy of the notice is tied to its group.
            let link = link.filter(|link| link.run == candidate);
            match self.send_internal_notice(candidate, text.to_owned(), link) {
                Ok(()) => return Ok(candidate),
                Err(error) => failure = error,
            }
        }
        Err(failure)
    }

    /// Stops the next host send of `run_id` once it holds its channel permit and before
    /// it persists or queues anything. For tests.
    #[doc(hidden)]
    #[cfg(any(test, feature = "idle-test-support"))]
    pub fn pause_next_host_send(&self, run_id: RunId) -> Result<HostSendPause, RuntimeError> {
        let inbox = Arc::clone(&self.entry(run_id)?.user_inbox);
        let control = inbox.pause_next_send(user_inbox::SendPausePoint::AfterReserve);
        Ok(HostSendPause {
            reached: control.reached,
            resume: control.resume,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn send_inbox_message(
        &self,
        run_id: RunId,
        host: HostPrompt,
        trusted_user: bool,
        initial_goal: Option<(String, Vec<String>)>,
        submission_id: Option<String>,
        model_preference_update: crate::ModelPreferenceUpdate,
        notice_link: Option<&evaluation_waits::NoticeLink<'_>>,
    ) -> Result<(), RuntimeError> {
        self.validate_run_mutation(run_id)?;
        let phase = *self.entry(run_id)?.phase_rx.borrow();
        if matches!(
            phase,
            AgentRunPhase::Stopped | AgentRunPhase::Done | AgentRunPhase::Error
        ) {
            return Err(RuntimeError::RunTerminated {
                run_id: run_id.to_string(),
            });
        }
        let (sender, inbox) = {
            let entry = self.entry(run_id)?;
            (entry.inbox_tx.clone(), Arc::clone(&entry.user_inbox))
        };
        // Serialize the synchronous send API per inbox through persistence,
        // review reflection and enqueue. The send mutex is separate from inbox
        // observation to avoid a run-map -> status / send -> run-map lock cycle.
        // Nothing in this closure re-enters the trusted-send serializer.
        let send = || {
            // Internal notices use the same retention/input serializer, but a
            // host-input seal alone does not close their still-live channel.
            // Retention Stop also sets the incarnation interrupt under this lock.
            self.validate_run_mutation(run_id)?;
            // A sealed incarnation has drained its inbox for good: refuse before
            // reserving, persisting or creating a goal.
            if trusted_user && (inbox.sealed() || inbox.status().pending >= INBOX_CAPACITY) {
                return Err(RuntimeError::RunTerminated {
                    run_id: run_id.to_string(),
                });
            }
            let permit = sender
                .try_reserve()
                .map_err(|_| RuntimeError::RunTerminated {
                    run_id: run_id.to_string(),
                })?;
            // A summary an idle compaction is preparing loses to this input from here
            // on, before the receipt is persisted or the input queued.
            if trusted_user {
                inbox.preempt_idle();
            }
            inbox.pause_point(user_inbox::SendPausePoint::AfterReserve);
            let prompt_id = trusted_user.then(|| {
                submission_id
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| providers::RequestTurnContext::unattributed(false).prompt_id)
            });
            if let Some(prompt_id) = &prompt_id {
                let pending = self.persist_pending_reference(run_id)?;
                self.record_host_input(run_id, &host, pending.as_ref(), prompt_id)?;
                if let Some(pending) = pending {
                    match self.take_pending_reference(run_id, pending.token) {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            tracing::debug!(%run_id, "newer assistant reference remains pending")
                        }
                        Err(error) => {
                            tracing::warn!(%run_id, %error, "assistant reference take failed")
                        }
                    }
                }
            }
            if let Some((objective, criteria)) = initial_goal {
                let created = self
                    .goal_thread(run_id)
                    .ok_or_else(crate::CorruptContextError::missing_thread_binding)
                    .and_then(|thread| {
                        self.create_thread_goal(&thread, run_id, objective, criteria)
                            .map_err(crate::CorruptContextError::goal_rejected)
                    });
                if let Err(cause) = created {
                    // The receipt is already accepted but the input never queues.
                    if let Some(prompt_id) = &prompt_id {
                        self.settle_host_inputs(
                            run_id,
                            &[storage::HostInputTransition::new(
                                prompt_id.clone(),
                                storage::HostInputStatus::Dropped,
                                Some("goal_rejected"),
                            )],
                        );
                    }
                    return Err(RuntimeError::RunRestoreFailed {
                        run_id: run_id.to_string(),
                        reason: crate::RunRestoreFailure::CorruptContext(cause),
                    });
                }
            }
            // Invalidate the old check before the model can consume new host input.
            if trusted_user {
                self.goal_user_input(run_id, &host.typed);
            }
            let input_id = prompt_id
                .clone()
                .unwrap_or_else(|| providers::RequestTurnContext::unattributed(false).prompt_id);
            self.queue_intent_input(
                run_id,
                crate::quiesce::DurableInput {
                    id: input_id.clone(),
                    text: host.prompt.clone(),
                    trusted_user,
                    model_preference_update: model_preference_update.clone(),
                },
            )?;
            let enqueue = |seq| {
                // The starter's `wait` must see the group finished no later than this
                // input wakes it, so both happen inside this one step.
                if let Some(link) = notice_link {
                    link.enqueue(&input_id);
                }
                permit.send((
                    host.prompt.clone(),
                    trusted_user,
                    Some(input_id.clone()),
                    seq,
                    model_preference_update.clone(),
                ));
                Ok::<_, RuntimeError>(())
            };
            // Linearize attachment invalidation with successful input delivery,
            // not the later Running publication. No storage runs under this lock.
            let mut runs = lock_runs(&self.shared.runs);
            if trusted_user {
                inbox.enqueue(prompt_id.as_deref(), enqueue)?;
            } else {
                enqueue(0)?;
            }
            if let Some(turn) = runs
                .get_mut(&run_id)
                .and_then(|entry| entry.idle_turn.as_mut())
            {
                turn.attachable = false;
            }
            Ok::<_, RuntimeError>(())
        };
        if trusted_user {
            inbox.pause_point(user_inbox::SendPausePoint::BeforeLock);
            inbox.serialize_trusted_send(send)?;
        } else {
            inbox.serialize_trusted_send(send)?;
        }
        Ok(())
    }

    /// Move receipts out of `Accepted` without a snapshot and notify. A failure
    /// leaves them accepted for later reconciliation and is reported.
    pub(crate) fn settle_host_inputs(
        &self,
        run_id: RunId,
        transitions: &[storage::HostInputTransition],
    ) {
        if transitions.is_empty() {
            return;
        }
        let Some(store) = self.shared.run_store.get() else {
            return;
        };
        match store.handle.transition_host_inputs(transitions) {
            Ok(applied) => self.emit_host_input_transitions(run_id, &applied),
            Err(error) => self.host_input_diagnostic(run_id, &error.to_string()),
        }
    }

    /// Notify committed receipt changes; the receipt itself stays authoritative.
    pub(crate) fn emit_host_input_transitions(
        &self,
        run_id: RunId,
        applied: &[storage::HostInputTransition],
    ) {
        for transition in applied {
            let run_id = run_id.to_string();
            let prompt_id = transition.prompt_id.clone();
            let reason = transition.reason.clone();
            let event = match transition.status {
                storage::HostInputStatus::Delivered => {
                    LifecycleEvent::HostInputDelivered { run_id, prompt_id }
                }
                storage::HostInputStatus::Dropped => LifecycleEvent::HostInputDropped {
                    run_id,
                    prompt_id,
                    reason,
                },
                storage::HostInputStatus::Unknown => LifecycleEvent::HostInputUnknown {
                    run_id,
                    prompt_id,
                    reason,
                },
                storage::HostInputStatus::Accepted | storage::HostInputStatus::Withdrawn => {
                    continue;
                }
            };
            self.shared.bus.emit(Event::new(event));
        }
    }

    pub(crate) fn host_input_diagnostic(&self, run_id: RunId, detail: &str) {
        self.shared.bus.emit(Event::new(event_bus::DiagnosticEvent {
            source: "agent_runtime".into(),
            severity: event_bus::DiagnosticSeverity::Warning,
            code: event_bus::event::diagnostic_codes::HOST_INPUT_RECEIPT_FAILED.into(),
            detail: format!("Input delivery receipts could not be settled: {detail}"),
            run_id: Some(run_id.to_string()),
            thread_id: None,
            call_id: None,
        }));
    }

    /// Delivery receipts for the given submission IDs, after every earlier write.
    /// Without storage there are no receipts.
    ///
    /// # Errors
    /// Storage that is closed or failing.
    pub fn host_input_receipts(
        &self,
        prompt_ids: &[String],
    ) -> Result<Vec<storage::HostInputReceipt>, storage::StorageError> {
        match self.shared.run_store.get() {
            Some(store) => store.handle.host_input_receipts(prompt_ids),
            None => Ok(Vec::new()),
        }
    }

    /// The runs among `run_ids` that were deleted with their thread. A deleted run stays
    /// listed after its rows are reclaimed. Without storage nothing is deleted.
    ///
    /// # Errors
    /// Storage that is closed or failing.
    pub fn deleted_runs(&self, run_ids: &[String]) -> Result<Vec<String>, storage::StorageError> {
        match self.shared.run_store.get() {
            Some(store) => store.handle.tombstoned_runs(run_ids),
            None => Ok(Vec::new()),
        }
    }

    /// Core-side read projection access. No bodies are resolved unless the reader asks.
    pub fn with_storage_reader<T>(
        &self,
        read: impl FnOnce(&storage::Database) -> Result<T, storage::StorageError>,
    ) -> Result<Option<T>, storage::StorageError> {
        self.shared
            .run_store
            .get()
            .map(|store| store.with_database(read))
            .transpose()
    }

    pub fn open_storage_reader(&self) -> Option<Result<storage::Database, storage::StorageError>> {
        self.shared
            .run_store
            .get()
            .map(|store| storage::Database::open_read_only(&store.db_path))
    }

    /// Subscribe to local durable event commits without changing persistence.
    pub fn observe_event_commits(&self, observer: &Arc<dyn Fn() + Send + Sync>) {
        if let Some(store) = self.shared.run_store.get() {
            store.handle.observe_event_commits(observer);
        }
    }

    /// The core event bus, shared by host projections and the approval registry.
    pub fn event_bus(&self) -> Arc<EventBus> {
        Arc::clone(&self.shared.bus)
    }

    /// Whether this runtime persists runs. Without a run store nothing a host records
    /// outlives the process, and nothing is ever deleted by retention.
    pub fn has_run_store(&self) -> bool {
        self.shared.run_store.get().is_some()
    }

    /// Keep a fingerprint of an accepted chat message so a resend under the same
    /// submission id can be recognised after a restart, with the `edit` data a client needs
    /// to edit or restore it. The first record for an id stays;
    /// returns whether this call stored it. Without storage nothing is kept.
    ///
    /// # Errors
    /// Storage that is closed, failing or has the run tombstoned.
    pub fn record_host_chat_submission(
        &self,
        submission: &storage::HostChatSubmission,
        edit: Option<&storage::HostChatSubmissionEdit>,
    ) -> Result<bool, storage::StorageError> {
        let _retention_admission = self.retention_admission();
        match self.shared.run_store.get() {
            Some(store) => store.handle.record_host_chat_submission(submission, edit),
            None => Ok(false),
        }
    }

    /// The recorded chat submissions among `submission_ids`, after every earlier write;
    /// one whose run was deleted is reported as such, without its content. Without
    /// storage there are none.
    ///
    /// # Errors
    /// Storage that is closed or failing.
    pub fn host_chat_submissions(
        &self,
        submission_ids: &[String],
    ) -> Result<Vec<storage::HostChatSubmissionState>, storage::StorageError> {
        match self.shared.run_store.get() {
            Some(store) => store.handle.host_chat_submissions(submission_ids),
            None => Ok(Vec::new()),
        }
    }

    /// What the runtime recorded for each given submission: the host's own
    /// words and the names of the skills it attached, as fixed when it accepted
    /// the message. Hosts show this rather than their own copy. Submissions
    /// without a receipt are skipped; without storage there are none.
    ///
    /// # Errors
    /// Storage that is closed or failing.
    pub fn host_input_origins(
        &self,
        prompt_ids: &[String],
    ) -> Result<Vec<storage::HostInputOrigin>, storage::StorageError> {
        match self.shared.run_store.get() {
            Some(store) => {
                // Order this read after every acceptance already queued.
                store.handle.host_input_receipts(prompt_ids)?;
                store.host_input_origins(prompt_ids)
            }
            None => Ok(Vec::new()),
        }
    }

    /// Mark a run's accepted receipts `Unknown` when the host has proven that
    /// no live incarnation can still read them (for example an orphaned run
    /// found at startup through the owner registry).
    ///
    /// # Errors
    /// A closed or failing storage writer.
    pub fn mark_unreachable_host_inputs(
        &self,
        run_id: &str,
        reason: &str,
    ) -> Result<Vec<String>, storage::StorageError> {
        let Some(store) = self.shared.run_store.get() else {
            return Ok(Vec::new());
        };
        let changed = store.handle.mark_host_inputs_unknown(run_id, reason)?;
        if let Ok(run) = crate::meta::parse_run_id(run_id) {
            let applied: Vec<_> = changed
                .iter()
                .map(|id| {
                    storage::HostInputTransition::new(
                        id.clone(),
                        storage::HostInputStatus::Unknown,
                        Some(reason),
                    )
                })
                .collect();
            self.emit_host_input_transitions(run, &applied);
        }
        Ok(changed)
    }

    /// Admission and registration share the execution identity. An old terminal
    /// RunEntry must not hide a newer admission that has not registered yet.
    pub fn host_input_run_is_live(&self, run: RunId) -> bool {
        let intents = self
            .shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let admissions = self
            .shared
            .admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runs = lock_runs(&self.shared.runs);
        let Some(execution) = cancellation::current_execution(run, &intents, &admissions, &runs)
        else {
            return false;
        };
        admissions.get(&run).is_some_and(|admission| {
            Arc::ptr_eq(&admission.execution, &execution) && admission.snapshot().result.is_none()
        }) || runs.get(&run).is_some_and(|entry| {
            Arc::ptr_eq(&entry.execution, &execution)
                && (matches!(
                    *entry.phase_rx.borrow(),
                    AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
                ) || entry._join.as_ref().is_some_and(|join| !join.is_finished()))
        })
    }

    /// Only the thread owner may call this after excluding other live owners.
    /// Serialize the negative liveness check and settlement with explicit
    /// restoration of this run, without holding global locks during SQLite I/O.
    /// Returns the submission IDs storage actually changed to Unknown, allowing
    /// callers to update an existing receipt batch without a second read.
    pub fn reconcile_orphaned_host_inputs(
        &self,
        run: RunId,
    ) -> Result<Vec<String>, storage::StorageError> {
        let _restore_guard = self.shared.run_store.get().map(|store| {
            store
                .restore_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let gate = self.stop_restore_gate(run);
        let _guard = gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.host_input_run_is_live(run) {
            return self.mark_unreachable_host_inputs(&run.to_string(), "orphaned_host");
        }
        Ok(Vec::new())
    }

    /// Observe accepted follow-ups that have not entered the agent's context.
    pub fn follow_up_status(&self, run_id: RunId) -> Result<FollowUpStatus, RuntimeError> {
        let entry = self.entry(run_id)?;
        let mut status = entry.user_inbox.status();
        status.closed = entry.inbox_tx.is_closed();
        Ok(status)
    }

    /// Withdraw only input not yet adopted by the agent. The next-request cut
    /// does not consume input. Successful withdrawal is durable before returning.
    pub fn withdraw_follow_up(&self, run_id: RunId, prompt_id: &str) -> Result<(), RuntimeError> {
        self.validate_run_mutation(run_id)?;
        let inbox = Arc::clone(&self.entry(run_id)?.user_inbox);
        inbox.withdraw(prompt_id, || {
            let store = self
                .shared
                .run_store
                .get()
                .ok_or_else(|| Self::review_error(run_id, "storage is not configured"))?;
            let transition = storage::HostInputTransition::new(
                prompt_id,
                storage::HostInputStatus::Withdrawn,
                None,
            );
            let applied = store
                .handle
                .transition_host_inputs(&[transition])
                .map_err(|error| Self::review_error(run_id, error))?;
            if applied.is_empty() {
                return Err(user_inbox::FollowUpWithdrawalError::AlreadyConsumed.into());
            }
            let execution = self.execution_snapshot(run_id)?;
            self.shared
                .quiesce
                .update(
                    run_id,
                    &execution.publication().incarnation(),
                    Some(store),
                    |intent| {
                        intent.inputs.retain(|input| input.id != prompt_id);
                    },
                )
                .map_err(crate::quiesce::runtime::error)?;
            Ok(())
        })
    }

    pub fn withdraw_invocation_input_for_clean_stop(
        &self,
        run: RunId,
        submission: &str,
    ) -> Result<(), RuntimeError> {
        if !self.clean_stop_requested() || self.clean_retiring() {
            return Err(RuntimeError::RestartBusy);
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or(RuntimeError::RestartBusy)?;
        let verify = || {
            let rows = store
                .with_database(|db| db.host_input_receipts(&[submission.into()]))
                .map_err(crate::quiesce::runtime::error)?;
            let [receipt] = rows.as_slice() else {
                return Err(RuntimeError::RestartBusy);
            };
            if receipt.run_id != run.to_string() {
                return Err(RuntimeError::RestartBusy);
            }
            Ok(receipt.status)
        };
        if verify()? == storage::HostInputStatus::Accepted {
            let result = self.withdraw_follow_up(run, submission);
            match verify()? {
                storage::HostInputStatus::Delivered | storage::HostInputStatus::Withdrawn => {}
                _ => result.and(Err(RuntimeError::RestartBusy))?,
            }
        }
        Ok(())
    }

    /// Deliver queued follow-ups before the next model request, without cancelling
    /// an in-flight response or tool. This does not send a new message.
    pub fn deliver_follow_ups_next_turn(&self, run_id: RunId) -> Result<(), RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        let inbox = self.entry(run_id)?.user_inbox.clone();
        inbox.serialize_trusted_send(|| {
            self.validate_run_mutation(run_id)?;
            if inbox.sealed() || self.entry(run_id)?.inbox_tx.is_closed() {
                return Err(RuntimeError::RunTerminated {
                    run_id: run_id.to_string(),
                });
            }
            inbox.request_next_turn();
            Ok(())
        })
    }

    /// run を停止する。停止後は復元により再開できる。
    ///
    /// admission 待機中の run は未登録のため、停止の代わりに admission をキャンセルする。
    ///
    /// # Errors
    /// run_id が存在しない場合 [`RuntimeError::UnknownRun`] を返す。
    pub fn stop(&self, run_id: RunId, scope: StopScope) -> Result<(), RuntimeError> {
        let delivery = crate::quiesce::StopDelivery::new(self, run_id, scope);
        if let Some(boundary) = self.shared.stop_boundary.get() {
            // Enter the outer lifecycle lock before taking any runtime lock.
            boundary.stop(delivery)
        } else {
            delivery.deliver()
        }
    }

    /// Stop the subtree of `run_id` (the run itself included), but only if the run is not live
    /// and its live descendants are exactly `expected_live` when the targets are enumerated. The
    /// check precedes the restore gates and terminal dispatch, so a refusal changes nothing,
    /// a pending restart preparation included.
    ///
    /// # Errors
    /// [`RuntimeError::StopTargetChanged`] when the live set differs (nothing was stopped);
    /// otherwise as [`Self::stop`].
    pub fn stop_subtree_observed(
        &self,
        run_id: RunId,
        expected_live: &[RunId],
    ) -> Result<(), RuntimeError> {
        let delivery = crate::quiesce::StopDelivery::new(self, run_id, StopScope::Subtree)
            .expecting_live_descendants(expected_live.to_vec());
        if let Some(boundary) = self.shared.stop_boundary.get() {
            boundary.stop(delivery)
        } else {
            delivery.deliver()
        }
    }

    /// The teardown owner has selected shutdown. Wait for any earlier resume
    /// without holding the operator's host/coordinator locks.
    pub fn stop_for_shutdown(&self, run_id: RunId, scope: StopScope) -> Result<(), RuntimeError> {
        crate::quiesce::StopDelivery::new(self, run_id, scope).deliver_for_shutdown()
    }

    /// Stop an eligible retention member only at an idle chat boundary. The owner
    /// first passes common read-only deletion checks for the whole closure. This
    /// uses the existing lifecycle boundary/token/durable intent path, outside host locks.
    pub fn stop_retention_idle(
        &self,
        run: RunId,
        before: &[(String, crate::thread_retention::gate::GateStamp)],
    ) -> Result<(), RuntimeError> {
        self.deny_deleted_run(&run.to_string())?;
        let (inbox, incarnation) = {
            let entry = self.entry(run)?;
            (
                entry.user_inbox.clone(),
                entry.execution.publication().incarnation(),
            )
        };
        // Input-first is visible in queues; stop-first seals before a receipt.
        inbox.serialize_trusted_send(|| {
            let _admission = self
                .shared
                .retention_gate
                .try_enter_unchanged(before, format!("r:{run}"))
                .ok_or(RuntimeError::RestartBusy)?;
            self.deny_deleted_run(&run.to_string())?;
            let delivery = crate::quiesce::StopDelivery::new(self, run, StopScope::SelfOnly)
                .expecting_incarnation(incarnation)
                .between_turns_only();
            if let Some(boundary) = self.shared.stop_boundary.get() {
                boundary.stop(delivery)
            } else {
                delivery.deliver()
            }
        })
    }

    /// The incarnation of the execution `run` has now. A resume of the same run
    /// id makes a new one, so a caller that started a run keeps this to tell its
    /// own execution from a later one.
    ///
    /// # Errors
    /// [`RuntimeError::UnknownRun`] when the run has no execution.
    pub fn run_incarnation(&self, run_id: RunId) -> Result<String, RuntimeError> {
        Ok(self.execution_snapshot(run_id)?.publication().incarnation())
    }

    /// Stop `run_id` only while its execution is still `incarnation`. The check
    /// and the stop happen under the run's restore gate, which a resume of the
    /// same run also takes, so a resume cannot slip in between. A run that has
    /// moved on to another incarnation is left alone, subtree included.
    ///
    /// # Errors
    /// [`RuntimeError::RunTerminated`] when the run is no longer that
    /// incarnation (nothing was stopped); otherwise as [`Self::stop`].
    pub fn stop_incarnation(
        &self,
        run_id: RunId,
        incarnation: &str,
        scope: StopScope,
    ) -> Result<(), RuntimeError> {
        let delivery = crate::quiesce::StopDelivery::new(self, run_id, scope)
            .expecting_incarnation(incarnation.to_owned());
        if let Some(boundary) = self.shared.stop_boundary.get() {
            boundary.stop(delivery)
        } else {
            delivery.deliver()
        }
    }

    pub(crate) fn stop_targets(&self, run: RunId, scope: StopScope) -> Vec<RunId> {
        let mut targets = match scope {
            StopScope::SelfOnly => vec![run],
            StopScope::Subtree => self.run_subtree_ids(run).into_iter().collect(),
        };
        targets.sort_unstable();
        targets
    }

    pub(crate) fn lock_stop_targets<'a>(
        &self,
        targets: &[RunId],
        gates: &'a [Arc<Mutex<()>>],
        nonblocking: bool,
    ) -> Result<Vec<std::sync::MutexGuard<'a, ()>>, RuntimeError> {
        // Renewals take only their own gate. Sort subtree stops so overlapping
        // stops agree on lock order, without waiting for unrelated chat storage.
        targets
            .iter()
            .zip(gates)
            .map(|(_target, gate)| {
                if nonblocking {
                    return match gate.try_lock() {
                        Ok(guard) => Ok(guard),
                        Err(std::sync::TryLockError::Poisoned(error)) => Ok(error.into_inner()),
                        Err(std::sync::TryLockError::WouldBlock) => Err(RuntimeError::RestartBusy),
                    };
                }
                #[cfg(test)]
                {
                    Ok(self.lock_stop_test_gate(*_target, gate))
                }
                #[cfg(not(test))]
                {
                    Ok(gate
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner))
                }
            })
            .collect()
    }

    pub(crate) fn stop_with_dispatch(
        &self,
        run_id: RunId,
        targets: &[RunId],
        expected: Option<&str>,
        between_turns_only: bool,
    ) -> Result<(), RuntimeError> {
        // The caller retains the restore gates, pinning the current incarnation.
        if let Some(expected) = expected
            && self.execution_snapshot(run_id)?.publication().incarnation() != expected
        {
            return Err(RuntimeError::RunTerminated {
                run_id: run_id.to_string(),
            });
        }
        for target in targets {
            self.ensure_no_saved_compaction(*target)?;
        }
        let paused = {
            let indexes = self
                .shared
                .spawn_intents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            targets
                .iter()
                .filter_map(|id| {
                    indexes.get(id).and_then(|index| {
                        index.paused_recovery.as_ref().map(|paused| {
                            (
                                *id,
                                (paused.old_incarnation.clone(), index.execution.clone()),
                            )
                        })
                    })
                })
                .collect::<HashMap<_, _>>()
        };
        // Stop gates pin these identities, without a database wait under runs.
        for (id, (old, execution)) in &paused {
            if let Some(execution) = execution {
                execution.stop_admission();
            }
            self.fence_paused_stop(*id, old, crate::quiesce::StopReason::OperatorStopped)?;
        }
        if !between_turns_only {
            self.goal_work_stopped(run_id);
        }
        // A failed durable Stop remains retryable after its admission settles.
        // The existing creation-intent index is the stable lane identity, not
        // a delayed-write queue.
        let lane_intent_known = self
            .shared
            .lanes
            .creation_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&run_id);
        let mut admissions = self
            .shared
            .admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Keep the same admissions -> runs fence as cancel and registration.
        let mut runs = lock_runs(&self.shared.runs);
        if between_turns_only {
            let pending = admissions
                .get(&run_id)
                .is_some_and(|a| !a.cancelled && a.result.borrow().is_none());
            if pending
                || runs
                    .get(&run_id)
                    .is_none_or(|e| !output::idle::between_turns(e))
            {
                return Err(RuntimeError::RestartBusy);
            }
            let entry = runs.get_mut(&run_id).expect("checked idle run");
            // Stop is not a new child completion and must never wake the parent.
            entry.completion_relay = CompletionRelay::Suppressed;
            entry.user_inbox.seal_serialized();
        }
        if !runs.contains_key(&run_id)
            && !lane_intent_known
            && !paused.contains_key(&run_id)
            && !admissions
                .get(&run_id)
                .is_some_and(|admission| admission.result.borrow().is_none())
        {
            return Err(unknown_run(run_id));
        }
        let mut archived = Vec::new();
        let mut operator_stops = self
            .shared
            .operator_stops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Executions this Stop latched: once it fully succeeds none is an automatic wake
        // failure any more, whichever path (or race with an Error) brought it here.
        let mut latched: Vec<Arc<ExecutionControl>> = Vec::new();
        for &target in targets {
            if paused.contains_key(&target) {
                operator_stops.insert(target);
                latched.extend(
                    paused
                        .get(&target)
                        .and_then(|(_, execution)| execution.clone()),
                );
                continue;
            }
            if let Some(admission) = admissions.get_mut(&target)
                && admission.result.borrow().is_none()
            {
                latched.push(Arc::clone(&admission.execution));
                latched.extend(runs.get(&target).map(|entry| Arc::clone(&entry.execution)));
                admission.cancelled = true;
                if runs.get(&target).is_some_and(|entry| {
                    entry.completion_relay.may_relay()
                        && Arc::ptr_eq(&entry.execution, &admission.execution)
                }) {
                    admission
                        .execution
                        .track_terminal_dispatch(self.shared.dispatch_tails.register(true)?);
                }
                admission.execution.stop_admission();
                let incarnation = admission.execution.publication().incarnation();
                let queued = self.note_fenced_intent_stop(
                    target,
                    &incarnation,
                    crate::quiesce::StopReason::OperatorStopped,
                    runs.get(&target)
                        .is_some_and(|entry| Arc::ptr_eq(&entry.execution, &admission.execution)),
                );
                if queued {
                    admission.finish_queued(target);
                }
            } else if let Some(entry) = runs.get(&target) {
                if entry.archived_waiting.is_some() {
                    if *entry.phase_rx.borrow() == AgentRunPhase::Waiting {
                        archived.push((target, Arc::clone(&entry.execution)));
                        latched.push(Arc::clone(&entry.execution));
                        operator_stops.insert(target);
                    }
                    continue;
                }
                latched.push(Arc::clone(&entry.execution));
                if entry.completion_relay.may_relay() {
                    entry
                        .execution
                        .track_terminal_dispatch(self.shared.dispatch_tails.register(true)?);
                }
                entry.execution.clear_deferred_resume();
                self.note_intent_stop(
                    target,
                    &entry.execution.publication().incarnation(),
                    crate::quiesce::StopReason::OperatorStopped,
                );
                entry.execution.cancel_tx.send_replace(RunInterrupt::Stop);
                entry.execution.approvals.close();
            } else {
                continue;
            }
            // Pending admissions also keep the stop after cancellation releases
            // their snapshot reservation, until the operator explicitly resumes.
            operator_stops.insert(target);
        }
        drop(operator_stops);
        drop(runs);
        drop(admissions);
        // Never wait on durable I/O while holding admissions or runs. The
        // restore gates still pin the selected incarnation against a concurrent
        // explicit resume until both Stop writes have acknowledged.
        let mut failure = None;
        for (run, execution) in archived {
            if let Err(error) = self.retire_archived_waiting(
                run,
                &execution,
                crate::quiesce::StopReason::OperatorStopped,
            ) {
                failure.get_or_insert(error);
            }
        }
        for &target in targets {
            if let Err(error) = self
                .persist_lane_start_cancellation(target, storage::lanes::LANE_START_OPERATOR_STOP)
            {
                failure.get_or_insert_with(|| cancellation::lane_cancellation_error(target, error));
            }
            if let Err(error) = self.persist_lane_delivery_stop(target) {
                failure.get_or_insert(error);
            }
        }
        if failure.is_none() {
            for execution in &latched {
                execution.clear_automatic_wake();
            }
        }
        failure.map_or(Ok(()), Err)
    }

    pub(crate) fn stop_restore_gate(&self, run: RunId) -> Arc<Mutex<()>> {
        let mut gates = self
            .shared
            .stop_restore_gates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(gate) = gates.get(&run).and_then(Weak::upgrade) {
            return gate;
        }
        gates.retain(|_, gate| gate.strong_count() > 0);
        let gate = Arc::new(Mutex::new(()));
        gates.insert(run, Arc::downgrade(&gate));
        gate
    }

    /// Whether the current execution carries a graceful Stop request.
    /// Remains true after it stops, until a new execution replaces it.
    pub fn graceful_stop_requested(&self, run_id: RunId) -> bool {
        self.execution_snapshot(run_id)
            .is_ok_and(|execution| matches!(*execution.cancel_tx.borrow(), RunInterrupt::Stop))
    }

    /// Whether the operator stopped this run and has not resumed its thread root since.
    pub(crate) fn operator_stopped(&self, run_id: RunId) -> bool {
        self.shared
            .operator_stops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&run_id)
    }

    /// The operator resumed this root: its whole tree may be continued again.
    pub(crate) fn lift_operator_stops(&self, root: RunId) {
        let tree = self.run_subtree_ids(root);
        self.shared
            .operator_stops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|run| !tree.contains(run));
    }

    /// Hard-cancel a root and all descendants, fencing even in-flight child spawns.
    /// Unlike [`Self::stop`], cancellation is inherited by future descendants.
    ///
    /// # Errors
    /// Returns [`RuntimeError::UnknownRun`] if the root has no run or spawn intent,
    /// or [`RuntimeError::LaneCancellation`] if a pending lane cannot be durably
    /// cancelled. No success is acknowledged before its intent is blocked.
    pub fn cancel_subtree(&self, run_id: RunId) -> Result<(), RuntimeError> {
        self.with_terminal_dispatch(|| self.cancel_subtree_with_dispatch(run_id))
    }
    fn cancel_subtree_with_dispatch(&self, run_id: RunId) -> Result<(), RuntimeError> {
        let mut targets = self.run_subtree_ids(run_id).into_iter().collect::<Vec<_>>();
        targets.sort_unstable();
        // Ordinary cancellation can interrupt a Continue. Only paused or
        // retained identities need to pin the owner being retired.
        let (paused_targets, archived_targets) = {
            let indexes = self
                .shared
                .spawn_intents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let runs = lock_runs(&self.shared.runs);
            (
                targets
                    .iter()
                    .copied()
                    .filter(|id| indexes.get(id).is_some_and(|i| i.paused_recovery.is_some()))
                    .collect::<HashSet<_>>(),
                targets
                    .iter()
                    .copied()
                    .filter(|id| {
                        runs.get(id).is_some_and(|entry| {
                            entry.archived_waiting.is_some()
                                && *entry.phase_rx.borrow() == AgentRunPhase::Waiting
                        })
                    })
                    .collect::<HashSet<_>>(),
            )
        };
        let mut paused_ids = paused_targets
            .union(&archived_targets)
            .copied()
            .collect::<Vec<_>>();
        paused_ids.sort_unstable();
        let gates = paused_ids
            .iter()
            .map(|run| self.stop_restore_gate(*run))
            .collect::<Vec<_>>();
        let _stop = gates
            .iter()
            .map(|g| g.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
            .collect::<Vec<_>>();
        // Collection and the inherited fence use I -> A -> R. Cancellation of
        // the collected executions happens only after releasing these locks.
        let mut intents = self
            .shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut admissions = self
            .shared
            .admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runs = lock_runs(&self.shared.runs);
        if !intents.contains_key(&run_id)
            && !admissions.contains_key(&run_id)
            && !runs.contains_key(&run_id)
        {
            return Err(unknown_run(run_id));
        }
        let mut cancellations = Vec::new();
        let mut paused_stops = Vec::new();
        let mut archived = Vec::new();
        let subtree = Self::collect_subtree_ids(run_id, &intents, &runs);
        if subtree.iter().any(|id| {
            intents.get(id).is_some_and(|i| i.paused_recovery.is_some())
                && !paused_targets.contains(id)
                || runs.get(id).is_some_and(|entry| {
                    entry.archived_waiting.is_some()
                        && *entry.phase_rx.borrow() == AgentRunPhase::Waiting
                }) && !archived_targets.contains(id)
        }) {
            return Err(RuntimeError::Model {
                reason: "recovery registration raced subtree cancellation; retry cancellation"
                    .into(),
            });
        }
        for &target in &subtree {
            if let Some(execution) =
                cancellation::current_execution(target, &intents, &admissions, &runs)
            {
                if let Some(paused) = intents
                    .get(&target)
                    .and_then(|i| i.paused_recovery.as_ref())
                {
                    paused_stops.push((target, paused.old_incarnation.clone()));
                } else if runs
                    .get(&target)
                    .is_some_and(|entry| entry.archived_waiting.is_some())
                {
                    if archived_targets.contains(&target) {
                        archived.push((target, Arc::clone(&execution)));
                    }
                } else if let Some(admission) = admissions.get_mut(&target)
                    && Arc::ptr_eq(&admission.execution, &execution)
                {
                    admission.cancelled = true;
                    let queued = self.note_fenced_intent_stop(
                        target,
                        &execution.publication().incarnation(),
                        crate::quiesce::StopReason::Cancelled,
                        runs.get(&target)
                            .is_some_and(|entry| Arc::ptr_eq(&entry.execution, &execution)),
                    );
                    if queued {
                        admission.finish_queued(target);
                    }
                } else {
                    self.note_intent_stop(
                        target,
                        &execution.publication().incarnation(),
                        crate::quiesce::StopReason::Cancelled,
                    );
                }
                if runs.get(&target).is_some_and(is_live) {
                    execution.track_terminal_dispatch(self.shared.dispatch_tails.register(true)?);
                }
                cancellations.push(execution);
            }
            let intent = intents.entry(target).or_default();
            intent.cancelled = true;
            intent.cancellation_generation = Arc::new(());
        }
        drop(runs);
        drop(admissions);
        drop(intents);
        let mut paused_error = None;
        for (run, execution) in archived {
            if let Err(error) =
                self.retire_archived_waiting(run, &execution, crate::quiesce::StopReason::Cancelled)
            {
                paused_error.get_or_insert(error);
            }
        }
        for (target, old) in paused_stops {
            if let Err(error) =
                self.fence_paused_stop(target, &old, crate::quiesce::StopReason::Cancelled)
            {
                paused_error = Some(error);
            }
        }
        for execution in &cancellations {
            #[cfg(test)]
            self.execution_hook(cancellation::HookPoint::SubtreeCollected, execution);
            self.cancel_execution(execution);
        }
        {
            // A child whose `Done` kept its SDK session's copy is cancelled now: end it.
            let runs = lock_runs(&self.shared.runs);
            for done in cancellation::cancelled_done_targets(subtree, &runs, &cancellations) {
                providers::provider::release_agent_sdk_run(&done.to_string());
            }
        }
        if let Some(error) = paused_error {
            return Err(error);
        }
        self.persist_lane_start_cancellation(run_id, "cancelled before root start")
            .map_err(|error| cancellation::lane_cancellation_error(run_id, error))
    }

    /// 指定された run 自身を除き、実行中または admission 待機中の全子孫を ID 順で返す。
    pub fn live_descendants(&self, run_id: RunId) -> Vec<RunId> {
        let descendants = self.run_subtree_ids(run_id);
        let mut live = self.live_among(descendants);
        live.retain(|id| *id != run_id);
        live
    }

    /// `ids` のうち実行中または admission 待機中のものを ID 順で返す。
    /// [`Self::live_descendants`] と Stop の観測値照合が同じ判定を使う。
    pub(crate) fn live_among(&self, ids: impl IntoIterator<Item = RunId>) -> Vec<RunId> {
        let admissions = self
            .shared
            .admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runs = lock_runs(&self.shared.runs);
        let mut live: Vec<_> = ids
            .into_iter()
            .filter(|id| {
                admissions
                    .get(id)
                    .is_some_and(|admission| admission.result.borrow().is_none())
                    || runs.get(id).is_some_and(|entry| {
                        matches!(
                            *entry.phase_rx.borrow(),
                            AgentRunPhase::Pending
                                | AgentRunPhase::Running
                                | AgentRunPhase::Waiting
                        )
                    })
            })
            .collect();
        live.sort();
        live
    }

    /// Follow both pre-registration intents and registered parents to a fixed point.
    fn run_subtree_ids(&self, run_id: RunId) -> HashSet<RunId> {
        let intents = self
            .shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runs = lock_runs(&self.shared.runs);
        Self::collect_subtree_ids(run_id, &intents, &runs)
    }

    fn collect_subtree_ids(
        run_id: RunId,
        intents: &HashMap<RunId, cancellation::SpawnIntent>,
        runs: &HashMap<RunId, RunEntry>,
    ) -> HashSet<RunId> {
        let mut descendants = HashSet::from([run_id]);
        loop {
            let before = descendants.len();
            for (id, parent) in intents
                .iter()
                .map(|(id, intent)| (id, intent.parent))
                .chain(runs.iter().map(|(id, entry)| (id, entry.parent)))
            {
                if parent.is_some_and(|parent| descendants.contains(&parent)) {
                    descendants.insert(*id);
                }
            }
            if descendants.len() == before {
                return descendants;
            }
        }
    }

    /// run が終端位相になるまで待機し、最終位相を返す。
    pub async fn wait(&self, run_id: RunId) -> Result<AgentRunPhase, RuntimeError> {
        self.wait_admission(run_id).await?;
        let mut phase_rx = self.entry(run_id)?.phase_rx.clone();
        loop {
            let phase = *phase_rx.borrow_and_update();
            match phase {
                AgentRunPhase::Stopped | AgentRunPhase::Done | AgentRunPhase::Error => {
                    // Terminal publication holds runs until its completion relay finishes.
                    drop(self.entry(run_id)?);
                    return Ok(phase);
                }
                AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting => {}
            }
            if phase_rx.changed().await.is_err() {
                return Ok(*phase_rx.borrow());
            }
        }
    }

    /// run の最終 assistant テキストを返す (未確定なら `None`)。
    ///
    /// 正常終了 (モデルの自然 Stop または finish meta-op) でのみ記録され、
    /// Error / cancel 終端の run は `None` のままである。
    ///
    /// # Errors
    /// run_id が存在しない場合 [`RuntimeError::UnknownRun`] を返す。
    pub fn run_result(&self, run_id: RunId) -> Result<Option<String>, RuntimeError> {
        let entry = self.entry(run_id)?;
        Ok(entry.result_rx.borrow().clone())
    }

    /// Waits until the execution `incarnation` of `run_id` has ended and returns
    /// its final phase, final text and terminal reason (the reason of an `Error`
    /// end), read together. A run id resumed since is another execution:
    /// `Ok(None)` then, whenever that is noticed, and nothing of the new
    /// execution is returned. [`Self::wait`] and [`Self::run_result`] follow the
    /// run id and cannot tell.
    ///
    /// # Errors
    /// As [`Self::wait_admission`], and [`RuntimeError::UnknownRun`] if the run
    /// is not registered.
    pub async fn wait_incarnation(
        &self,
        run_id: RunId,
        incarnation: &str,
    ) -> Result<Option<(AgentRunPhase, Option<String>, Option<String>)>, RuntimeError> {
        if !self.wait_admission_of(run_id, incarnation).await? {
            return Ok(None);
        }
        loop {
            let mut phase_rx = {
                let entry = self.entry(run_id)?;
                if entry.execution.publication().incarnation() != incarnation {
                    return Ok(None);
                }
                let phase = *entry.phase_rx.borrow();
                if matches!(
                    phase,
                    AgentRunPhase::Stopped | AgentRunPhase::Done | AgentRunPhase::Error
                ) {
                    return Ok(Some((
                        phase,
                        entry.result_rx.borrow().clone(),
                        entry.terminal_reason.clone(),
                    )));
                }
                // Terminal publication holds the runs lock, so no end slips in
                // between the check above and this receiver.
                let mut phase_rx = entry.phase_rx.clone();
                phase_rx.borrow_and_update();
                phase_rx
            };
            // The phase changed, or the entry was replaced (its sender dropped).
            let _ = phase_rx.changed().await;
        }
    }

    /// Changes the next completion's selection without interrupting an in-flight request.
    /// `None` restores normal routing and its existing session affinity.
    ///
    /// # Errors
    /// Returns [`RuntimeError::UnknownRun`] if the run is not registered.
    pub fn set_model_preference(
        &self,
        run_id: RunId,
        preference: Option<crate::ModelPreference>,
    ) -> Result<(), RuntimeError> {
        self.validate_run_mutation(run_id)?;
        let entry = self.entry(run_id)?;
        if entry.config.purpose.setup_binding().is_some()
            && entry.config.model_preference != preference
        {
            return Err(RuntimeError::Model {
                reason: "The model of a setup conversation cannot be changed.".into(),
            });
        }
        entry.model_preference_tx.send_replace(preference);
        Ok(())
    }

    /// run の次のターン境界で手動コンテキスト圧縮を要求する。
    pub fn compact(&self, run_id: RunId) -> Result<(), RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        self.ensure_no_saved_compaction(run_id)?;
        self.validate_run_mutation(run_id)?;
        let entry = self.entry(run_id)?;
        if entry.compaction_busy.load(Ordering::Acquire) {
            return Err(RuntimeError::CompactionInFlight {
                run_id: run_id.to_string(),
            });
        }
        entry
            .compact_tx
            .send_modify(|generation| *generation = generation.saturating_add(1));
        Ok(())
    }

    /// run を開始して終端まで待つ簡易 foreground API。
    ///
    /// 委譲元セッションは v0.1 では固定文字列 `runtime` として記録する。
    /// 実行設定 (表示名など) は [`RunConfig`] で委譲先 run へ渡す。
    pub async fn delegate(
        &self,
        role: Role,
        prompt: String,
        config: RunConfig,
    ) -> Result<AgentRunPhase, RuntimeError> {
        let run_id = self.delegate_background(role, prompt, config);
        self.wait_admission(run_id).await?;
        self.shared.bus.emit(Event::new(LifecycleEvent::Delegated {
            session_id: "runtime".to_string(),
            target: run_id.to_string(),
        }));
        self.wait(run_id).await
    }

    /// In-memory context observation for the current execution, if it made a request.
    pub fn run_context_usage(&self, run_id: RunId) -> Option<crate::RunContextUsage> {
        self.entry(run_id)
            .ok()?
            .execution
            .publication()
            .context_usage()
    }

    /// When the current execution's idle compaction is reserved to start, as Unix
    /// milliseconds. `None` when nothing is reserved. Display only; a client never decides
    /// from it whether a compaction runs.
    pub fn run_idle_compact_due(&self, run_id: RunId) -> Option<u64> {
        self.entry(run_id)
            .ok()?
            .execution
            .publication()
            .idle_compact_due()
    }

    /// Whether an Agent request of the run is blocked on a provider slot, or its first request is
    /// held while its profile is stopped by a quota rule. The registry the composition root
    /// shares answers when there is one, so the answer does not depend on which model the
    /// runtime started with; otherwise the model does.
    fn waiting_for_provider_slot(&self, run_id: &str) -> bool {
        self.shared.provider_capacity.get().map_or_else(
            || self.shared.model.waiting_for_provider_slot(run_id),
            |capacity| capacity.is_held_back(run_id),
        )
    }

    /// What a `Running` run is waiting for, if its model request is queued for a resident SDK
    /// place or blocked on a provider slot.
    fn waiting_observation_of_running(
        &self,
        run_id: &RunId,
    ) -> Option<crate::run::WaitingObservation> {
        let run = run_id.to_string();
        if providers::provider::claude_agent_sdk::resident_waiting(&run) {
            Some(crate::run::WaitingObservation::ResidentSession)
        } else {
            self.waiting_for_provider_slot(&run)
                .then_some(crate::run::WaitingObservation::ProviderCapacity)
        }
    }

    /// 登録済み run の要約を ID 順で返す。
    pub fn list_agents(&self) -> Vec<AgentSummary> {
        let runs = lock_runs(&self.shared.runs);
        let mut summaries: Vec<AgentSummary> = runs
            .iter()
            .filter(|(id, _)| self.deny_deleted_run(&id.to_string()).is_ok())
            .map(|(run_id, entry)| {
                let phase = *entry.phase_rx.borrow();
                AgentSummary {
                    run_id: *run_id,
                    parent_run_id: entry.parent,
                    name: entry.name.clone(),
                    role_name: entry.role.name().to_string(),
                    phase,
                    model: entry.model.clone(),
                    category: entry.config.category.clone(),
                    // Read with the phase under the registry lock, and only while the run is
                    // still `Waiting`: a value left by an earlier wait is never shown.
                    waiting: match phase {
                        AgentRunPhase::Waiting => entry.waiting,
                        // A running run whose Agent request is queued for a resident SDK place
                        // (checked first: it holds no request slot while it waits), or blocked
                        // on a provider slot.
                        AgentRunPhase::Running => self.waiting_observation_of_running(run_id),
                        _ => None,
                    },
                    automatic_wake_failure: automatic_wake_failure_of(entry),
                }
            })
            .collect();
        summaries.sort_by_key(|summary| summary.run_id);
        summaries
    }

    /// The incarnation of `run`, when it is a registered root that an automatic wake restarted,
    /// that ended in `Error` and that no Stop has completed since. A read only: the host
    /// accepts a Stop of that shape against exactly this value. An admission whose result is
    /// still undecided (even one already asked to cancel) answers `None`.
    pub fn automatic_wake_failure(&self, run: RunId) -> Option<String> {
        self.deny_deleted_run(&run.to_string()).ok()?;
        let admissions = self
            .shared
            .admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runs = lock_runs(&self.shared.runs);
        if admissions
            .get(&run)
            .is_some_and(|admission| admission.result.borrow().is_none())
        {
            return None;
        }
        runs.get(&run).and_then(automatic_wake_failure_of)
    }

    /// Marks the registered execution of `run` as started by an automatic wake.
    #[cfg(any(test, feature = "test-support"))]
    pub fn mark_automatic_wake_for_test(&self, run: RunId) {
        if let Some(entry) = lock_runs(&self.shared.runs).get(&run) {
            entry.execution.mark_automatic_wake();
        }
    }

    /// run の位相・会話履歴件数・workspace 情報を返す。
    pub fn inspect_agent(&self, run_id: RunId) -> Result<AgentInspection, RuntimeError> {
        self.deny_deleted_run(&run_id.to_string())?;
        let runs = lock_runs(&self.shared.runs);
        let entry = runs.get(&run_id).ok_or_else(|| unknown_run(run_id))?;
        let workspace = self
            .shared
            .workspaces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run_id)
            .cloned()
            .unwrap_or(WorkspaceInspection { active_root: None });
        Ok(AgentInspection {
            run_id,
            role_name: entry.role.name().to_string(),
            phase: *entry.phase_rx.borrow(),
            message_count: *entry.message_count_rx.borrow(),
            workspace: Some(workspace),
        })
    }

    pub(crate) fn validate_run_mutation(&self, run_id: RunId) -> Result<(), RuntimeError> {
        self.deny_deleted_run(&run_id.to_string())?;
        let stopped = self
            .entry(run_id)?
            .execution
            .cancel_tx
            .borrow()
            .is_interrupted();
        if stopped {
            return Err(RuntimeError::RunTerminated {
                run_id: run_id.to_string(),
            });
        }
        Ok(())
    }

    fn bind_approval_owner(
        &self,
        run: RunId,
        _config: &RunConfig,
        execution: &Arc<ExecutionControl>,
        thread: Option<crate::thread_context::TrustedThreadContext>,
    ) {
        let thread = thread.map(|context| context.thread_id().to_owned());
        sandbox::approval::ApprovalRegistry::for_bus(&self.shared.bus).bind_run(
            &run.to_string(),
            thread,
            &execution.approvals,
        );
    }

    pub(crate) fn lane_delivery_phase(&self, run: RunId) -> Option<watch::Receiver<AgentRunPhase>> {
        self.entry(run).ok().map(|r| r.phase_rx.clone())
    }

    fn entry(&self, run_id: RunId) -> Result<RunEntryView<'_>, RuntimeError> {
        self.deny_deleted_run(&run_id.to_string())?;
        let runs = lock_runs(&self.shared.runs);
        if !runs.contains_key(&run_id) {
            return Err(unknown_run(run_id));
        }
        Ok(RunEntryView { runs, run_id })
    }

    /// AgentRun 間メッセージを配送する単一入口。
    ///
    /// 送信者・受信者の存否、自己宛防止、親子関係、メッセージ種別のルールを
    /// 臨界区内で検証し、受理できれば受信者の mailbox に追加してイベントを発行する。
    ///
    /// # Errors
    /// - 送信者または受信者が存在しない: [`RuntimeError::UnknownRun`]
    /// - 自己宛・sibling・無関係: [`RuntimeError::MessageDenied`]
    /// - Steering が親→子でない: [`RuntimeError::MessageDenied`]
    /// - Reply に `reply_to` なし: [`RuntimeError::MessageDenied`]
    /// - Reply の `reply_to` が相関関係と不一致: [`RuntimeError::UnknownMessage`]
    /// - 終端・未登録 run の復元失敗: [`RuntimeError::RunRestoreFailed`]
    /// - mailbox 一杯: [`RuntimeError::MailboxFull`]
    pub fn send_agent_message(
        &self,
        sender: RunId,
        recipient: RunId,
        kind: AgentMessageKind,
        content: impl Into<String>,
        reply_to: Option<String>,
    ) -> Result<String, RuntimeError> {
        let _retention_admission = self.retention_run_admission(recipient);
        let _sender_admission = self.retention_run_admission(sender);
        self.send_with(sender, None, recipient, kind, content.into(), reply_to)
    }

    /// [`Self::send_agent_message`] as the `send` tool of `sender`'s execution. Only such a send,
    /// proved by that execution's fence, continues a finished Claude Agent SDK child.
    pub(crate) fn send_agent_message_as(
        &self,
        sender: RunId,
        sender_execution: &cancellation::PublicationToken,
        recipient: RunId,
        kind: AgentMessageKind,
        content: impl Into<String>,
        reply_to: Option<String>,
    ) -> Result<String, RuntimeError> {
        let _retention_admission = self.retention_run_admission(recipient);
        let _sender_admission = self.retention_run_admission(sender);
        let proof = Some(sender_execution);
        self.send_with(sender, proof, recipient, kind, content.into(), reply_to)
    }

    fn send_with(
        &self,
        sender: RunId,
        proof: Option<&cancellation::PublicationToken>,
        recipient: RunId,
        kind: AgentMessageKind,
        content: String,
        reply_to: Option<String>,
    ) -> Result<String, RuntimeError> {
        self.deny_deleted_run(&recipient.to_string())?;
        self.deny_deleted_run(&sender.to_string())?;
        let _dispatch = self.dispatch_registration_guard()?;
        self.validate_run_mutation(sender)?;
        let live = lock_runs(&self.shared.runs)
            .get(&recipient)
            .is_some_and(|entry| {
                matches!(
                    *entry.phase_rx.borrow(),
                    AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
                )
            });
        let (message_id, message, disposition) = if live {
            self.validate_run_mutation(recipient)?;
            self.prepare_delivery(sender, proof, recipient, kind, content, reply_to)?
        } else {
            self.restore_and_deliver(
                sender,
                proof,
                recipient,
                AgentMessage {
                    message_id: String::new(),
                    sender_run_id: sender.to_string(),
                    recipient_run_id: recipient.to_string(),
                    kind,
                    content,
                    reply_to,
                },
            )?
        };
        self.shared.bus.emit(Event::new(EventKind::AgentMessage(
            AgentMessageEvent::Delivered {
                message,
                disposition,
            },
        )));
        Ok(message_id)
    }

    fn prepare_delivery(
        &self,
        sender: RunId,
        proof: Option<&cancellation::PublicationToken>,
        recipient: RunId,
        kind: AgentMessageKind,
        content: String,
        reply_to: Option<String>,
    ) -> Result<(String, AgentMessage, DeliveryDisposition), RuntimeError> {
        match self.try_live_delivery(
            sender,
            recipient,
            kind.clone(),
            content.clone(),
            reply_to.clone(),
        ) {
            Err(RuntimeError::RunTerminated { .. }) => self.restore_and_deliver(
                sender,
                proof,
                recipient,
                AgentMessage {
                    message_id: String::new(),
                    sender_run_id: sender.to_string(),
                    recipient_run_id: recipient.to_string(),
                    kind,
                    content,
                    reply_to,
                },
            ),
            result => result,
        }
    }

    fn try_live_delivery(
        &self,
        sender: RunId,
        recipient: RunId,
        kind: AgentMessageKind,
        content: String,
        reply_to: Option<String>,
    ) -> Result<MessageDelivery, RuntimeError> {
        let queued = crate::mailbox::QueuedMessage::explicit(AgentMessage {
            message_id: String::new(),
            sender_run_id: sender.to_string(),
            recipient_run_id: recipient.to_string(),
            kind,
            content,
            reply_to,
        });
        self.try_live_queued_delivery(sender, recipient, queued)
            .map(|delivery| delivery.expect("explicit messages cannot be observed completions"))
    }

    /// Keep origin through the final runs-locked enqueue. Observation uses the
    /// same lock, so it either prevents delivery or removes the typed queue item.
    fn try_live_queued_delivery(
        &self,
        sender: RunId,
        recipient: RunId,
        mut queued: crate::mailbox::QueuedMessage,
    ) -> Result<Option<MessageDelivery>, RuntimeError> {
        #[cfg(test)]
        if let Ok(execution) = self.execution_snapshot(recipient) {
            self.execution_hook(HookPoint::LiveMessagePrepared, &execution);
        }
        let mut runs = lock_runs(&self.shared.runs);
        if queued.observed() {
            return Ok(None);
        }
        let kind = queued.message.kind.clone();
        let reply_to = &queued.message.reply_to;
        let sender_entry = runs.get(&sender).ok_or_else(|| unknown_run(sender))?;
        let recipient_entry = runs.get(&recipient).ok_or_else(|| unknown_run(recipient))?;

        if sender == recipient {
            return Err(RuntimeError::MessageDenied {
                sender,
                recipient,
                detail: "自己宛てのメッセージは許可されていません".to_string(),
            });
        }

        let is_parent_to_child = sender_entry.parent == Some(recipient);
        let is_child_to_parent = recipient_entry.parent == Some(sender);

        if kind == AgentMessageKind::Steering && !is_child_to_parent {
            return Err(RuntimeError::MessageDenied {
                sender,
                recipient,
                detail: "steering は親から子へのみ許可されています".to_string(),
            });
        }

        if !is_parent_to_child && !is_child_to_parent {
            return Err(RuntimeError::MessageDenied {
                sender,
                recipient,
                detail: "親子関係のない run 間のメッセージは許可されていません".to_string(),
            });
        }

        let phase = *recipient_entry.phase_rx.borrow();
        if matches!(
            phase,
            AgentRunPhase::Stopped | AgentRunPhase::Done | AgentRunPhase::Error
        ) {
            return Err(RuntimeError::RunTerminated {
                run_id: recipient.to_string(),
            });
        }
        let mut sent = self
            .shared
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let reply_correlation = if kind == AgentMessageKind::Reply {
            let reply_id = reply_to
                .as_ref()
                .ok_or_else(|| RuntimeError::MessageDenied {
                    sender,
                    recipient,
                    detail: "Reply には reply_to が必要です".to_string(),
                })?;
            let record = sent
                .get(reply_id)
                .ok_or_else(|| RuntimeError::UnknownMessage {
                    message_id: reply_id.clone(),
                })?;
            if record.recipient != sender || record.sender != recipient {
                return Err(RuntimeError::UnknownMessage {
                    message_id: reply_id.clone(),
                });
            }
            Some(reply_id.clone())
        } else {
            None
        };

        let message_id = self.allocate_message_id()?;

        queued.message.message_id.clone_from(&message_id);
        let message = queued.message.clone();
        let interrupts_wait = queued.interrupts_wait();
        let mailbox = Arc::clone(&recipient_entry.mailbox);
        if let Err(push_error) = mailbox.try_push_queued(queued) {
            return Err(match push_error {
                PushError::Full => RuntimeError::MailboxFull {
                    run_id: recipient.to_string(),
                },
                PushError::Closed => RuntimeError::RunTerminated {
                    run_id: recipient.to_string(),
                },
            });
        }

        if reply_correlation.is_none() && message.sender_run_id != "runtime" {
            let sender = message.sender_run_id.parse().unwrap_or(sender);
            sent.insert(message_id.clone(), SentRecord { sender, recipient });
        }
        drop(sent);
        if let Some(turn) = runs
            .get_mut(&recipient)
            .and_then(|entry| entry.idle_turn.as_mut())
        {
            turn.attachable = false;
        }
        drop(runs);

        let disposition = match phase {
            AgentRunPhase::Waiting => DeliveryDisposition::Wake,
            AgentRunPhase::Pending | AgentRunPhase::Running => {
                if interrupts_wait && is_child_to_parent {
                    DeliveryDisposition::Steering
                } else {
                    DeliveryDisposition::Aside
                }
            }
            AgentRunPhase::Stopped | AgentRunPhase::Done | AgentRunPhase::Error => unreachable!(),
        };

        Ok(Some((message_id, message, disposition)))
    }

    /// run 自身の待機で mailbox を非消費のまま監視するための参照を返す。
    pub(crate) fn run_mailbox(&self, run_id: RunId) -> Result<Arc<RunMailbox>, RuntimeError> {
        Ok(Arc::clone(&self.entry(run_id)?.mailbox))
    }

    /// `run_id` の inbox に届いているすべての AgentMessage を FIFO 順で取り出す。
    ///
    /// # Errors
    /// run_id が存在しない場合 [`RuntimeError::UnknownRun`] を返す。
    pub fn take_inbox(&self, run_id: RunId) -> Result<Vec<AgentMessage>, RuntimeError> {
        let mailbox = self.run_mailbox(run_id)?;
        let queued = mailbox.drain_queued_where(|_| true);
        for message in &queued {
            self.observe_queued_message(message);
        }
        Ok(queued.into_iter().map(|queued| queued.message).collect())
    }

    #[cfg(test)]
    pub(crate) fn sent_message_recipient(
        &self,
        requester: RunId,
        message_id: &str,
    ) -> Result<RunId, RuntimeError> {
        self.shared
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(message_id)
            .filter(|record| record.sender == requester)
            .map(|record| record.recipient)
            .ok_or_else(|| RuntimeError::UnknownMessage {
                message_id: message_id.to_owned(),
            })
    }

    fn allocate_message_id(&self) -> Result<String, RuntimeError> {
        self.shared
            .next_message_id
            .try_update(Ordering::AcqRel, Ordering::Acquire, |id| id.checked_add(1))
            .map(|id| format!("msg-{id}"))
            .map_err(|_| RuntimeError::Model {
                reason: "message ID allocator exhausted".into(),
            })
    }

    /// An ID for a file-touch notice, from the same allocator as other messages so it
    /// never repeats within a conversation, including after a restart.
    pub(crate) fn allocate_file_touch_message_id(&self) -> Result<String, RuntimeError> {
        self.allocate_message_id()
            .map(|id| id.replacen("msg-", "file-touch-", 1))
    }
}

/// production sandbox と標準ツール群を持つ executor を構築する。
///
/// # Errors
/// sandbox 構築または web tool の network guard 初期化に失敗した場合に返す。
pub fn production_executor(
    bus: Arc<EventBus>,
    policy: &ExecutionPolicy,
    workspace_root: PathBuf,
) -> Result<Arc<ToolExecutor>, RuntimeError> {
    production_executor_with_config(bus, policy, workspace_root, &config::Config::default())
}

pub fn production_executor_with_config(
    bus: Arc<EventBus>,
    policy: &ExecutionPolicy,
    workspace_root: PathBuf,
    config: &config::Config,
) -> Result<Arc<ToolExecutor>, RuntimeError> {
    production_executor_with_host_tools(bus, policy, workspace_root, config, Vec::new())
}

/// The production executor with `host_tools` registered, which every executor a
/// run composes from it inherits.
///
/// # Errors
/// Fails like [`production_executor_with_config`], or when a host tool's schema
/// does not compile.
pub fn production_executor_with_host_tools(
    bus: Arc<EventBus>,
    policy: &ExecutionPolicy,
    workspace_root: PathBuf,
    config: &config::Config,
    host_tools: Vec<Arc<dyn tools::Tool>>,
) -> Result<Arc<ToolExecutor>, RuntimeError> {
    let sandbox_error = |error: sandbox::SandboxError| RuntimeError::Sandbox {
        detail: error.to_string(),
    };
    let sandbox =
        crate::network::build_sandbox(policy, workspace_root.clone()).map_err(sandbox_error)?;
    production_executor_with_prepared_sandbox(bus, workspace_root, config, host_tools, sandbox)
}

/// Planned startup supplies a gated sandbox whose probe runs only after Ready.
pub fn production_executor_with_prepared_sandbox(
    bus: Arc<EventBus>,
    workspace_root: PathBuf,
    config: &config::Config,
    host_tools: Vec<Arc<dyn tools::Tool>>,
    sandbox: Arc<dyn sandbox::Sandbox>,
) -> Result<Arc<ToolExecutor>, RuntimeError> {
    production_executor_with_prepared_sandbox_and_ledger(
        bus,
        workspace_root,
        config,
        host_tools,
        sandbox,
        None,
    )
}

/// Core-only resource composition; executor tools, hooks and run forks share this ledger.
pub fn production_executor_with_prepared_sandbox_and_ledger(
    bus: Arc<EventBus>,
    workspace_root: PathBuf,
    config: &config::Config,
    host_tools: Vec<Arc<dyn tools::Tool>>,
    sandbox: Arc<dyn sandbox::Sandbox>,
    ledger: Option<sandbox::SpawnLedger>,
) -> Result<Arc<ToolExecutor>, RuntimeError> {
    let boundary =
        crate::network::sandbox_boundary(&WorkspaceMounts::shared(workspace_root.clone()))
            .map_err(|e| RuntimeError::Sandbox {
                detail: e.to_string(),
            })?;
    let executor = configured_executor(
        bus,
        sandbox,
        &boundary,
        &config.comment_checker,
        &[workspace_root],
        sandbox::ApprovalPolicy::allow_all(),
        BrowserTools::Configure(&config.tools.browser),
    )?
    .with_host_tools(host_tools)?;
    Ok(Arc::new(match ledger {
        Some(ledger) => executor.with_spawn_ledger(ledger),
        None => executor,
    }))
}

/// Production executor composition, also used after a run builds its own sandbox.
/// Where a composed executor's agent browser tools come from.
pub(crate) enum BrowserTools<'a> {
    /// Launch as `[tools.browser]` sets: the process's first executor.
    Configure(&'a config::BrowserToolsConfig),
    /// Share the parent's browser, so one Chromium serves the process, and
    /// register the parent's host tools.
    Inherit(&'a ToolExecutor),
}

/// File tools are confined to `boundary`, the list the sandbox was built from.
pub(crate) fn configured_executor(
    bus: Arc<EventBus>,
    sandbox: Arc<dyn sandbox::Sandbox>,
    boundary: &sandbox::SandboxBoundary,
    checker_config: &config::CommentCheckerConfig,
    forbidden_roots: &[PathBuf],
    approval_policy: sandbox::ApprovalPolicy,
    browser: BrowserTools<'_>,
) -> Result<ToolExecutor, RuntimeError> {
    let hook = tools::post_edit::CommentChecker::resolve_with_roots(
        Arc::clone(&sandbox),
        checker_config,
        forbidden_roots,
    )
    .map(|checker| Arc::new(checker) as Arc<dyn tools::post_edit::PostEditHook>);
    let executor = ToolExecutor::with_standard_tools_in(
        bus,
        sandbox,
        Some(boundary.workspace_root().to_path_buf()),
    )
    .with_post_edit_hook(hook)
    .with_policy(approval_policy)
    .with_web_tools()
    .and_then(|executor| match browser {
        BrowserTools::Configure(config) => executor.with_browser_tools(config),
        BrowserTools::Inherit(parent) => Ok(executor
            .inherit_agent_browser(parent)
            .inherit_host_tools(parent)),
    })
    .map_err(|error| RuntimeError::NetworkGuard {
        detail: error.to_string(),
    })?;
    executor.set_file_boundary(boundary);
    Ok(executor)
}

struct RunEntryView<'a> {
    runs: MutexGuard<'a, RunRegistry>,
    run_id: RunId,
}

impl std::ops::Deref for RunEntryView<'_> {
    type Target = RunEntry;

    fn deref(&self) -> &Self::Target {
        &self.runs[&self.run_id]
    }
}

fn unknown_run(run_id: RunId) -> RuntimeError {
    RuntimeError::UnknownRun {
        run_id: run_id.to_string(),
    }
}

/// The entry's incarnation when it is a registered root, ended in `Error`, that an automatic
/// wake started and no Stop has completed on.
fn automatic_wake_failure_of(entry: &RunEntry) -> Option<String> {
    (entry.parent.is_none()
        && entry.archived_waiting.is_none()
        && *entry.phase_rx.borrow() == AgentRunPhase::Error
        && entry.execution.is_automatic_wake())
    .then(|| entry.execution.publication().incarnation())
}

pub(crate) fn lock_runs(runs: &Mutex<RunRegistry>) -> MutexGuard<'_, RunRegistry> {
    runs.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Snapshot of runtime inputs for one run; `project` scopes rules, skills and model.
pub(crate) fn loop_shared(
    shared: &Weak<Shared>,
    project: Option<&project::ProjectContext>,
) -> Option<LoopShared> {
    loop_shared_for(shared, project, Some(&[]), None)
}

/// [`loop_shared`] for a read: the skill snapshot is built without replacing the shared one and
/// without emitting diagnostics.
pub(crate) fn loop_shared_read_only(
    shared: &Weak<Shared>,
    project: Option<&project::ProjectContext>,
) -> Option<LoopShared> {
    loop_shared_with(shared, project, Some(&[]), None, true)
}

pub(crate) fn loop_shared_for(
    shared: &Weak<Shared>,
    project: Option<&project::ProjectContext>,
    review_entries: Option<&[config::ChainEntryConfig]>,
    fixed_model: Option<&Arc<dyn AgentModel>>,
) -> Option<LoopShared> {
    loop_shared_with(shared, project, review_entries, fixed_model, false)
}

fn loop_shared_with(
    shared: &Weak<Shared>,
    project: Option<&project::ProjectContext>,
    review_entries: Option<&[config::ChainEntryConfig]>,
    fixed_model: Option<&Arc<dyn AgentModel>>,
    read_only: bool,
) -> Option<LoopShared> {
    shared.upgrade().map(|shared| {
        let model = fixed_model.map_or_else(
            || {
                project.map_or_else(
                    || Arc::clone(&shared.model),
                    |project| Arc::clone(&project.model),
                )
            },
            Arc::clone,
        );
        let startup_model = model
            .invocation_snapshot()
            .unwrap_or_else(|| Arc::clone(&model));
        let (system_prompts, skills, preset_error) = match shared.skill_source.get() {
            Some(source) if review_entries.is_none() => (
                None,
                Some(source.registry_for(
                    project.map(|project| project.root.as_path()),
                    project.is_none_or(|project| project.repo_skills),
                )),
                None,
            ),
            Some(source) => {
                let (root, repo_skills, config, entries) = (
                    project.map(|project| project.root.as_path()),
                    project.is_none_or(|project| project.repo_skills),
                    startup_model.prompt_config(),
                    review_entries.unwrap_or_default(),
                );
                let snapshot = if read_only {
                    source.read_only_snapshot(root, repo_skills, config, entries)
                } else {
                    source.snapshot_for_config(root, repo_skills, config, entries)
                };
                (
                    snapshot.catalog,
                    Some(snapshot.registry),
                    snapshot.preset_error,
                )
            }
            None => (
                shared.system_prompts.get().cloned(),
                shared.skills.get().cloned(),
                None,
            ),
        };
        let settings = shared
            .model_settings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        LoopShared {
            tool_description_settings: settings.tool_descriptions.clone(),
            bus: Arc::clone(&shared.bus),
            executor: Arc::clone(
                &shared
                    .executor
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            ),
            model,
            startup_model,
            system_prompts,
            preset_error,
            skills,
            rules: match project {
                Some(project) => project.rules.clone(),
                None => shared.rules(),
            },
            system_prompt_preamble: shared.system_prompt_preamble.get().cloned(),
            compaction: settings.compaction.clone().unwrap_or_default(),
            model_resolution: settings.resolution.clone(),
            compaction_configured: shared.compaction_configured.load(Ordering::Acquire),
            escalation: shared
                .escalation_settings
                .get()
                .copied()
                .unwrap_or_default(),
            runtime: Arc::downgrade(&shared),
        }
    })
}

fn augment_initial_prompt(
    mut prompt: String,
    memory: Option<&crate::memory::MemoryBoundary>,
) -> String {
    if let Some(memory) = memory {
        prompt = memory.augment(prompt);
    }
    prompt
}

#[cfg(test)]
mod review_provenance_tests {
    use super::*;
    use crate::escalation_review::support::SingleQuestion as _;

    struct HangingModel;

    #[async_trait::async_trait]
    impl AgentModel for HangingModel {
        fn selected_model(&self, _role: Role, _category: Option<&str>) -> String {
            "hanging-test-model".into()
        }

        async fn complete(
            &self,
            _invocation: &crate::AgentInvocationContext,
            _role: Role,
            _messages: &[providers::Message],
            _tools: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, RuntimeError> {
            std::future::pending().await
        }
    }

    fn bare_runtime() -> AgentRuntime {
        let bus = Arc::new(EventBus::new(32));
        AgentRuntime::new(
            bus.clone(),
            Arc::new(ToolExecutor::new(bus)),
            Arc::new(HangingModel),
        )
    }

    // Given: a runtime that started on a model that knows nothing of provider slots (as a core
    //        started without providers does) and a registry shared by its composition root
    // When: a running run's request blocks on a slot of that registry
    // Then: `list_agents` shows the wait, which ends with it, whatever model the runtime has;
    //       the summary an agent reads does not carry it
    #[tokio::test]
    async fn a_wait_on_the_shared_registry_shows_whatever_model_the_runtime_started_with() {
        use crate::compose::provider_capacity::WaitReport;

        let capacity = crate::ProviderCapacity::new();
        capacity.set_limit_for_test("a", 1);
        let runtime = bare_runtime().with_provider_capacity(capacity.clone());
        let bus = runtime.event_bus().clone();
        let mut events = bus.subscribe();
        let run = runtime.delegate_background(Role::Worker, "x".into(), RunConfig::default());
        let id = run.to_string();
        loop {
            let event = events.recv().await.unwrap();
            if matches!(
                &event.kind,
                event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to: AgentRunPhase::Running,
                    ..
                }) if run_id == &id
            ) {
                break;
            }
        }
        let shown = |runtime: &AgentRuntime| {
            runtime
                .list_agents()
                .into_iter()
                .find(|agent| agent.run_id == run)
                .unwrap()
        };
        assert_eq!(shown(&runtime).waiting, None);

        let held = capacity.try_acquire("a").unwrap();
        let waiter = {
            let (capacity, bus, id) = (capacity.clone(), bus.clone(), id.clone());
            tokio::spawn(async move {
                let report = WaitReport {
                    run_id: &id,
                    bus: &bus,
                };
                capacity.acquire("a", Some(report)).await
            })
        };
        while !capacity.is_waiting(&id) {
            let event = events.recv().await.unwrap();
            drop(event);
        }
        let waiting = shown(&runtime);
        assert_eq!(
            waiting.waiting,
            Some(crate::run::WaitingObservation::ProviderCapacity)
        );
        assert!(
            serde_json::to_value(&waiting)
                .unwrap()
                .get("waiting")
                .is_none()
        );

        drop(held);
        let granted = waiter.await.unwrap();
        assert_eq!(shown(&runtime).waiting, None);
        drop(granted);
        runtime.cancel(run).unwrap();
    }

    // Given: a running run whose request is queued for a resident SDK place, and (second case)
    //        also blocked on a slot of its provider
    // When: the agents are listed
    // Then: the queue is shown as `ResidentSession`, and takes precedence over the provider slot;
    //       once the run leaves the queue the provider slot shows, and then nothing
    #[tokio::test]
    async fn a_resident_queue_wait_is_shown_and_ranks_before_a_provider_slot_wait() {
        use crate::compose::provider_capacity::WaitReport;
        use providers::provider::claude_agent_sdk::{
            Admission, ResidentPermit, admit_or_queue, resident_waiting, set_max_resident_sessions,
        };

        let capacity = crate::ProviderCapacity::new();
        capacity.set_limit_for_test("a", 1);
        let runtime = bare_runtime().with_provider_capacity(capacity.clone());
        let bus = runtime.event_bus().clone();
        let mut events = bus.subscribe();
        let run = runtime.delegate_background(Role::Worker, "x".into(), RunConfig::default());
        let id = run.to_string();
        loop {
            let event = events.recv().await.unwrap();
            if matches!(
                &event.kind,
                event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to: AgentRunPhase::Running,
                    ..
                }) if run_id == &id
            ) {
                break;
            }
        }
        let shown = || {
            runtime
                .list_agents()
                .into_iter()
                .find(|agent| agent.run_id == run)
                .unwrap()
        };

        set_max_resident_sessions(1);
        let holder = ResidentPermit::counted();
        let Admission::Queued(ticket) = admit_or_queue(&id) else {
            panic!("the table is full");
        };
        assert!(resident_waiting(&id));
        let waiting = shown();
        assert_eq!(
            waiting.waiting,
            Some(crate::run::WaitingObservation::ResidentSession)
        );
        assert!(
            serde_json::to_value(&waiting)
                .unwrap()
                .get("waiting")
                .is_none(),
            "the summary an agent reads does not carry it"
        );

        let held = capacity.try_acquire("a").unwrap();
        let waiter = {
            let (capacity, bus, id) = (capacity.clone(), bus.clone(), id.clone());
            tokio::spawn(async move {
                let report = WaitReport {
                    run_id: &id,
                    bus: &bus,
                };
                capacity.acquire("a", Some(report)).await
            })
        };
        while !capacity.is_waiting(&id) {
            drop(events.recv().await.unwrap());
        }
        assert_eq!(
            shown().waiting,
            Some(crate::run::WaitingObservation::ResidentSession),
            "the resident queue ranks first"
        );

        drop(ticket);
        assert_eq!(
            shown().waiting,
            Some(crate::run::WaitingObservation::ProviderCapacity)
        );
        drop(held);
        let granted = waiter.await.unwrap();
        assert_eq!(shown().waiting, None);
        drop((granted, holder));
        runtime.cancel(run).unwrap();
    }

    #[tokio::test]
    async fn ram_only_chat_rejects_secrets_and_oversized_host_input_before_reflection() {
        let runtime = bare_runtime();
        for text in [format!("sk-{}", "a".repeat(32)), "x".repeat(256 * 1024 + 1)] {
            assert!(matches!(
                runtime.delegate_chat("invalid", Role::Worker, text, RunConfig::default(),),
                Err(RuntimeError::ReviewEvidence { .. })
            ));
            assert!(runtime.shared.review_runs.lock().unwrap().is_empty());
            assert!(lock_runs(&runtime.shared.runs).is_empty());
        }
        let run = runtime
            .delegate_chat(
                "valid",
                Role::Worker,
                "x".repeat(256 * 1024),
                RunConfig::default(),
            )
            .unwrap();
        assert_eq!(
            runtime.shared.review_runs.lock().unwrap()[&run]
                .requests()
                .0[0]
                .text
                .len(),
            256 * 1024
        );
        runtime.cancel(run).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_trusted_send_persistence_reflection_and_delivery_have_the_same_order() {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("ordered.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let runtime = bare_runtime()
            .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let run = runtime
            .delegate_chat(
                "ordered",
                Role::Worker,
                "initial".into(),
                RunConfig::default(),
            )
            .unwrap();
        // Observe actual channel delivery independently of model scheduling.
        let (sender, mut receiver) = mpsc::channel(INBOX_CAPACITY);
        lock_runs(&runtime.shared.runs)
            .get_mut(&run)
            .unwrap()
            .inbox_tx = sender;
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let sends = (0..16)
            .map(|i| {
                let runtime = runtime.clone();
                let barrier = barrier.clone();
                tokio::task::spawn_blocking(move || {
                    barrier.wait();
                    runtime.send_message(run, format!("followup-{i}")).unwrap();
                })
            })
            .collect::<Vec<_>>();
        for send in sends {
            send.await.unwrap();
        }
        let mut delivered = Vec::new();
        for _ in 0..16 {
            let (text, trusted, prompt_id, _, _) = receiver.recv().await.unwrap();
            assert!(trusted);
            assert!(prompt_id.is_some());
            delivered.push(text);
        }
        let persisted = runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .review_evidence_for_lineage(&[run.to_string()])
            .unwrap()
            .into_iter()
            .filter(|row| row.kind == "host_chat")
            .map(|row| row.text)
            .collect::<Vec<_>>();
        let reflected = runtime.shared.review_runs.lock().unwrap()[&run]
            .requests()
            .0
            .iter()
            .skip(1)
            .map(|request| request.text.clone())
            .collect::<Vec<_>>();
        assert_eq!(persisted, delivered);
        assert_eq!(reflected, delivered);
        assert_eq!(runtime.follow_up_status(run).unwrap().pending, 16);
        runtime.cancel(run).unwrap();
    }

    #[tokio::test]
    async fn equal_replies_to_distinct_references_survive_rematerialization() {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("references.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let runtime = bare_runtime()
            .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let run = runtime
            .delegate_chat(
                "references",
                Role::Worker,
                "initial".into(),
                RunConfig::default(),
            )
            .unwrap();
        for reference in ["First assistant turn", "Second assistant turn"] {
            runtime
                .capture_pending_reference(run, reference.into())
                .unwrap();
            runtime.send_message(run, "いいよ".into()).unwrap();
        }
        let live = runtime.shared.review_runs.lock().unwrap()[&run]
            .requests()
            .0
            .clone();
        runtime.cancel(run).unwrap();
        drop(runtime);
        storage.close();
        let storage = storage::Storage::open(config.clone()).unwrap();
        let store = crate::RunStore::open(&config, storage.handle()).unwrap();
        let rows = store
            .review_evidence_for_lineage(&[run.to_string()])
            .unwrap();
        let replies = rows
            .iter()
            .filter(|row| row.kind == "host_chat")
            .collect::<Vec<_>>();
        assert_eq!(replies.len(), 2);
        assert_ne!(replies[0].id, replies[1].id);
        let restored = crate::run_store::materialize_review_context(&store, run).unwrap();
        assert_eq!(
            serde_json::to_value(restored.requests().0).unwrap(),
            serde_json::to_value(live).unwrap()
        );
        assert_eq!(
            replies
                .iter()
                .map(
                    |row| serde_json::from_str::<crate::escalation_review::ReferenceContext>(
                        row.reference_context.as_ref().unwrap()
                    )
                    .unwrap()
                    .text
                )
                .collect::<Vec<_>>(),
            ["First assistant turn", "Second assistant turn"]
        );
    }

    #[tokio::test]
    async fn trusted_send_without_storage_never_enqueues_or_changes_evidence() {
        let runtime = bare_runtime();
        let run = runtime
            .delegate_chat("fresh", Role::Worker, "first".into(), RunConfig::default())
            .unwrap();
        let before = runtime.shared.review_runs.lock().unwrap()[&run].stamp();
        assert!(matches!(
            runtime.send_message(run, "not accepted".into()),
            Err(RuntimeError::ReviewEvidence { .. })
        ));
        assert_eq!(
            runtime.shared.review_runs.lock().unwrap()[&run].stamp(),
            before
        );
        assert_eq!(runtime.follow_up_status(run).unwrap().pending, 0);
        runtime.cancel(run).unwrap();
    }

    #[tokio::test]
    async fn restored_context_materializes_before_trusted_enqueue_and_reuses_live_arc() {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("review.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let runtime = bare_runtime()
            .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let root = runtime
            .delegate_chat("fresh", Role::Worker, "first".into(), RunConfig::default())
            .unwrap();
        let child = runtime
            .spawn_reserved_child(
                root,
                runtime.reserve_run_id(),
                Role::Worker,
                "delegated",
                RunConfig::default(),
            )
            .expect("a non-Orchestrator child is admitted");
        // Model a trusted enqueue that finds no review entry for the child.
        runtime.shared.review_runs.lock().unwrap().remove(&child);
        runtime.send_message(child, "child only".into()).unwrap();
        let runs = runtime.shared.review_runs.lock().unwrap();
        assert!(Arc::ptr_eq(
            &runs[&root].user_requests,
            &runs[&child].user_requests
        ));
        assert_eq!(runs[&root].requests().0.len(), 1);
        assert_eq!(runs[&child].requests().0.len(), 2);
        let store = runtime.shared.run_store.get().unwrap();
        assert_eq!(
            store
                .review_evidence_for_lineage(&[child.to_string()])
                .unwrap()[0]
                .text,
            "child only"
        );
        drop(runs);
        let fresh = bare_runtime()
            .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let mut empty = fresh.shared.review_runs.lock().unwrap();
        assert!(empty.is_empty());
        let materialized = fresh
            .materialize_review_locked(fresh.shared.run_store.get().unwrap(), child, &mut empty)
            .unwrap();
        assert_eq!(materialized.requests().0.len(), 2);
        assert_eq!(
            crate::run_store::materialize_review_context(store, root)
                .unwrap()
                .requests()
                .0
                .len(),
            1
        );
        runtime.cancel_subtree(root).unwrap();
    }

    #[tokio::test]
    async fn internal_root_is_not_user_evidence_and_pending_tokens_are_compare_and_take() {
        let runtime = bare_runtime();
        let run = runtime.delegate_background(
            Role::Worker,
            "agent authored".into(),
            RunConfig::default(),
        );
        assert!(
            runtime.shared.review_runs.lock().unwrap()[&run]
                .requests()
                .0
                .is_empty()
        );
        let first = runtime
            .capture_pending_reference(run, "old".into())
            .unwrap();
        let second = runtime
            .capture_pending_reference(run, "new".into())
            .unwrap();
        assert_ne!(first, second);
        assert!(
            runtime
                .take_pending_reference(run, first)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            runtime
                .peek_pending_reference(run)
                .unwrap()
                .unwrap()
                .context,
            "new"
        );
        assert_eq!(
            runtime
                .take_pending_reference(run, second)
                .unwrap()
                .unwrap()
                .token,
            second
        );
        assert!(runtime.peek_pending_reference(run).unwrap().is_none());
        runtime.cancel(run).unwrap();
    }

    #[tokio::test]
    async fn host_question_answer_reaches_delegated_review_but_agent_answer_does_not() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = storage::StorageConfig {
            db_path: dir.path().join("questions.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).expect("storage");
        let bus = Arc::new(EventBus::new(32));
        let executor = Arc::new(ToolExecutor::with_standard_tools(
            bus.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        ));
        let runtime = AgentRuntime::new(bus, executor, Arc::new(HangingModel))
            .with_run_store(crate::RunStore::open(&config, storage.handle()).expect("run store"));
        let root = runtime.reserve_run_id();
        runtime
            .spawn_reserved(
                root,
                None,
                Role::Orchestrator,
                "Investigate the sandbox failure",
                RunConfig::default(),
            )
            .unwrap();
        let worker = runtime.reserve_run_id();
        runtime
            .spawn_reserved_child(
                root,
                worker,
                Role::Worker,
                "Run the validation command",
                RunConfig::default(),
            )
            .expect("a non-Orchestrator child is admitted");

        let question = runtime
            .request_user_question(
                root,
                "May validation write temporary files outside the sandbox?".into(),
                vec![],
                true,
            )
            .expect("question");
        runtime
            .inherit_user_questions(root, worker, &[])
            .expect("question link");
        runtime
            .answer_user_question(&question.id, "Allow temporary test files")
            .expect("user answer");

        let agent_question = runtime
            .request_user_question(worker, "Which implementation?".into(), vec![], true)
            .expect("worker question");
        runtime
            .answer_subagent_question(root, &agent_question.id, "Use option A")
            .await
            .expect("orchestrator answer");

        let runs = runtime.shared.review_runs.lock().expect("review runs");
        let requests = runs
            .get(&worker)
            .expect("worker review context")
            .requests()
            .0;
        let answers = requests
            .iter()
            .filter(|request| request.in_reply_to.is_some())
            .collect::<Vec<_>>();
        assert_eq!(answers.len(), 1, "linked runs share one user answer");
        assert_eq!(answers[0].text, "Allow temporary test files");
        assert_eq!(answers[0].target_run_id, root.to_string());
        let context = answers[0].in_reply_to.as_ref().expect("question context");
        assert_eq!(context.id, question.id);
        assert_eq!(context.title, question.prompt_text());
        assert!(
            !requests
                .iter()
                .any(|request| request.text == "Use option A")
        );
        drop(runs);
        let _ = runtime.cancel(root);
        let _ = runtime.cancel(worker);
    }

    #[tokio::test]
    async fn child_inherits_only_real_user_requests_not_internal_notifications() {
        let bus = Arc::new(EventBus::new(32));
        let executor = Arc::new(ToolExecutor::with_standard_tools(
            bus.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
        ));
        let model = Arc::new(HangingModel);
        let runtime = AgentRuntime::new(bus, executor, model);
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("review.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let runtime =
            runtime.with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let root = runtime
            .delegate_chat(
                "review",
                Role::Orchestrator,
                "Investigate the cause".into(),
                RunConfig::default(),
            )
            .unwrap();
        let child = runtime.reserve_run_id();
        runtime
            .spawn_reserved_child(
                root,
                child,
                Role::Worker,
                "git push origin main",
                RunConfig::default(),
            )
            .expect("a non-Orchestrator child is admitted");

        let grandchild = runtime.reserve_run_id();
        runtime
            .spawn_reserved_child(
                child,
                grandchild,
                Role::Worker,
                "Verify and push",
                RunConfig::default(),
            )
            .expect("a non-Orchestrator child is admitted");

        let sibling = runtime
            .spawn_reserved_child(
                root,
                runtime.reserve_run_id(),
                Role::Worker,
                "Sibling",
                RunConfig::default(),
            )
            .expect("a non-Orchestrator child is admitted");
        runtime
            .send_internal_message(root, "Internal status update".into())
            .expect("internal message");
        runtime
            .send_message(root, "Implement the fix".into())
            .expect("real user message");
        runtime
            .send_message(child, "Only the child may do this".into())
            .expect("child-directed message");

        let runs = runtime.shared.review_runs.lock().expect("review runs");
        let parent = runs.get(&root).expect("parent");
        let delegated = runs.get(&child).expect("child");
        let nested = runs.get(&grandchild).expect("grandchild");
        assert!(Arc::ptr_eq(&parent.user_requests, &delegated.user_requests));
        assert!(Arc::ptr_eq(&parent.user_requests, &nested.user_requests));
        assert_eq!(
            parent
                .requests()
                .0
                .iter()
                .map(|request| request.text.as_str())
                .collect::<Vec<_>>(),
            vec!["Investigate the cause", "Implement the fix"],
        );
        assert_eq!(
            nested
                .requests()
                .0
                .iter()
                .map(|request| request.text.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Investigate the cause",
                "Implement the fix",
                "Only the child may do this"
            ],
        );
        assert_eq!(runs[&sibling].requests().0.len(), 2);
        let store = runtime.shared.run_store.get().unwrap();
        let restored_parent = crate::run_store::materialize_review_context(store, root).unwrap();
        let restored_nested =
            crate::run_store::materialize_review_context(store, grandchild).unwrap();
        assert_eq!(restored_parent.requests().0.len(), 2);
        assert_eq!(restored_nested.requests().0.len(), 3);
        assert_eq!(delegated.delegation_chain, vec!["git push origin main"]);
        assert_eq!(
            nested.delegation_chain,
            vec!["git push origin main", "Verify and push"]
        );
        drop(runs);
        let _ = runtime.cancel(root);
        let _ = runtime.cancel(child);
        let _ = runtime.cancel(grandchild);
    }
}

#[cfg(test)]
mod stop_cancel_tests {
    use super::*;

    struct HeldModel {
        admission: bool,
        release: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl AgentModel for HeldModel {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "stop-cancel-test".into()
        }
        fn requires_admission(&self) -> bool {
            self.admission
        }
        async fn admit(
            &self,
            _: &crate::AgentInvocationContext,
            _: Role,
        ) -> Result<(), RuntimeError> {
            self.release.notified().await;
            Ok(())
        }
        async fn complete(
            &self,
            _: &crate::AgentInvocationContext,
            _: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, RuntimeError> {
            std::future::pending().await
        }
    }

    fn fixture(admission: bool) -> (AgentRuntime, Arc<HeldModel>) {
        let bus = Arc::new(EventBus::new(64));
        let model = Arc::new(HeldModel {
            admission,
            release: tokio::sync::Notify::new(),
        });
        let runtime =
            AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone());
        (runtime, model)
    }

    fn spawn(runtime: &AgentRuntime, parent: Option<RunId>) -> RunId {
        runtime
            .spawn_reserved(
                runtime.reserve_run_id(),
                parent,
                Role::Worker,
                "held",
                RunConfig::default(),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn cancel_subtree_follows_registered_parents_and_unregistered_intents() {
        let (runtime, _) = fixture(false);
        let root = spawn(&runtime, None);
        let child = spawn(&runtime, Some(root));
        let grandchild = spawn(&runtime, Some(child));
        let unrelated = spawn(&runtime, None);
        let reserved = runtime.reserve_run_id();
        runtime.seed_spawn_intent(reserved, &grandchild.to_string());
        // Registered parent links must also be traversed, even without an intent.
        runtime.shared.spawn_intents.lock().unwrap().remove(&child);
        runtime.cancel_subtree(root).unwrap();
        for id in [root, child, grandchild, reserved] {
            assert!(runtime.spawn_cancelled(id));
        }
        assert!(!runtime.spawn_cancelled(unrelated));
        assert_eq!(
            *runtime
                .entry(unrelated)
                .unwrap()
                .execution
                .cancel_tx
                .borrow(),
            RunInterrupt::None
        );
        // Both pre-recorded intents and children spawned after cancellation are fenced.
        runtime
            .spawn_reserved_child(
                grandchild,
                reserved,
                Role::Worker,
                "reserved",
                RunConfig::default(),
            )
            .expect("a non-Orchestrator child is admitted");
        let late = spawn(&runtime, Some(reserved));
        for id in [root, child, grandchild, reserved, late] {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), runtime.wait(id))
                    .await
                    .unwrap()
                    .unwrap(),
                AgentRunPhase::Error
            );
        }
        runtime.cancel_subtree(unrelated).unwrap();
        let unknown = RunId::new(u64::MAX);
        assert!(matches!(
            runtime.cancel_subtree(unknown),
            Err(RuntimeError::UnknownRun { .. })
        ));
        assert!(!runtime.spawn_cancelled(unknown));
    }

    #[tokio::test]
    async fn explicit_root_restore_preserves_old_descendant_cancellation_fences() {
        let (runtime, _) = fixture(false);
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("discard-resume.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let runtime =
            runtime.with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let root = spawn(&runtime, None);
        let child = spawn(&runtime, Some(root));
        let reserved = runtime.reserve_run_id();
        runtime.seed_spawn_intent(reserved, &root.to_string());
        tokio::task::yield_now().await;
        runtime.cancel_subtree(root).unwrap();
        for run in [root, child] {
            assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Error);
        }
        assert_eq!(
            runtime
                .continue_goal(root, "explicit followup".into(), RunConfig::default())
                .unwrap(),
            root
        );
        assert!(!runtime.spawn_cancelled(root));
        assert!(runtime.spawn_cancelled(child));
        assert!(runtime.spawn_cancelled(reserved));
        runtime
            .spawn_reserved_child(
                root,
                reserved,
                Role::Worker,
                "old generation",
                RunConfig::default(),
            )
            .expect("a non-Orchestrator child is admitted");
        assert_eq!(runtime.wait(reserved).await.unwrap(), AgentRunPhase::Error);
        let fresh = spawn(&runtime, Some(root));
        assert!(!runtime.spawn_cancelled(fresh));
        runtime.cancel_subtree(root).unwrap();
    }

    /// Fails every request.
    struct Failing;

    #[async_trait::async_trait]
    impl AgentModel for Failing {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "failing-test".into()
        }
        async fn complete(
            &self,
            _: &crate::AgentInvocationContext,
            _: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, RuntimeError> {
            Err(RuntimeError::Model {
                reason: "first execution failed".into(),
            })
        }
    }

    #[tokio::test]
    async fn an_execution_is_followed_by_incarnation_past_a_resume_of_its_run_id() {
        let bus = Arc::new(EventBus::new(64));
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("incarnation.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(ToolExecutor::new(bus)),
            Arc::new(Failing),
        )
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let run = spawn(&runtime, None);
        let first = runtime.run_incarnation(run).unwrap();

        let (phase, text, reason) = runtime
            .wait_incarnation(run, &first)
            .await
            .unwrap()
            .expect("the execution's own end");
        assert_eq!(phase, AgentRunPhase::Error);
        assert_eq!(text, None);
        assert!(reason.is_some_and(|reason| reason.contains("first execution failed")));

        // Someone continues the same run id: it is another execution now. A wait
        // by run id would follow that one; this one reports it is not the caller's.
        assert_eq!(
            runtime
                .continue_goal(run, "again".into(), RunConfig::default())
                .unwrap(),
            run
        );
        assert_ne!(runtime.run_incarnation(run).unwrap(), first);
        assert_eq!(runtime.wait_incarnation(run, &first).await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_execution_is_not_held_by_the_admission_of_a_resume_of_its_run_id() {
        let (runtime, model) = fixture(true);
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("admission.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let runtime =
            runtime.with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        // Release before spawning, so no admission waiter exists yet. Unlike
        // notify_waiters(), notify_one() stores a permit for the first admission.
        model.release.notify_one();
        let run = spawn(&runtime, None);
        let first = runtime.run_incarnation(run).unwrap();
        runtime.wait_admission(run).await.unwrap();
        runtime.stop(run, StopScope::SelfOnly).unwrap();
        assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Stopped);

        // The resume's admission is held: nothing releases it during the check.
        assert_eq!(
            runtime
                .continue_goal(run, "again".into(), RunConfig::default())
                .unwrap(),
            run
        );
        assert!(
            runtime
                .admission_snapshot(run)
                .is_some_and(|a| a.result.is_none())
        );
        assert_eq!(runtime.wait_incarnation(run, &first).await.unwrap(), None);
        runtime.stop(run, StopScope::SelfOnly).unwrap();
        assert!(matches!(
            runtime.wait_admission(run).await,
            Err(RuntimeError::RunTerminated { .. })
        ));
    }

    #[tokio::test]
    async fn cancel_subtree_fences_all_pending_admissions_and_late_descendants() {
        let (runtime, _) = fixture(true);
        let root = spawn(&runtime, None);
        let child = spawn(&runtime, Some(root));
        let grandchild = spawn(&runtime, Some(child));
        runtime.cancel_subtree(root).unwrap();
        let late = spawn(&runtime, Some(grandchild));
        for id in [root, child, grandchild, late] {
            assert!(runtime.spawn_cancelled(id));
            assert!(runtime.shared.admissions.lock().unwrap()[&id].cancelled);
        }
        for id in [root, child, grandchild, late] {
            assert!(matches!(
                runtime.wait(id).await,
                Err(RuntimeError::RunTerminated { .. })
            ));
        }
        assert!(runtime.list_agents().is_empty());
        // Repeated discard is harmless after admission cancellation completed.
        runtime.cancel_subtree(root).unwrap();
    }

    #[tokio::test]
    async fn stop_subtree_with_pending_root_covers_children_without_poisoning_spawns() {
        let (runtime, model) = fixture(true);
        let root = spawn(&runtime, None);
        let child = spawn(&runtime, Some(root));
        runtime.stop(root, StopScope::SelfOnly).unwrap();
        assert!(!runtime.shared.admissions.lock().unwrap()[&child].cancelled);
        runtime.stop(root, StopScope::Subtree).unwrap();
        for id in [root, child] {
            assert!(runtime.shared.admissions.lock().unwrap()[&id].cancelled);
            assert!(!runtime.spawn_cancelled(id));
            assert!(matches!(
                runtime.wait_admission(id).await,
                Err(RuntimeError::RunTerminated { .. })
            ));
        }
        let fresh = spawn(&runtime, Some(root));
        assert!(!runtime.shared.admissions.lock().unwrap()[&fresh].cancelled);
        model.release.notify_one();
        runtime.wait_admission(fresh).await.unwrap();
        runtime.cancel_subtree(fresh).unwrap();
        assert_eq!(runtime.wait(fresh).await.unwrap(), AgentRunPhase::Error);
    }

    #[tokio::test]
    async fn agent_summaries_expose_parent_run_ids() {
        let (runtime, _) = fixture(false);
        let root = spawn(&runtime, None);
        let child = spawn(&runtime, Some(root));
        let parent_of = |run| {
            runtime
                .list_agents()
                .into_iter()
                .find(|summary| summary.run_id == run)
                .and_then(|summary| summary.parent_run_id)
        };
        assert_eq!(parent_of(root), None);
        assert_eq!(parent_of(child), Some(root));
        runtime.cancel_subtree(root).unwrap();
        for run in [root, child] {
            assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Error);
        }
    }
}

#[cfg(test)]
#[path = "runtime/comment_checker_tests.rs"]
mod comment_checker_tests;

#[cfg(test)]
#[path = "runtime/project_switch_tests.rs"]
mod project_switch_tests;

#[cfg(test)]
#[path = "runtime/recovery_registration_tests.rs"]
mod recovery_registration_tests;

#[cfg(test)]
#[path = "runtime/registration_refusal_tests.rs"]
mod registration_refusal_tests;

#[cfg(test)]
use crate::escalation_review::support as comment_checker_support;

#[cfg(test)]
mod review_registration_tests {
    use super::*;

    #[tokio::test]
    async fn registration_installs_seed_without_reading_a_closed_store() {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("review.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(32));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(ToolExecutor::new(bus)),
            Arc::new(crate::escalation_review::support::ScriptedModel::new([])),
        )
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let run = runtime.reserve_run_id();
        let context = crate::escalation_review::ReviewRunContext::empty(&run.to_string());
        context.add_user_request(&run.to_string(), "prepared evidence");
        drop(storage);
        runtime.reserve_admission(run, None);
        let execution = runtime.execution_snapshot(run).unwrap();
        {
            let intents = runtime.shared.spawn_intents.lock().unwrap();
            let admissions = runtime.shared.admissions.lock().unwrap();
            runtime
                .register_run(
                    run,
                    None,
                    Role::Worker,
                    "not evidence".into(),
                    RunConfig::default(),
                    RunContinuation::Fresh,
                    Some(ReviewSeed {
                        provenance: HostProvenance::FreshHostSubmission,
                        context,
                    }),
                    execution,
                    &intents,
                    &admissions,
                )
                .unwrap();
            drop(admissions);
        }
        assert_eq!(
            runtime.shared.review_runs.lock().unwrap()[&run]
                .requests()
                .0[0]
                .text,
            "prepared evidence"
        );
        runtime.cancel(run).unwrap();
        let rejected = runtime.delegate_chat(
            "rejected",
            Role::Worker,
            "cannot persist".into(),
            RunConfig::default(),
        );
        assert!(matches!(rejected, Err(RuntimeError::ReviewEvidence { .. })));
        let child = runtime
            .spawn_reserved_child(
                run,
                runtime.reserve_run_id(),
                Role::Worker,
                "no edge",
                RunConfig::default(),
            )
            .expect("a non-Orchestrator child is admitted");
        assert!(matches!(
            runtime.wait_admission(child).await,
            Err(RuntimeError::ReviewEvidence { .. })
        ));
        assert!(!lock_runs(&runtime.shared.runs).contains_key(&child));
        assert!(
            !runtime
                .shared
                .review_runs
                .lock()
                .unwrap()
                .contains_key(&child)
        );
    }
}

#[cfg(test)]
mod agent_browser_sharing_tests {
    use super::*;

    struct AllowAll;

    #[async_trait::async_trait]
    impl browser::agent::RequestPolicy for AllowAll {
        async fn check(&self, _url: &url::Url) -> Result<(), String> {
            Ok(())
        }

        async fn resolve(
            &self,
            _host: &str,
            _port: u16,
            _tls: bool,
        ) -> Result<Vec<std::net::SocketAddr>, String> {
            Err("unused".into())
        }
    }

    #[test]
    fn run_executors_drive_the_parent_agent_browser() {
        // Given: a runtime executor holding the process's agent browser.
        let bus = Arc::new(EventBus::new(16));
        let browser = Arc::new(browser::agent::AgentBrowser::new(
            browser::agent::LaunchOptions {
                executable: Some("/nonexistent/chromium".into()),
                policy: Arc::new(AllowAll),
                max_pages: 1,
                max_tabs: 1,
            },
        ));
        let parent = ToolExecutor::new(Arc::clone(&bus)).with_agent_browser(
            Arc::clone(&browser),
            tools::BrowserToolOptions {
                coordinate_actions: true,
            },
        );
        let workspace = tempfile::tempdir().unwrap();

        // When: a run composes its own executor from that parent.
        let run = compose(&bus, workspace.path(), BrowserTools::Inherit(&parent));

        // Then: its browser tools, opt-in ones included, use the same browser,
        // so observers see its page.
        assert!(Arc::ptr_eq(&run.agent_browser().unwrap(), &browser));
        assert!(run.tool_permissions("browser_navigate").is_some());
        assert!(run.tool_permissions("browser_click_at").is_some());
    }

    #[test]
    fn disabled_browser_config_registers_no_browser_tools() {
        let bus = Arc::new(EventBus::new(16));
        let workspace = tempfile::tempdir().unwrap();
        let disabled = config::BrowserToolsConfig {
            enabled: false,
            ..Default::default()
        };

        let first = compose(&bus, workspace.path(), BrowserTools::Configure(&disabled));
        let run = compose(&bus, workspace.path(), BrowserTools::Inherit(&first));

        for executor in [first, run] {
            assert!(executor.agent_browser().is_none());
            assert!(executor.tool_permissions("browser_navigate").is_none());
        }
    }

    struct HostTool;

    #[async_trait::async_trait]
    impl tools::Tool for HostTool {
        fn name(&self) -> &str {
            "host_probe"
        }

        fn schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn permissions(&self) -> tools::Permissions {
            tools::Permissions::read_only()
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> Result<tools::ToolResult, tools::ToolError> {
            Ok(tools::ToolResult::success("probed"))
        }
    }

    #[test]
    fn run_executors_inherit_host_tools() {
        // Given: a process executor carrying a host-provided tool.
        let bus = Arc::new(EventBus::new(16));
        let workspace = tempfile::tempdir().unwrap();
        let parent = ToolExecutor::new(Arc::clone(&bus))
            .with_host_tools([Arc::new(HostTool) as Arc<dyn tools::Tool>])
            .unwrap();

        // When: a run composes its own executor from that parent, and then
        // another run composes one from that run's executor.
        let run = compose(&bus, workspace.path(), BrowserTools::Inherit(&parent));
        let nested = compose(&bus, workspace.path(), BrowserTools::Inherit(&run));

        // Then: both offer the host tool next to the standard tools.
        for executor in [run, nested] {
            assert!(executor.tool_permissions("host_probe").is_some());
            assert!(executor.tool_permissions("read").is_some());
        }
    }

    fn compose(
        bus: &Arc<EventBus>,
        workspace: &std::path::Path,
        browser: BrowserTools<'_>,
    ) -> Arc<ToolExecutor> {
        configured_executor(
            Arc::clone(bus),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
            &sandbox::SandboxBoundary::new(workspace.to_path_buf()),
            &config::CommentCheckerConfig::default(),
            &[],
            sandbox::ApprovalPolicy::allow_all(),
            browser,
        )
        .map(Arc::new)
        .unwrap()
    }
}
