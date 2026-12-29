//! 単一 AgentRun のTokio実行ループ。

// allow: SIZE_OK — select 駆動の単一 AgentRun 実行ループとその状態 (LoopState) が
// 一体の状態機械であり、分割すると遷移・注入・wake の相互関係が追えなくなる。

mod benchmark;
mod budget;
mod cloud;
#[cfg(all(test, unix))]
mod cloud_tests;
#[cfg(test)]
mod continuity_tests;
#[cfg(test)]
pub(crate) mod delegate_cleanup_tests;
mod durable;
mod file_touch;
mod finalization;
mod host_inputs;
mod identical_calls;
#[cfg(test)]
mod idle_adoption_tests;
mod idle_compaction;
mod idle_learning;
mod initial_provider;
#[cfg(test)]
mod initial_quota_tests;
mod mcp_setup;
mod messages;
mod observability;
#[cfg(test)]
mod observed_completion_tests;
pub(crate) mod presented_inputs;
#[cfg(test)]
mod project_rule_tests;
#[cfg(test)]
mod provider_reservation_tests;
mod questions;
mod retracted_delegates;
#[cfg(test)]
mod review_evidence_tests;
mod review_skills;
#[cfg(test)]
mod review_skills_tests;
#[cfg(test)]
mod revision_tests;
mod run_js_accounting;
mod run_js_host;
mod run_verification;
#[cfg(test)]
mod sdk_projection_tests;
#[cfg(test)]
mod sdk_recovery_gate_tests;
#[cfg(test)]
mod sdk_summary_gate_tests;
#[cfg(test)]
#[path = "quiesce/shell_wait_tests.rs"]
mod shell_wait_tests;
#[cfg(test)]
mod shell_wake_tests;
mod stop_context;
mod tool_calls;
pub(crate) mod tool_catalog;
pub(crate) mod tools_waiting;
mod video;
mod wait_refusal;
#[cfg(test)]
mod waiting_cause_tests;
mod wake_adoption;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};

use agents::Role;
use event_bus::event::diagnostic_codes;
use event_bus::{
    AgentRunPhase, CompactionReason, Event, EventBus, LifecycleEvent, MessageEvent, WaitingCause,
};
use providers::{ContentBlock, FinishReason, ToolSpec, Usage};
use tokio::sync::watch;
use tools::ToolExecutor;

use crate::base_context::{self, InitialSystemPromptError};
use crate::compaction;
use crate::compaction::policy::{CompactionLoopState, CompactionSettings, TriggerDecision};
use crate::end_cause::EndCause;
use crate::escalation::detector::EscalationDetector;
use crate::escalation::{EscalationMemo, EscalationSettings};
use crate::escalation_review::{LoadedBy, LoadedSkillRef};
use crate::prompt::{SystemPromptCatalog, classify};
use crate::rules::{RulesSession, RulesSource};
#[cfg(test)]
use crate::runtime::loop_shared;
use crate::runtime::{SandboxFactory, Shared};
use crate::skill::SkillRegistry;
use crate::{
    AgentContext, AgentInvocationContext, AgentModel, ExecutionPolicy, InterruptKind, RunConfig,
    RunId, RunInterrupt, RunMailbox, RunState, WorkspaceInspection,
};
pub(crate) use messages::format_agent_message;
pub(crate) use tool_calls::standard_tool_specs;

pub(crate) struct RunTask {
    pub(crate) startup_failure: Option<String>,
    /// Recovery uses one pinned concrete model even if configuration reloads.
    pub(crate) recovery_model: Option<Arc<dyn AgentModel>>,
    pub(crate) publication: crate::runtime::PublicationToken,
    pub(crate) run_id: RunId,
    pub(crate) role: Role,
    pub(crate) prompt: String,
    pub(crate) start: RunStart,
    pub(crate) config: RunConfig,
    pub(crate) parent: Option<RunId>,
    pub(crate) ancestry: crate::request_turn::RequestAncestry,
    pub(crate) mailbox: Arc<RunMailbox>,
    pub(crate) handoff: Option<RunHandoff>,
    pub(crate) restored: Option<crate::restore::RestoredState>,
    pub(crate) turn: providers::RequestTurnContext,
    /// Receipt ID of `prompt` when it is host input whose delivery is tracked.
    pub(crate) initial_prompt_id: Option<String>,
}

/// Which decision led to the input boundary.
#[derive(Clone, Copy)]
enum InputWait {
    BlockingQuestions,
    Turn,
    RestoredTurn { observed: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunStart {
    WithInput,
    Resume,
}

/// 終端済み run から新規 root run への引き継ぎ。
pub(crate) struct RunHandoff {
    pub(crate) continuity: crate::continuity::Continuity,
    pub(crate) pending_reference_id: Option<String>,
    pub(crate) source_run_id: RunId,
    pub(crate) restored: Option<crate::restore::RestoredState>,
    /// Revision of the seed snapshot already saved for this run (0: none).
    /// Used when `restored` is absent; a restored state carries its own.
    pub(crate) seed_revision: u64,
}

pub(crate) struct LoopChannels {
    pub(crate) phase_tx: watch::Sender<AgentRunPhase>,
    pub(crate) message_count_tx: watch::Sender<usize>,
    pub(crate) inbox_rx: crate::runtime::user_inbox::InboxReceiver,
    pub(crate) user_inbox: Arc<crate::runtime::user_inbox::UserInbox>,
    pub(crate) cancel_rx: watch::Receiver<RunInterrupt>,
    pub(crate) mailbox_version_rx: watch::Receiver<u64>,
    pub(crate) compact_rx: watch::Receiver<u64>,
    pub(crate) model_preference_rx: watch::Receiver<Option<crate::ModelPreference>>,
    /// 実行中の圧縮を runtime 側 (AgentRuntime::compact) と共有するフラグ。
    pub(crate) compaction_busy: Arc<AtomicBool>,
    /// run の最終 assistant テキストを runtime 表層 (AgentRuntime::run_result)
    /// へ公開する channel。正常終了時のみ `Some` になる。
    pub(crate) result_tx: watch::Sender<Option<String>>,
}

pub(crate) struct LoopShared {
    pub(crate) tool_description_settings: config::model_tool_descriptions::ModelToolDescriptions,
    pub(crate) bus: Arc<EventBus>,
    pub(crate) executor: Arc<ToolExecutor>,
    pub(crate) model: Arc<dyn AgentModel>,
    pub(crate) startup_model: Arc<dyn AgentModel>,
    pub(crate) system_prompts: Option<Arc<SystemPromptCatalog>>,
    pub(crate) preset_error: Option<String>,
    pub(crate) system_prompt_preamble: Option<String>,
    pub(crate) skills: Option<Arc<SkillRegistry>>,
    pub(crate) rules: Option<Arc<RulesSource>>,
    pub(crate) compaction: CompactionSettings,
    pub(crate) model_resolution: Option<Arc<crate::model_resolve::ModelResolution>>,
    pub(crate) compaction_configured: bool,
    pub(crate) escalation: EscalationSettings,
    pub(crate) runtime: Weak<Shared>,
}

impl LoopShared {
    pub(crate) async fn resolve_compaction(&mut self) {
        if let Some(resolution) = self.model_resolution.take() {
            resolution.apply(&mut self.compaction).await;
        }
    }
}

/// Model switches the loop prepares before a response arrives (ADR 0030). Each one
/// moves the pin along the chain, so more than this means availability keeps flapping.
const MAX_MODEL_SWITCHES: u32 = 16;

/// Carries the route pins a model call wrote from the model that served it to the live model: a
/// reload that replaced the live model while the call ran took the pins it had then. Dropped right
/// after the call on the normal path, and by the unwinding of the arms that leave the loop's turn
/// early (a cancel, a retirement).
struct PinCarry {
    from: Arc<dyn crate::AgentModel>,
    to: Arc<dyn crate::AgentModel>,
    run: String,
}

impl Drop for PinCarry {
    fn drop(&mut self) {
        // Only what the live model lacks is written: a reload did not replace it (the usual case)
        // when it already holds the same pins, and writing them again would change nothing.
        let pins = self.from.route_pins(&self.run);
        if self.to.route_pins(&self.run) != pins {
            self.to.restore_route_pins(&self.run, &pins);
        }
    }
}
/// How many times a run is reminded of shell jobs nobody has looked at before it is
/// stopped for ignoring them.
const MAX_UNOBSERVED_JOB_REMINDERS: u32 = 3;

/// Reminders in all before a run is stopped, however the jobs came and went.
const MAX_TOTAL_JOB_REMINDERS: u32 = 10;

/// The reminder for a model that ended its turn with shell jobs unobserved.
fn unobserved_jobs_reminder(jobs: &[String]) -> String {
    let named = if jobs.is_empty() {
        String::new()
    } else {
        format!(" ({})", jobs.join(", "))
    };
    format!(
        "Shell jobs are still running or their results were not read{named}. Poll them with shell action:poll and their job_id, or stop them with action:stop, before finishing."
    )
}

pub(crate) struct LoopState {
    pub(crate) intent_activity_failed: std::sync::OnceLock<EndCause>,
    /// The storage error behind a failed durable write that ended the run, for the lane report.
    persistence_failure: Option<EndCause>,
    /// The saved cause of this run's earlier Error end, kept by its checkpoints until it ends
    /// again.
    pub(crate) previous_end_cause: Option<EndCause>,
    /// Whether this loop recorded a restart checkpoint itself. Any other checkpoint in its
    /// intent came with the capture that restored it.
    pub(crate) recorded_restart_checkpoint: std::sync::atomic::AtomicBool,
    pub(crate) clean_retired: bool,
    pub(crate) tool_descriptions: Option<crate::tool_descriptions::FrozenToolDescriptions>,
    pub(crate) recovery_waits: Vec<crate::quiesce::DurableWait>,
    pub(crate) delegate_wait_calls: Vec<crate::quiesce::DelegateWaitCall>,
    /// Native video reading of this run (nothing of it is stored with the run).
    pub(crate) video: video::VideoRun,
    pub(crate) foreground_completions: Vec<(RunId, crate::runtime::ForegroundCompletion)>,
    pub(crate) last_provider_input: Option<crate::quiesce::ProviderInput>,
    pub(crate) input_selection_transition: Option<crate::restore::InputSelectionTransition>,
    pub(crate) provider_request_started: bool,
    /// The provider slot taken when this run chose the member of its first request. The first
    /// request uses it; anything that has to wait on another request first gives it back
    /// (a compaction, a model-switch preparation, a park, a wait for input).
    pub(crate) initial_provider_reservation: Option<crate::ProviderReservation>,
    /// Prompt-cache input diagnosis state of this run (Agent requests only).
    pub(crate) cache_observation: providers::cache_observation::AgentCacheObservation,
    /// Candidate observation state saved with a context that is not committed yet.
    pub(crate) cache_candidate: Option<providers::cache_observation::CacheObservationSnapshot>,
    /// Facts about the next Claude Agent SDK request that no attempt has used yet.
    pub(crate) sdk_boundary: crate::sdk_boundary::PendingBoundary,
    pub(crate) consumed_intent_inputs: Vec<String>,
    /// Bridge inbox consumption to published execution, including unwinding.
    input_adoptions: Vec<crate::runtime::user_inbox::InputAdoption>,
    wake_adoption: Option<crate::runtime::user_inbox::InputAdoption>,
    /// The request whose answer ended the last turn, until anything changes the context.
    idle_settled: Option<idle_compaction::Settled>,
    /// One harness episode per execution incarnation, never per model report.
    lane_failure_episode: String,
    /// Why a lane input did not continue this finished lane root; its lead's report says so.
    lane_failure: Option<crate::sdk_finished::LaneContinuationFailure>,
    pub(crate) thread_id: Option<String>,
    /// Registration of this run's files with the core's file-touch registry; dropping it
    /// unregisters the run and discards its pending notices.
    file_touch: Option<crate::file_touch::FileTouchHandle>,
    pub(crate) turn: providers::RequestTurnContext,
    pub(crate) boundary_pending: bool,
    pub(crate) continuity: crate::continuity::Continuity,
    benchmark: Option<crate::benchmark::BenchmarkCheckpoint>,
    benchmark_checked: bool,
    benchmark_replay: bool,
    mcp_lease: Option<Arc<crate::mcp::RunMcpLease>>,
    inherited_mcp_snapshot: Option<tools::mcp::types::FrozenMcpSnapshot>,
    mcp_cancellation: Option<mcp_setup::RunMcpCancellation>,
    pub(crate) task: RunTask,
    pub(crate) shared: LoopShared,
    pub(crate) channels: LoopChannels,
    pub(crate) run_state: RunState,
    pub(crate) context: AgentContext,
    pub(crate) image_model: Arc<dyn AgentModel>,
    pub(crate) policy: ExecutionPolicy,
    pub(crate) tool_specs: Vec<ToolSpec>,
    pub(crate) rules_session: Option<RulesSession>,
    pub(crate) compaction: CompactionLoopState,
    pub(crate) last_usage: Option<Usage>,
    answered_questions: std::collections::HashSet<String>,
    pub(crate) resumed: bool,
    pub(crate) completed_turn_end: Option<usize>,
    /// A finished SDK root run that its user continued: the loop summarizes its history into a
    /// new SDK session before its first request.
    pub(crate) sdk_finished: Option<crate::sdk_finished::FinishedPlan>,
    /// Who woke this restored run, and the safe point its consumed restart intent proved.
    pub(crate) sdk_wake: crate::sdk_entry::Wake,
    pub(crate) sdk_safe_stop: Option<crate::checkpoint::CheckpointBoundary>,
    /// The finished batch a run restored with no activation may ask a host summary for: kept
    /// apart from the declared boundary, so that only the summary's query and staging see it.
    pub(crate) unactivated_batch: Option<providers::sdk_boundary::BoundaryFact>,
    /// Per subscription profile, the number of non-system messages up to and including the first
    /// response of its SDK backend that this run adopted into its history. The run owns it, so a
    /// reload of the model cannot lose it; the saved pins carry it.
    first_sdk_ends: std::collections::BTreeMap<String, usize>,
    pending_user_messages: Vec<crate::runtime::user_inbox::UserInput>,
    /// Tracked host inputs appended and committed; shared with snapshot writes.
    host_input_ledger: std::sync::Mutex<host_inputs::HostInputLedger>,
    /// The run's own prompt while it waits to be appended at setup.
    initial_prompt_pending: Option<String>,
    pub(crate) goal_wake_pending: bool,
    pub(crate) plan_notice: crate::conversation_plan::notice::PlanNotice,
    pub(crate) plan_reminder: crate::conversation_plan::reminder::PlanReminderState,
    pub(crate) boundary_context_deferred: bool,
    /// This run's SDK session was never written to: a new run, or a run continued by the gate that
    /// proved its record of a refused first SDK request. Lost by any call that may have sent.
    sdk_unsent_basis: bool,
    /// The run ends in the refusal of its reasoning effort before anything was ever sent to its SDK
    /// session: its Error snapshot carries the record that lets it continue in place.
    pub(crate) unsent_first_pending: bool,
    /// The pair of an SDK rejection (the response and the CLI's results) was committed and saved
    /// in the round that just ended: the next round releases it. Carried from that round to the
    /// next and nowhere else; the history alone says whether a pair is pending
    /// ([`crate::sdk_rejection::pending`]).
    release_next: bool,
    /// Model switches prepared since the last response; bounds a switch that never settles.
    model_switches: u32,
    /// Last provider failure reported with a model switch; named when the switches hit the limit.
    last_switch_failure: Option<String>,
    /// The activity last reported by the run.
    current_activity: std::sync::Mutex<event_bus::RunActivity>,
    pending_escalation: Option<EscalationMemo>,
    escalation_detector: EscalationDetector,
    pub(crate) budget: crate::budget_tracker::BudgetCounters,
    identical_calls: identical_calls::IdenticalCalls,
    /// Set by the `run_js` host when something a program started may still be running
    /// and could not be stopped. From then on no tool runs, and finalization retains
    /// the workspace like it does for shell jobs it could not drain.
    run_js_unconfirmed: Arc<std::sync::Mutex<Option<String>>>,
    /// Reminders in a row about unobserved shell jobs, restarted when one of the jobs
    /// reminded of was dealt with.
    unobserved_job_reminders: u32,
    pub(crate) shell_result_batch_open: bool,
    /// Presented results remain deduplicated after successful ACK and job eviction.
    pub(crate) presented_shell_results: std::collections::BTreeSet<String>,
    /// Only identities whose canonical ACK has not succeeded are retried.
    pub(crate) pending_shell_acks: std::collections::BTreeMap<String, tools::ShellJobIdentity>,
    /// All reminders about unobserved shell jobs this run.
    total_job_reminders: u32,
    /// The jobs the last reminder named.
    reminded_jobs: std::collections::BTreeSet<String>,
    /// Child questions a `wait` already reported to this run; a wait returns
    /// early only for questions not in this set.
    pub(crate) reported_questions: std::collections::HashSet<String>,
    /// The last tool result, named in the reason when a loop guard stops the run.
    last_tool: Option<stop_context::ToolOutcome>,
    pub(crate) meta_call_id: Option<String>,
    retracted_delegates: retracted_delegates::RetractedDelegates,
    durable_task: Option<storage::entity::TaskContinuation>,
    pending_terminal: Option<(RunState, LifecycleEvent)>,
    terminal_dispatch: Option<crate::quiesce::dispatch::DispatchGuard>,
    pub(crate) scratch: Option<crate::scratch::RunScratch>,
    /// The run project's live allowed directories with this run's access, read again
    /// by every command and file tool call. Benchmark runs have none.
    pub(crate) allowed_directories: Option<sandbox::AllowedRegions>,
    /// The thread's read-only directories this run mounted when its sandbox was built
    /// (ADR 0051); fixed for the run's lifetime.
    pub(crate) thread_read_dirs: Vec<std::path::PathBuf>,
    pub(crate) attachment_directories: Vec<sandbox::ThreadReadDirectory>,
    /// What a delegated Worker's sandbox gives besides allowed and thread directories:
    /// system paths, caches, tool output, the thread's scratch and the project root that
    /// thread directories are mounted under. None for runs without their own sandbox.
    pub(crate) worker_base: Option<sandbox::SandboxBoundary>,
    pub(crate) delegated_thread_dirs: crate::thread_read_dirs::DelegatedThreadDirs,
    pub(crate) told_directories: crate::allowed_directories::ToldDirectories,
    pub(crate) allowed_instructions: crate::allowed_instructions::AllowedInstructions,
    pub(crate) project_rule_injections: crate::rules::ProjectRuleInjections,
    /// Allowed directory each run-local skill came from, checked before every load.
    pub(crate) allowed_skill_origins: std::collections::BTreeMap<String, std::path::PathBuf>,
    /// The resident place a restart summary waited for, from the end of its wait until the
    /// staging that launches on it (or until the compaction ends without staging, which gives it
    /// back).
    pub(crate) restart_place: Option<crate::RestartPlace>,
    /// The call ids of a cloud run: restored with it, or made when it is routed.
    pub(crate) cloud_interruptions: Option<Arc<crate::cloud_exec::CloudInterruptions>>,
    /// Whether this execution sends its environment tools to a cloud environment.
    cloud_routed: bool,
}

impl LoopState {
    pub(crate) fn model_system_destination(&self) -> Option<routing::MemberKey> {
        if self
            .input_selection_transition
            .as_ref()
            .is_some_and(|transition| !transition.prepared)
        {
            return None;
        }
        self.context
            .model_system
            .as_ref()
            .map(crate::FrozenModelSystem::destination)
    }

    fn new(
        task: RunTask,
        shared: LoopShared,
        channels: LoopChannels,
        context: AgentContext,
        image_model: Arc<dyn AgentModel>,
        policy: ExecutionPolicy,
    ) -> Self {
        let compaction = CompactionLoopState {
            checkpoint_seq: u32::try_from(context.checkpoints().len()).unwrap_or(u32::MAX),
            ..Default::default()
        };
        Self {
            tool_descriptions: None,
            recovery_waits: Vec::new(),
            delegate_wait_calls: Vec::new(),
            video: Default::default(),
            foreground_completions: Vec::new(),
            last_provider_input: None,
            input_selection_transition: None,
            initial_provider_reservation: None,
            provider_request_started: false,
            cache_observation: providers::cache_observation::AgentCacheObservation::new(
                task.run_id.to_string(),
                String::new(),
            ),
            cache_candidate: None,
            sdk_boundary: Default::default(),
            consumed_intent_inputs: Vec::new(),
            input_adoptions: Vec::new(),
            wake_adoption: None,
            idle_settled: None,
            lane_failure_episode: providers::RequestTurnContext::unattributed(false).prompt_id,
            lane_failure: None,
            thread_id: None,
            file_touch: None,
            turn: task.turn.clone(),
            boundary_pending: false,
            continuity: Default::default(),
            benchmark: None,
            benchmark_checked: false,
            benchmark_replay: false,
            mcp_lease: None,
            clean_retired: false,
            intent_activity_failed: std::sync::OnceLock::new(),
            persistence_failure: None,
            previous_end_cause: None,
            recorded_restart_checkpoint: std::sync::atomic::AtomicBool::new(false),
            inherited_mcp_snapshot: None,
            mcp_cancellation: None,
            task,
            shared,
            channels,
            run_state: RunState::new(),
            context,
            image_model,
            policy,
            tool_specs: Vec::new(),
            rules_session: None,
            compaction,
            last_usage: None,
            answered_questions: Default::default(),
            resumed: false,
            completed_turn_end: None,
            sdk_finished: None,
            sdk_wake: Default::default(),
            sdk_safe_stop: None,
            unactivated_batch: None,
            first_sdk_ends: std::collections::BTreeMap::new(),
            pending_user_messages: Vec::new(),
            host_input_ledger: std::sync::Mutex::new(host_inputs::HostInputLedger::restored(
                Vec::new(),
            )),
            initial_prompt_pending: None,
            goal_wake_pending: false,
            plan_notice: Default::default(),
            plan_reminder: Default::default(),
            boundary_context_deferred: false,
            sdk_unsent_basis: false,
            unsent_first_pending: false,
            release_next: false,
            model_switches: 0,
            last_switch_failure: None,
            current_activity: std::sync::Mutex::new(event_bus::RunActivity::Idle),
            pending_escalation: None,
            escalation_detector: EscalationDetector::default(),
            budget: crate::budget_tracker::BudgetCounters::default(),
            identical_calls: identical_calls::IdenticalCalls::default(),
            run_js_unconfirmed: Arc::default(),
            unobserved_job_reminders: 0,
            shell_result_batch_open: false,
            presented_shell_results: Default::default(),
            pending_shell_acks: Default::default(),
            total_job_reminders: 0,
            reminded_jobs: std::collections::BTreeSet::new(),
            reported_questions: std::collections::HashSet::new(),
            last_tool: None,
            meta_call_id: None,
            retracted_delegates: retracted_delegates::RetractedDelegates::default(),
            durable_task: None,
            pending_terminal: None,
            terminal_dispatch: None,
            scratch: None,
            allowed_directories: None,
            thread_read_dirs: Vec::new(),
            attachment_directories: Vec::new(),
            worker_base: None,
            delegated_thread_dirs: Default::default(),
            told_directories: Default::default(),
            allowed_instructions: Default::default(),
            project_rule_injections: Default::default(),
            allowed_skill_origins: Default::default(),
            restart_place: None,
            cloud_interruptions: None,
            cloud_routed: false,
        }
    }
}

mod saved_compaction;

pub(crate) async fn run_agent(
    shared: Weak<Shared>,
    mut task: RunTask,
    channels: LoopChannels,
) -> Option<crate::quiesce::dispatch::DispatchGuard> {
    let project = shared
        .upgrade()
        .and_then(|runtime| runtime.run_project(&task.config));
    let compose_system =
        task.restored.is_none() && task.handoff.as_ref().is_none_or(|h| h.restored.is_none());
    let review_entries = compose_system.then(|| {
        task.config
            .review_basis
            .as_ref()
            .map_or(&[][..], |basis| basis.models.as_slice())
    });
    let mut loop_shared = crate::runtime::loop_shared_for(
        &shared,
        project.as_deref(),
        review_entries,
        task.recovery_model.as_ref(),
    )?;
    loop_shared.resolve_compaction().await;
    let runtime = crate::AgentRuntime::from_weak(&shared)?;
    let image_model = loop_shared
        .model
        .invocation_snapshot()
        .unwrap_or_else(|| Arc::clone(&loop_shared.model));
    // Trusted host binding is checked once for the fixed tool set, and again
    // on every dispatch in case this conversation hands off its ownership.
    // The thread is fixed here, once: this run (and every call it makes) is judged by
    // this thread's review settings, even if a later hand-off removes the live binding.
    let thread_id = runtime.run_review_thread(task.run_id);
    let policy = runtime
        .execution_policy_for_thread(task.role, thread_id.as_deref())
        .for_run_config(&task.config, task.parent.is_none())
        .with_image_generation(image_model.image_generation_enabled())
        .with_plan_thread_binding(runtime.goal_thread(task.run_id).is_some());
    drop(runtime);
    // A sandboxed runtime mounts the run's own project instead of the active one.
    let sandbox_root = shared.upgrade().and_then(|runtime| {
        runtime
            .sandbox_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .map(|root| {
                project
                    .as_ref()
                    .map_or(root, |project| project.root.clone())
            })
    });
    let benchmark = shared.upgrade().and_then(|runtime| {
        runtime
            .benchmark_replays
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&task.run_id)
    });
    let benchmark_replay = benchmark.is_some();
    let benchmark_mode = benchmark_replay
        || shared
            .upgrade()
            .is_some_and(|runtime| runtime.benchmark_recording.get().is_some());
    let mut restored = task.restored.take();
    // A saved history that ends in an SDK rejection that was not continued gets nothing more: no
    // trigger, no prompt, no request (E0). The run ends with its history as it was saved.
    let restored_rejection = restored.as_ref().is_some_and(|state| {
        crate::sdk_rejection::pending(&state.messages, crate::sdk_rejection::Extent::Whole)
    });
    let archive_cache_diagnostic = restored
        .as_mut()
        .and_then(|state| state.archive_cache_diagnostic.take());
    let input_selection_transition = restored
        .as_ref()
        .and_then(|s| s.input_selection_transition.clone());
    let mcp_snapshot = if benchmark_mode {
        None
    } else {
        restored
            .as_ref()
            .and_then(|state| state.mcp_snapshot.clone())
    };
    let tool_descriptions = restored
        .as_ref()
        .and_then(|state| state.tool_descriptions.clone());
    let recovery_waits = restored
        .as_ref()
        .map(|s| s.recovery_waits.clone())
        .unwrap_or_default();
    let is_restored = restored.is_some();
    let mut review_skill_refs = restored
        .as_ref()
        .map(|restored| restored.loaded_skills.clone())
        .unwrap_or_default();
    let continuity = restored
        .as_ref()
        .map(|state| state.continuity.clone())
        .or_else(|| {
            task.handoff
                .as_ref()
                .map(|handoff| handoff.continuity.clone())
        })
        .unwrap_or_default();
    let told_directories = restored
        .as_ref()
        .map(|restored| (*restored.allowed_directories).clone())
        .unwrap_or_default();
    let plan_notice = restored
        .as_ref()
        .map(|restored| restored.plan_notice)
        .unwrap_or_default();
    let plan_reminder = restored
        .as_ref()
        .map(|restored| restored.plan_reminder.clone().restored())
        .unwrap_or_default();
    let allowed_instructions = restored
        .as_ref()
        .map(|restored| (*restored.allowed_instructions).clone())
        .unwrap_or_default();
    let project_rule_injections = restored
        .as_ref()
        .map(|restored| restored.project_rule_injections.clone())
        .unwrap_or_default();
    // Not a closure: the dylint baseline tells this function's closures apart by their order.
    let cloud_ledger = match &restored {
        Some(restored) => restored.cloud_interruptions.clone(),
        None => None,
    };
    let history_only = task.start == RunStart::Resume;
    let prompt_after_recovery_waits = !history_only
        && !recovery_waits.is_empty()
        && task.initial_prompt_id.is_some()
        && restored
            .as_ref()
            .is_some_and(|state| state.trigger.is_none());
    let boundary_pending = restored
        .as_ref()
        .is_some_and(|state| state.boundary_pending)
        || task.handoff.is_some();
    // An interrupted provider request retries its exact saved input. Restore
    // procedure context only after that response, or a new compaction boundary.
    // A pending handoff seed has never reached its provider and needs it now.
    let boundary_context_deferred = history_only
        && !boundary_pending
        && task.handoff.is_none()
        && restored.as_ref().is_some_and(|state| !state.turn_completed);
    let completed_turn_end = restored.as_ref().and_then(|restored| {
        (history_only && restored.turn_completed).then_some(restored.messages.len())
    });
    let restored_turn_observed = matches!(&restored, Some(state) if state.idle_turn_observed);
    // Not a closure: the lint baseline keys the sites of this function by the order of its closures.
    let sdk_finished = match &restored {
        Some(state) => state.sdk_finished,
        None => None,
    };
    let (sdk_wake, sdk_safe_stop) = match &restored {
        Some(state) => (state.sdk_wake, state.sdk_safe_stop),
        None => (crate::sdk_entry::Wake::Other, None),
    };
    let sdk_unsent_basis = match &restored {
        Some(state) => state.sdk_unsent_basis,
        None => task.handoff.is_none(),
    };
    let previous_end_cause = crate::end_cause::inherited(restored.as_ref(), task.run_id);
    let mut restored_prompt_index = None;
    let mut presented_completion = None;
    // Shown once the loop that publishes it exists.
    let mut presented_trigger = None;
    let restored_host_inputs = restored
        .as_ref()
        .map(|restored| restored.host_inputs.clone())
        .unwrap_or_default();
    let cache_snapshot = restored
        .as_ref()
        .and_then(|restored| restored.cache_observation.clone());
    // `Some` for a restored run (whose record may be absent), `None` for a new one.
    // (A function path, not a closure: the closures of this function number its lint baseline sites.)
    let saved_reasoning_pin = restored
        .as_ref()
        .map(crate::restore::RestoredState::saved_reasoning_pin);
    let context = if let Some(checkpoint) = &benchmark {
        AgentContext::from_restored(
            task.run_id,
            task.role,
            checkpoint.messages.clone(),
            Vec::new(),
            crate::ResponsesReplayState::reset(checkpoint.messages.len()),
            crate::restore::revision::SnapshotRevision::fresh(),
        )
    } else {
        match restored {
            Some(restored) => {
                let mut context = AgentContext::from_restored(
                    task.run_id,
                    task.role,
                    restored.messages,
                    restored.checkpoints,
                    restored.responses_replay,
                    restored.snapshot_revision,
                );
                context.provenance = restored.provenance;
                context.model_system = restored.model_system;
                context.harness_notice_pending = restored.harness_notice_pending;
                match restored.trigger {
                    Some(_) if restored_rejection => {}
                    Some(trigger) => {
                        let text = messages::format_agent_message(&trigger.message);
                        context.push_generated_user(&text);
                        presented_trigger =
                            Some((presented_inputs::message_source(&trigger), text));
                        if let crate::mailbox::completion::MessageOrigin::CompletionNotice(notice) =
                            trigger.origin
                        {
                            presented_completion = Some(notice);
                        }
                    }
                    None if !history_only
                        && !prompt_after_recovery_waits
                        && !restored_rejection =>
                    {
                        context.push_user(&task.prompt);
                        restored_prompt_index = Some(context.messages.len() - 1);
                    }
                    None => {}
                }
                context
            }
            None => {
                let mut context = AgentContext::new(task.run_id, task.role);
                // A handoff seed was saved before the run started.
                if let Some(handoff) = &task.handoff {
                    context.snapshot_revision =
                        crate::restore::revision::SnapshotRevision::known(handoff.seed_revision);
                }
                context
            }
        }
    };
    let mut state = LoopState::new(task, loop_shared, channels, context, image_model, policy);
    state.last_provider_input = state
        .runtime()
        .and_then(|runtime| runtime.shared.quiesce.provider_input(state.task.run_id));
    state.provider_request_started = state.last_provider_input.is_some();
    if let Some(runtime) = state.runtime() {
        let handoff = runtime
            .shared
            .handoff_tool_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&state.task.run_id);
        state.cache_observation = providers::cache_observation::AgentCacheObservation::restore(
            cache_snapshot.as_ref(),
            state.task.run_id.to_string(),
            runtime.shared.boot_id.clone(),
            handoff,
        );
    }
    if let Some(saved) = &saved_reasoning_pin
        && let Some(pins) = state.shared.model.reasoning_pins()
    {
        pins.seed(
            &state.task.run_id.to_string(),
            saved.as_ref(),
            Some(&state.shared.bus),
        );
    }
    if let Some(input) = &state.last_provider_input {
        state.shared.model.restore_checkpoint_provider_state(
            &state.task.run_id.to_string(),
            state.task.role,
            state.task.config.category.as_deref(),
            input,
        );
    }
    state.input_selection_transition = input_selection_transition;
    if let Some(member) = state
        .context
        .model_system
        .as_ref()
        .and_then(crate::FrozenModelSystem::prepared_member)
    {
        state.shared.model.model_switch_prepared(
            &AgentInvocationContext {
                run_id: state.task.run_id.to_string(),
                category: state.task.config.category.clone(),
                review_basis: state.task.config.review_basis.clone(),
                ..Default::default()
            },
            state.task.role,
            &format!("{}/{}", member.profile, member.model),
        );
    }
    if state
        .input_selection_transition
        .as_ref()
        .is_some_and(|t| t.prepared)
    {
        state.shared.model.model_switch_prepared(
            &AgentInvocationContext {
                run_id: state.task.run_id.to_string(),
                category: state.task.config.category.clone(),
                review_basis: state.task.config.review_basis.clone(),
                model_preference: state.channels.model_preference_rx.borrow().clone(),
                ..Default::default()
            },
            state.task.role,
            &compaction::selected_model(&state),
        );
    }
    if let Some((source, text)) = presented_trigger {
        state.present_input(source, &text);
    }
    state.inherited_mcp_snapshot = mcp_snapshot;
    state.tool_descriptions = tool_descriptions;
    state.budget.spawn_credits = state.task.config.spawn_credits.clone();
    if let Some(notice) = presented_completion {
        crate::meta::ChildProgress::new(&notice.child.to_string(), Some(notice.generation))
            .presented(&mut state.budget);
        if let Some(runtime) = state.runtime() {
            runtime.observe_completion(&notice);
        }
    }
    state.thread_id = thread_id;
    state.boundary_pending = boundary_pending;
    state.continuity = continuity;
    state.benchmark = benchmark;
    state.benchmark_checked = benchmark_replay;
    state.benchmark_replay = benchmark_replay;
    state.video.benchmark = benchmark_mode;
    state.recovery_waits = recovery_waits;
    state.sdk_wake = sdk_wake;
    state.sdk_safe_stop = sdk_safe_stop;
    state.declare_restored_sdk_boundary();
    state.resumed = is_restored;
    state.completed_turn_end = completed_turn_end;
    state.previous_end_cause = previous_end_cause;
    state.sdk_finished = sdk_finished;
    state.sdk_unsent_basis = sdk_unsent_basis;
    // What the saved run knew: the restored pins are in the model by now.
    state.first_sdk_ends = state.saved_first_sdk_ends();
    state.host_input_ledger =
        std::sync::Mutex::new(host_inputs::HostInputLedger::restored(restored_host_inputs));
    state.boundary_context_deferred = boundary_context_deferred;
    state.told_directories = told_directories;
    state.allowed_instructions = allowed_instructions;
    state.load_cloud_ledger(cloud_ledger);
    state.project_rule_injections = project_rule_injections;
    state.plan_notice = plan_notice;
    state.plan_reminder = plan_reminder;
    // The run's own host prompt: already in a restored context (and committed
    // there when the same run resumed), or appended by setup below.
    if let Some(prompt_id) = state.task.initial_prompt_id.clone() {
        let known = state.host_inputs().contains(&prompt_id);
        match restored_prompt_index {
            Some(index) => state.host_inputs().append(prompt_id, index),
            None if prompt_after_recovery_waits
                || (!known && !is_restored && !benchmark_replay && !history_only) =>
            {
                state.initial_prompt_pending = Some(prompt_id);
            }
            None => {}
        }
    }
    // One boundary covers legacy completion, streaming and official compaction without
    // changing the authorized tools persisted in checkpoints.
    if !state.shared.model.narrows_edit_tools() {
        state.shared.model = Arc::new(crate::compose::SwitchableModel::new(Arc::clone(
            &state.shared.model,
        )));
    }
    // Registration outlives execute AND finalize, but never owns the executor.
    let mut _restart_shell_executor = None;
    // Every setup/execute return flows through one finalization boundary.
    async {
        if let Some(error) = state.task.startup_failure.take() {
            state.finish_error(error);
            return;
        }
        if restored_rejection {
            state.finish_error(crate::sdk_rejection::CONTINUATION_REFUSED.to_owned());
            return;
        }
        if state.cancelled()
            || state
                .runtime()
                .is_some_and(|runtime| runtime.spawn_cancelled(state.task.run_id))
        {
            state.finish_cancelled();
            return;
        }
        if state.interrupted() == Some(InterruptKind::Stop) {
            state.finish_stopped();
            return;
        }
        if benchmark_mode
            && (state.task.config.initial_thread_goal.is_some()
                || state
                    .runtime()
                    .is_some_and(|runtime| runtime.goal_owner_for_run(state.task.run_id).is_some()))
        {
            state.finish_error(
                "benchmark unsupported: thread-goal-bound runs require live goal state".into(),
            );
            return;
        }
        // A run confined to its scratch never starts without the sandbox that confines it:
        // no shared scratch, writable project root or direct executor stands in.
        if state.task.config.planner_scratch && (sandbox_root.is_none() || benchmark_mode) {
            state.finish_error(
                "a Planner with its own scratch needs its own sandbox, and this runtime has none"
                    .into(),
            );
            return;
        }
        // Runs that get their own sandbox share their thread's scratch (ADR 0033).
        if sandbox_root.is_some() && !benchmark_mode {
            match state.prepare_scratch(is_restored) {
                Ok(scratch) => state.scratch = scratch,
                Err(error) => {
                    state.finish_error(format!("scratch setup failed: {error}"));
                    return;
                }
            }
            if state.task.config.planner_scratch && state.scratch.is_none() {
                state.finish_error("scratch setup failed: no dedicated scratch".into());
                return;
            }
        }
        // The sandbox the video tools run ffmpeg in is the run's own, the one its executor has.
        let mut video_sandbox: Option<Arc<dyn sandbox::Sandbox>> = None;
        if let Some(root) = sandbox_root.clone() {
            let executor = if benchmark_mode {
                crate::runtime::benchmark_executor(Arc::clone(&state.shared.bus), root)
            } else {
                if state.task.config.purpose.setup_binding().is_none() {
                    state.allowed_directories =
                        state
                            .shared
                            .runtime
                            .upgrade()
                            .map(|runtime| sandbox::AllowedRegions {
                                paths: runtime.project_allowed_directories(&root),
                                access: state.policy.allowed_access(),
                            });
                    state.thread_read_dirs = state.thread_read_dirs_to_mount(&root);
                }
                let attachment_directories = match state
                    .runtime()
                    .map(|runtime| runtime.attachment_read_directories_for_run(state.task.run_id))
                    .transpose()
                {
                    Ok(directories) => directories.unwrap_or_default(),
                    Err(error) => {
                        state.finish_error(format!("attachment sandbox setup failed: {error}"));
                        return;
                    }
                };
                state.attachment_directories = attachment_directories.clone();
                // A Worker it delegates gets the same base, sharing the thread's scratch.
                state.worker_base = crate::network::sandbox_boundary(&crate::WorkspaceMounts {
                    attachment_directories: attachment_directories.clone(),
                    scratch: state.scratch_dir().map(std::path::Path::to_path_buf),
                    ..crate::WorkspaceMounts::shared(root.clone())
                })
                .ok();
                let checker_config = state
                    .shared
                    .runtime
                    .upgrade()
                    .and_then(|shared| shared.comment_checker.get().cloned())
                    .unwrap_or_default();
                let thread_ro_identities: Vec<_> = state
                    .thread_read_dirs
                    .iter()
                    .filter_map(|path| {
                        sandbox::ThreadReadDirectory::capture(path)
                            .ok()
                            .filter(|dir| dir.path() == path)
                    })
                    .collect();
                // Failed captures never fall back to ordinary (un-pinned) binds.
                state.thread_read_dirs = thread_ro_identities
                    .iter()
                    .map(|dir| dir.path().to_path_buf())
                    .collect();
                // Production's factory has the same fail-closed base config as build_sandbox.
                let mounts = crate::WorkspaceMounts {
                    workspace_root: root.clone(),
                    ro_binds: state.thread_read_dirs.clone(),
                    thread_ro_identities,
                    attachment_directories,
                    rw_binds: Vec::new(),
                    scratch: state.scratch_dir().map(std::path::Path::to_path_buf),
                    allowed: state.allowed_directories.clone(),
                    scratch_only_writes: state.task.config.planner_scratch,
                };
                let sandbox = match state
                    .shared
                    .runtime
                    .upgrade()
                    .and_then(|runtime| runtime.sandbox_factory.clone())
                {
                    Some(factory) => factory.build(&state.policy, &mounts),
                    None => crate::network::PlatformFactory.build(&state.policy, &mounts),
                };
                sandbox
                    .and_then(|sandbox| {
                        crate::network::sandbox_boundary(&mounts)
                            .map(|boundary| (sandbox, boundary))
                    })
                    .map_err(|error| crate::RuntimeError::Sandbox {
                        detail: error.to_string(),
                    })
                    .inspect(|(sandbox, _)| video_sandbox = Some(Arc::clone(sandbox)))
                    .and_then(|(sandbox, boundary)| {
                        crate::runtime::configured_executor(
                            Arc::clone(&state.shared.bus),
                            sandbox,
                            &boundary,
                            &checker_config,
                            &[root],
                            state.shared.executor.approval_policy(),
                            crate::runtime::BrowserTools::Inherit(&state.shared.executor),
                        )
                        .map(|executor| {
                            #[cfg(feature = "recovery-test-support")]
                            let executor = {
                                let mut executor = executor;
                                if let Some(launcher) =
                                    state.shared.runtime.upgrade().and_then(|runtime| {
                                        runtime.run_js_launcher_fixture.get().cloned()
                                    })
                                {
                                    let _ = executor
                                        .register(Arc::new(tools::RunJs::with_launcher(launcher)));
                                }
                                executor
                            };
                            match state
                                .shared
                                .runtime
                                .upgrade()
                                .and_then(|runtime| runtime.spawn_ledger.get().cloned())
                            {
                                Some(ledger) => executor.with_spawn_ledger(ledger),
                                None => executor,
                            }
                        })
                        .map(Arc::new)
                    })
            };
            match executor {
                Ok(executor) => {
                    if let Some(runtime) = state.runtime() {
                        // A confined run gets no escalation gate to review a way out.
                        if !state.task.config.planner_scratch {
                            runtime.configure_shell_escalation(&executor, state.scratch_dir());
                        }
                        runtime.configure_shell_environment(&executor);
                    }
                    if state.task.config.planner_scratch {
                        executor.deny_host_access();
                    }
                    state.video.store = video_sandbox.map(|sandbox| {
                        tools::video::VideoStore::new(
                            &state.task.run_id.to_string(),
                            sandbox,
                            state
                                .shared
                                .runtime
                                .upgrade()
                                .and_then(|runtime| runtime.spawn_ledger.get().cloned()),
                        )
                    });
                    state.shared.executor = executor;
                    state.start_scratch_monitor();
                }
                Err(error) => {
                    state.finish_error(error.to_string());
                    return;
                }
            }
        }
        // Benchmark bypasses the service itself, not merely its transports.
        if !benchmark_mode
            && !state
                .prepare_mcp_run(
                    project.as_ref().map(|project| project.root.clone()),
                    is_restored || history_only,
                )
                .await
        {
            return;
        }
        // Every canonical execution, including restored/no-sandbox paths, hands
        // its own incarnation to the executor. This changes no provider schema.
        let Ok(cloud_route) = state.prepare_cloud_route().await else {
            return;
        };
        match state
            .shared
            .executor
            .fork_with_run_tools(std::iter::empty())
        {
            Ok(mut executor) => {
                if let Some(route) = cloud_route {
                    executor = executor.with_remote_route(route);
                }
                // This is the run-local fork of the base or rebuilt executor.
                // The canonical project above came from the run binding, not cwd.
                let cpu = state.runtime().and_then(|runtime| {
                    runtime.shell_cpu_placement(project.as_ref().map(|p| p.root.as_path()))
                });
                state.shared.executor =
                    Arc::new(executor.with_shell_cpu(cpu).with_browser_execution(
                        state.task.run_id.to_string(),
                        state.task.publication.incarnation(),
                    ))
            }
            Err(error) => {
                state.finish_error(error.to_string());
                return;
            }
        }
        // tool_specs は state.policy と skill 接続状態 (state.skills()) の両方から
        // 決まるため、LoopState 構築後に確定させる。
        let initially_selected = if !is_restored
            && !history_only
            && !benchmark_mode
            && state.benchmark.is_none()
            && state.task.config.review_basis.is_none()
            && state.channels.model_preference_rx.borrow().is_none()
        {
            match state.select_initial_provider().await {
                Ok(selected) => selected,
                Err(error) => {
                    state.finish_error(error.to_string());
                    return;
                }
            }
        } else {
            false
        };
        let selected_model = state
            .benchmark
            .as_ref()
            .map(|checkpoint| checkpoint.selected_model.clone())
            .unwrap_or_else(|| {
                if state.task.config.review_basis.is_some() {
                    compaction::selected_model(&state)
                } else if initially_selected {
                    state.shared.model.selected_model_for_run(
                        &state.task.run_id.to_string(),
                        state.task.role,
                        state.task.config.category.as_deref(),
                    )
                } else {
                    state
                        .shared
                        .model
                        .selected_model(state.task.role, state.task.config.category.as_deref())
                }
            });
        let run_js_settings = state
            .runtime()
            .map(|r| r.run_js_settings())
            .unwrap_or_default();
        let registry = tool_catalog::description_registry(&state.shared.executor);
        if !is_restored {
            let invocation = AgentInvocationContext {
                run_id: state.task.run_id.to_string(),
                model_preference: state.channels.model_preference_rx.borrow().clone(),
                category: state.task.config.category.clone(),
                review_basis: state.task.config.review_basis.clone(),
                ..Default::default()
            };
            match crate::tool_descriptions::FrozenToolDescriptions::select(
                &state.shared.tool_description_settings,
                state.shared.model.as_ref(),
                &invocation,
                state.task.role,
                classify(&selected_model),
                &registry,
            ) {
                Ok(snapshot) => state.tool_descriptions = Some(snapshot),
                Err(error) => {
                    state.finish_error(error.to_string());
                    return;
                }
            }
        }
        if state.benchmark_selected_leaf()
            && state
                .tool_descriptions
                .as_ref()
                .is_some_and(|s| !s.descriptions.is_empty())
        {
            state.finish_error("benchmark unsupported: model tool description overrides".into());
            return;
        }
        let (descriptions, missing) = state
            .tool_descriptions
            .as_ref()
            .map(|s| s.project(&registry))
            .unwrap_or_default();
        for name in missing {
            state
                .shared
                .bus
                .emit(Event::new(event_bus::DiagnosticEvent {
                    source: "tool_catalog".into(),
                    severity: event_bus::DiagnosticSeverity::Warning,
                    code: diagnostic_codes::SAVED_TOOL_DESCRIPTION_TARGET_REMOVED.into(),
                    detail: format!(
                        "Saved description target is no longer a fixed builtin: {name}"
                    ),
                    run_id: Some(state.task.run_id.to_string()),
                    thread_id: None,
                    call_id: None,
                }));
        }
        let family = state
            .tool_descriptions
            .as_ref()
            .map_or_else(|| classify(&selected_model), |s| s.family);
        state.tool_specs = tool_catalog::compose(
            standard_tool_specs(&state.shared.executor),
            &state.policy,
            tool_catalog::CatalogOptions {
                descriptions: Some(&descriptions),
                skills: state.skills().is_some(),
                child: state.task.parent.is_some() || benchmark_replay,
                web: state
                    .runtime()
                    .is_some_and(|r| r.web_tools_in_catalog(state.last_provider_input.as_ref())),
                artifacts: state
                    .runtime()
                    .is_some_and(|r| r.artifact_pages().is_some()),
                run_js: state.runtime().is_some_and(|r| {
                    r.run_js_in_catalog(
                        state.last_provider_input.as_ref(),
                        state.task.role,
                        state.task.config.category.as_deref(),
                    )
                }),
                run_js_settings: &run_js_settings,
                family,
                candidate_send: tool_catalog::candidate_send_class(
                    state.run_role(),
                    state.task.parent.is_none(),
                    Some(state.run_config()),
                ),
            },
        );
        if benchmark_mode {
            state.filter_benchmark_tools();
        }
        // The catalog this loop sends is known: a run restored without an activation proves its
        // change of catalog now, before its first request builds the boundary.
        state.declare_restored_catalog();
        if let Some(checkpoint) = &state.benchmark {
            if checkpoint.tools != state.tool_specs {
                state.finish_error(
                    "benchmark unsupported: available tool schemas/order differ from checkpoint"
                        .into(),
                );
                return;
            }
            match Arc::clone(&state.shared.model).freeze_for_benchmark(checkpoint.model.clone()) {
                Ok(model) => {
                    state.shared.model = model;
                    state.shared.compaction.enabled = false;
                }
                Err(error) => {
                    state.finish_error(error.to_string());
                    return;
                }
            }
        }
        let active_root =
            shared_active_root(state.shared.rules.as_deref(), sandbox_root).or_else(|| {
                benchmark_mode
                    .then(|| state.shared.executor.default_cwd())
                    .flatten()
            });
        if benchmark_mode
            && let Some(root) = &active_root
            && let Err(error) = state.shared.executor.set_workspace_boundary(root.clone())
        {
            state.finish_error(error.to_string());
            return;
        }
        if let Some(runtime_shared) = shared.upgrade() {
            runtime_shared
                .workspaces
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    state.task.run_id,
                    WorkspaceInspection {
                        active_root: active_root.clone(),
                    },
                );
        }
        if let Some(source) = state.shared.rules.as_ref() {
            state.rules_session = Some(RulesSession::new(Arc::clone(source), active_root.clone()));
        }
        if !benchmark_mode {
            state.track_file_touches(active_root.as_deref());
        }
        // Runs without a sandbox are told the same list (ADR 0032); only mounts need one.
        if state.allowed_directories.is_none()
            && !benchmark_mode
            && let Some(root) = &active_root
            && let Some(runtime) = shared.upgrade()
        {
            state.allowed_directories = Some(crate::allowed_directories::regions(
                &runtime,
                root,
                &state.policy,
            ));
        }
        let skill_roots = std::mem::take(&mut state.allowed_instructions.skill_roots);
        let inherited = state.task.config.allowed_skill_roots.clone();
        state.restore_allowed_skills(skill_roots.into_iter().chain(inherited));
        review_skill_refs.extend(
            state
                .task
                .config
                .load_skills
                .iter()
                .map(|name| LoadedSkillRef {
                    name: name.clone(),
                    loaded_by: LoadedBy::DelegateLoadSkills,
                }),
        );
        state.record_review_skills_again(review_skill_refs, is_restored);
        if !is_restored && !benchmark_replay {
            let allowed = state.directory_list();
            let selection = if state.shared.system_prompts.is_some() {
                let model_preference = state.channels.model_preference_rx.borrow().clone();
                match state.shared.startup_model.initial_prompt_selection(
                    &AgentInvocationContext {
                        run_id: state.task.run_id.to_string(),
                        model_preference,
                        category: state.task.config.category.clone(),
                        review_basis: state.task.config.review_basis.clone(),
                        ..Default::default()
                    },
                    state.task.role,
                    !state.tool_specs.is_empty(),
                ) {
                    Ok(selection) => selection,
                    Err(error) => {
                        state.finish_error(error.to_string());
                        return;
                    }
                }
            } else {
                None
            };
            if let Err(error) = push_initial_system_message(
                &state.shared,
                &state.task,
                state.rules_session.as_ref(),
                &allowed,
                &mut state.context,
                &mut state.project_rule_injections,
                selection.as_ref(),
            ) {
                // fail-closed: System プロンプトの解決に失敗した run はモデル呼び出し前に
                // Error へ遷移する。reason はカタログ / skill の型付きエラー Display であり、
                // 識別子 (ロール名・キー名・カテゴリ名・skill 名) のみを運ぶ。
                state.finish_error(error.to_string());
                return;
            }
            state.boundary_pending |= state.context.model_system.is_some();
            state.told_directories = crate::allowed_directories::ToldDirectories::started(allowed);
            if benchmark_mode {
                state.append_benchmark_instructions();
            }
            let prompt = state.task.prompt.clone();
            let tracked = state.initial_prompt_pending.clone();
            // Only the first message of a new setup conversation carries the
            // routing reference. The accepted request, its receipt and its
            // fingerprint stay as they were; this run's context is the only
            // place the reference is added, so a restore replays it as saved.
            let prompt = match state.setup_guide_source() {
                Some(guide) => {
                    crate::setup::with_reference(&guide.initial_reference().await, &prompt)
                }
                None => prompt,
            };
            state.append_user_message(&prompt, tracked);
        }
        state.shared.startup_model = Arc::clone(&state.shared.model);
        if state.task.handoff.is_some() && !is_restored {
            match state
                .continuity
                .blocks(state.continuity.inherited_note.as_ref())
            {
                Ok(content) if !content.is_empty() => {
                    state.context.messages.push(providers::Message {
                        role: providers::Role::User,
                        content,
                    });
                    state
                        .context
                        .provenance
                        .continuity(&state.context.messages, &state.continuity);
                }
                Ok(_) => {}
                Err(error) => {
                    state.finish_error(error.to_string());
                    return;
                }
            }
        }
        if let Some(root) = &active_root
            && !benchmark_replay
            && !history_only
            && state.task.config.purpose.setup_binding().is_none()
            && state.task.config.purpose.discord_intake().is_none()
        {
            update_workspace_system_message(&mut state.context, root);
        }
        if state.task.config.purpose.setup_binding().is_none()
            && state.task.config.purpose.discord_intake().is_none()
            && let Some(scratch) = state.scratch.as_mut()
        {
            scratch.attach(&mut state.context, is_restored);
        }
        if let Some(runtime) = shared.upgrade()
            && benchmark_mode
        {
            runtime
                .benchmark_executors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(state.task.run_id, Arc::clone(&state.shared.executor));
            // Startup rules are already in the frozen context. Dynamic host-side
            // discovery could follow a trial-created symlink outside the sandbox.
            state.rules_session = None;
        }
        if !benchmark_mode {
            _restart_shell_executor = state.runtime().map(|runtime| {
                runtime.register_restart_shell_executor(state.task.run_id, &state.shared.executor)
            });
        }
        state.publish_message_count();
        if state.transition(AgentRunPhase::Running, None).is_err() {
            return;
        }
        if let Err(reason) = crate::lanes::persist_initial_context(&mut state).await {
            if let Some(kind) = state.interrupted() {
                state.finish_interrupted(kind);
            } else {
                state.finish_error(reason);
            }
            return;
        }
        // Once per incarnation, a run whose history holds an older ordinary call under a
        // reserved video name says why video reading is not offered to it. The line goes to
        // the saved log; nothing reaches the model or a diagnostic event.
        if providers::message::video::classify_history(&state.context.messages)
            == providers::message::video::HistoryVideo::Unavailable
        {
            tracing::warn!(
                target: crate::compose::video::UNAVAILABLE_HISTORY_LOG_TARGET,
                run_id = %state.task.run_id,
                "video reading is not offered in this run: its history holds an earlier call under a reserved video name"
            );
        }
        if completed_turn_end.is_some() {
            // The saved finished turn ended its work period before this
            // incarnation existed. Mark it now, ahead of any input the boundary
            // consumes, so the first request after restoring never presents a
            // stale in-progress item as current work.
            state.reconcile_finished_turn();
            // A woken finished lane root has one receiver of its input: its summary.
            let summary_receives = state
                .sdk_finished
                .is_some_and(|plan| plan.lane == crate::sdk_finished::LaneAccept::OnReceipt);
            if !summary_receives
                && !state
                    .wait_for_input_boundary_as(
                        true,
                        InputWait::RestoredTurn {
                            observed: restored_turn_observed,
                        },
                    )
                    .await
            {
                return;
            }
        }
        state
            .execute(archive_cache_diagnostic, prompt_after_recovery_waits)
            .await;
    }
    .await;
    if state.clean_retired {
        state.finalize_clean_retirement().await;
    } else {
        state.finalize().await;
    }
    state.terminal_dispatch.take()
}

/// workspace 情報は既存 System 内で更新し、System がなければ履歴末尾へ追加する。
/// 先頭へ挿入すると既存 prefix と圧縮チェックポイントの位置が変わるため避ける。
fn update_workspace_system_message(context: &mut AgentContext, root: &std::path::Path) {
    let workspace_note = base_context::workspace_note(root);
    let skip_prompt = usize::from(context.model_system.is_some());
    if let Some(message) = context
        .messages
        .iter_mut()
        .find(|message| message.role == providers::Role::System)
    {
        if let Some(ContentBlock::Text { text }) = message.content.iter_mut().skip(skip_prompt).find(|block| {
            matches!(block, ContentBlock::Text { text } if base_context::is_workspace_note(text))
        }) {
            *text = workspace_note;
        } else {
            message.content.push(ContentBlock::Text {
                text: workspace_note,
            });
        }
    } else {
        context.push_system(&workspace_note);
    }
}

/// Workspace advertised to a shared run. The sandbox root wins because it is
/// the only project the shell sandbox mounts; advertising another root makes
/// the model pass a `cwd` that does not exist inside the sandbox.
pub(crate) fn shared_active_root(
    rules: Option<&RulesSource>,
    sandbox_root: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    sandbox_root.or_else(|| {
        rules.and_then(|source| source.project_root().map(std::path::Path::to_path_buf))
    })
}

/// run 開始時の初期 System メッセージを履歴へ push する (単一 System 不変条件)。
///
/// カタログテキスト・skills セクション・project rules を**1 件の** System
/// メッセージへ合成する ([`crate::base_context::compose_system_sections`] が
/// Context Inspector と共有する単一の組立経路)。すべて無指定なら何もせず
/// v0.1 の履歴構成を保つ。解決に失敗した場合は型付きエラーを返し、履歴へは
/// System メッセージを追加しない (fail-closed)。
fn push_initial_system_message(
    shared: &LoopShared,
    task: &RunTask,
    rules_session: Option<&RulesSession>,
    allowed_directories: &[crate::allowed_directories::ToldDirectory],
    context: &mut AgentContext,
    injections: &mut crate::rules::ProjectRuleInjections,
    selected: Option<&crate::InitialPromptSelection>,
) -> Result<(), InitialSystemPromptError> {
    let (mut sections, prepared_injections, table) = base_context::prepare_system_sections(
        shared,
        &base_context::SystemInputs {
            role: task.role,
            lane_scope: task.config.lane_scope.is_some(),
            category: task.config.category.as_deref(),
            load_skills: &task.config.load_skills,
            prompt_len: task.prompt.len(),
            active_root: rules_session.and_then(|session| session.active_root.as_deref()),
            allowed_directories,
            discord_intake: task.config.purpose.discord_intake().is_some(),
        },
        selected,
    )?;
    if task.config.purpose.setup_binding().is_some() {
        sections.push(base_context::setup_section(
            task.config.setup_summary.as_deref(),
        ));
    }
    let composed = if let Some((table, selected)) = table.zip(selected) {
        let (frozen, text) = base_context::assemble_model_system(&sections, table, selected)?;
        context.model_system = Some(frozen);
        text
    } else {
        base_context::join_system_sections(&sections)
    };
    if composed.is_empty() && context.model_system.is_none() {
        return Ok(());
    }
    context.push_system(&composed);
    *injections = prepared_injections;
    Ok(())
}

impl LoopState {
    pub(crate) fn directory_list(&mut self) -> Vec<crate::allowed_directories::ToldDirectory> {
        let delegated_thread_dirs = if crate::allowed_directories::can_delegate(&self.policy) {
            self.thread_read_dirs_for_delegates()
        } else {
            Vec::new()
        };
        crate::allowed_directories::told_list(
            self.allowed_directories.as_ref(),
            &self.thread_read_dirs,
            &self.policy,
            &delegated_thread_dirs,
            self.worker_base.as_ref(),
        )
    }

    pub(crate) fn runtime(&self) -> Option<crate::AgentRuntime> {
        crate::AgentRuntime::from_weak(&self.shared.runtime)
    }

    /// Set only for a setup root whose host matched the initial submission
    /// (it supplied the setup summary), never for any other run.
    fn setup_guide_source(&self) -> Option<Arc<dyn crate::setup::SetupGuideSource>> {
        let config = &self.task.config;
        if config.setup_summary.is_none()
            || !crate::setup::valid_config(config, self.task.role, self.task.parent)
        {
            return None;
        }
        self.runtime()?.shared.setup_guide.get().cloned()
    }

    /// The SDK backend of `profile` answered, and the answer is now in the history: the first one
    /// fixes where the SDK enters it. Kept by the run, and told to the current model so that what it
    /// saves carries it.
    fn note_sdk_response_adopted(&mut self, profile: String) {
        let end = self
            .context
            .messages
            .iter()
            .filter(|message| message.role != providers::Role::System)
            .count();
        self.first_sdk_ends.entry(profile).or_insert(end);
        self.sync_first_sdk_ends();
    }

    /// Where the SDK first answered, as the pins the model holds for this run say.
    fn saved_first_sdk_ends(&self) -> std::collections::BTreeMap<String, usize> {
        let mut ends = std::collections::BTreeMap::new();
        for pin in self.shared.model.route_pins(&self.task.run_id.to_string()) {
            if pin.chain == crate::compose::backend::FIRST_SDK_END_PIN_CHAIN {
                ends.insert(pin.profile, pin.position);
            }
        }
        ends
    }

    /// The run's own record of where the SDK first answered, as pins for the model that saves.
    pub(crate) fn sync_first_sdk_ends(&self) {
        if self.first_sdk_ends.is_empty() {
            return;
        }
        let pins: Vec<crate::RoutePinRecord> = self
            .first_sdk_ends
            .iter()
            .map(|(profile, end)| crate::RoutePinRecord {
                chain: crate::compose::backend::FIRST_SDK_END_PIN_CHAIN.to_owned(),
                position: *end,
                profile: profile.clone(),
                model: String::new(),
                attributes: config::ModelAttributes::default(),
            })
            .collect();
        self.shared
            .model
            .restore_route_pins(&self.task.run_id.to_string(), &pins);
    }

    /// What lets this run's main call leave a wait for a resident SDK place: it resolves while the
    /// quiesce wants an acknowledgement from the run.
    pub(crate) fn resident_yield(&self) -> crate::ResidentYield {
        let runtime = self.shared.runtime.clone();
        let run = self.task.run_id;
        let incarnation = self.task.publication.incarnation();
        crate::ResidentYield::new(move || {
            crate::quiesce::Coordinator::ack_wanted(runtime.clone(), run, incarnation.clone())
        })
    }

    /// メタ操作の呼び出し元 (このループの run) の RunId を返す。
    pub(crate) fn caller_run_id(&self) -> RunId {
        self.task.run_id
    }

    pub(crate) fn run_config(&self) -> &RunConfig {
        &self.task.config
    }

    pub(crate) fn phase(&self) -> AgentRunPhase {
        self.run_state.phase()
    }

    pub(crate) fn run_role(&self) -> Role {
        self.task.role
    }

    /// この run から参照できる skill レジストリを返す (未設定なら None)。
    pub(crate) fn skills(&self) -> Option<&Arc<SkillRegistry>> {
        self.shared.skills.as_ref()
    }

    /// 委譲の記録として Delegated イベントを発行する。
    pub(crate) fn emit_delegated(&self, session_id: &str, target: &str) {
        self.shared.bus.emit(Event::new(LifecycleEvent::Delegated {
            session_id: session_id.to_string(),
            target: target.to_string(),
        }));
    }

    async fn execute(
        &mut self,
        mut archive_cache_diagnostic: Option<crate::quiesce::ArchiveCacheDiagnostic>,
        prompt_after_recovery_waits: bool,
    ) {
        if let Some(runtime) = self.runtime() {
            let _ = runtime.user_answers(self.task.run_id);
        }
        // E: a history that ends in an SDK rejection that was not continued is never continued
        // from here (the only way on is the release round below, which the round that saved the
        // pair arms). A history that is waiting on tools is read whole, as it was saved.
        let extent = if self.recovery_waits.is_empty() {
            crate::sdk_rejection::Extent::Safe
        } else {
            crate::sdk_rejection::Extent::Whole
        };
        if crate::sdk_rejection::pending(&self.context.messages, extent) {
            self.finish_error(crate::sdk_rejection::CONTINUATION_REFUSED.to_owned());
            return;
        }
        if !self.resume_recovery_waits().await {
            return;
        }
        if prompt_after_recovery_waits {
            let prompt = self.task.prompt.clone();
            self.append_user_message(&prompt, self.initial_prompt_pending.clone());
        }
        // What the completion of a stopped SDK boundary proved about the request that follows
        // it, until that request has been sent.
        let mut recovered: Option<compaction::sdk_stopped::Recovered> = None;
        loop {
            // The round that saved the pair of an SDK rejection arms exactly one release round.
            // Any other round over such a history is refused.
            let releasing = std::mem::take(&mut self.release_next);
            if !releasing
                && crate::sdk_rejection::pending(
                    &self.context.messages,
                    crate::sdk_rejection::Extent::Safe,
                )
            {
                self.finish_error(crate::sdk_rejection::CONTINUATION_REFUSED.to_owned());
                return;
            }
            if !releasing
                && !self
                    .quiesce_safe_point(crate::checkpoint::CheckpointBoundary::BeforeModelRequest)
                    .await
            {
                return;
            }
            if let Some(kind) = self.interrupted() {
                self.finish_interrupted(kind);
                return;
            }
            if !releasing && !self.hold_first_request_for_quota().await {
                return;
            }
            // A boundary that stopped the run's SDK session and was not committed is completed
            // before anything else: nothing else may replace the history or send the run's next
            // request while it stands.
            let mut just_recovered = false;
            {
                use compaction::sdk_stopped::{self as stopped, Class, Recovery};
                match stopped::standing(self) {
                    Class::Clear => {}
                    Class::Stop(reason) => {
                        self.finish_error(reason);
                        return;
                    }
                    Class::Recover(held) => {
                        let outcome = stopped::recover(self, &held).await;
                        match stopped::take_recovered(outcome, &mut self.compaction) {
                            Ok(proved) => {
                                recovered = Some(proved);
                                just_recovered = true;
                            }
                            Err(Recovery::Stopped(reason)) => {
                                if let Some(kind) = self.interrupted() {
                                    self.finish_interrupted(kind);
                                } else {
                                    self.finish_error(reason);
                                }
                                return;
                            }
                            Err(_) => return,
                        }
                    }
                }
            }
            // The release round adds nothing to the history and delivers nothing: input,
            // notifications and the like wait for the round after it (R2a).
            if !releasing {
                // Ordinary follow-ups wait for Stop unless the host explicitly
                // requests delivery at this safe (post-tools) turn boundary.
                self.flush_scheduled_user_messages();
                if let Err(error) = self.flush_user_answers() {
                    self.finish_error(error);
                    return;
                }
                if let Err(error) = self.flush_lane_deliveries() {
                    self.finish_error(error);
                    return;
                }
                self.inject_parent_messages();
                self.inject_question_notices();
                self.inject_completion_notices();
                for notice in self
                    .shared
                    .executor
                    .take_shell_job_notifications(&self.task.run_id.to_string())
                {
                    // Append without rewriting the already-sent provider prefix.
                    self.context.push_generated_user(&notice);
                    self.publish_message_count();
                }
                self.flush_file_touches();
            }
            match self.publish_budget() {
                crate::budget_tracker::BudgetDecision::Continue => {}
                crate::budget_tracker::BudgetDecision::Exhausted(_) => return,
            }
            let mut boundary_compactions = compaction::diagnostics::BoundaryCompactions::default();
            if !releasing {
                self.compaction.turn_counter = self.compaction.turn_counter.saturating_add(1);
                self.compaction.compacted_this_boundary = false;
                // Resolve D3 and scope before manual/automatic/window compaction so
                // no preparation request can see the previous route's reasoning. The
                // completion of a stopped boundary has proved its own request instead, on a
                // copy of the run's records, and the preparation would pin and prepare from them.
                if !just_recovered {
                    let preparation_invocation = AgentInvocationContext {
                        summary_stage: Default::default(),
                        video_history: Default::default(),
                        sdk_boundary: None,
                        btw: None,
                        attempts: None,
                        turn: Some(self.turn.clone()),
                        category: self.task.config.category.clone(),
                        review_basis: self.task.config.review_basis.clone(),
                        run_id: self.task.run_id.to_string(),
                        model_preference: self.channels.model_preference_rx.borrow().clone(),
                        purpose: event_bus::RequestPurpose::Agent,
                        model_system_destination: self.model_system_destination(),
                        cache_observation: None,
                    };
                    let preparation_model = self
                        .shared
                        .model
                        .invocation_snapshot()
                        .unwrap_or_else(|| Arc::clone(&self.shared.model));
                    let visible = self.context.visible_messages();
                    let preparation = tokio::select! {
                        biased;
                        changed = self.channels.cancel_rx.changed() => {
                            if changed.is_ok() && let Some(kind) = self.interrupted() {
                                self.finish_interrupted(kind);
                                return;
                            }
                            continue;
                        }
                        result = preparation_model.prepare_replay_context(
                            &preparation_invocation, self.task.role, &visible,
                            &self.tool_specs, &self.context.responses_replay,
                        ) => result,
                    };
                    match preparation {
                        Ok(()) | Err(crate::RuntimeError::ResponsesScopeChanged { .. })
                            if self
                                .input_selection_transition
                                .as_ref()
                                .is_some_and(|t| !t.prepared) =>
                        {
                            let actual = match preparation_model.initial_prompt_selection(
                                &preparation_invocation,
                                self.task.role,
                                !self.tool_specs.is_empty(),
                            ) {
                                Ok(actual) => actual,
                                Err(error) => {
                                    self.finish_error(error.to_string());
                                    return;
                                }
                            };
                            let selected = actual.as_ref().map_or_else(
                                || compaction::selected_model(self),
                                |actual| {
                                    format!("{}/{}", actual.target.profile, actual.target.model_id)
                                },
                            );
                            if let Err(error) = compaction::prepare_model_switch(
                                self,
                                &selected,
                                false,
                                actual.map(|actual| actual.target.member_key()),
                            )
                            .await
                            {
                                self.finish_error(error.to_string());
                                return;
                            }
                            if let Some(transition) = &mut self.input_selection_transition {
                                transition.prepared = true;
                            }
                            preparation_model.model_switch_prepared(
                                &preparation_invocation,
                                self.task.role,
                                &selected,
                            );
                            continue;
                        }
                        Ok(()) => {}
                        Err(crate::RuntimeError::ModelSwitch {
                            selected,
                            resummarize,
                            member,
                            last_failure,
                        }) if self.model_switches < MAX_MODEL_SWITCHES => {
                            self.model_switches += 1;
                            self.note_switch_failure(last_failure);
                            if let Err(error) = compaction::prepare_model_switch(
                                self,
                                &selected,
                                resummarize,
                                member.map(|member| *member),
                            )
                            .await
                            {
                                if let Some(kind) = self.interrupted() {
                                    self.finish_interrupted(kind);
                                } else {
                                    self.finish_error(error.to_string());
                                }
                                return;
                            }
                            preparation_model.model_switch_prepared(
                                &preparation_invocation,
                                self.task.role,
                                &selected,
                            );
                            continue;
                        }
                        Err(crate::RuntimeError::ResponsesScopeChanged { actual, selected })
                            if self.model_switches < MAX_MODEL_SWITCHES =>
                        {
                            self.model_switches += 1;
                            if let Err(error) = compaction::prepare_responses_scope(
                                self,
                                &selected,
                                actual.map(|s| *s),
                            )
                            .await
                            {
                                if let Some(kind) = self.interrupted() {
                                    self.finish_interrupted(kind);
                                } else {
                                    self.finish_error(error.to_string());
                                }
                                return;
                            }
                            continue;
                        }
                        Err(crate::RuntimeError::ModelSwitch { last_failure, .. }) => {
                            self.note_switch_failure(last_failure);
                            self.finish_error(self.model_switch_limit_reason());
                            return;
                        }
                        Err(error) => {
                            self.finish_error(error.to_string());
                            return;
                        }
                    }
                }
                let requested_gen = *self.channels.compact_rx.borrow();
                if !self.boundary_context_deferred
                    && !self.compaction.restart_b_pending
                    && requested_gen > self.compaction.last_handled_gen
                {
                    if self.benchmark.is_some() {
                        self.finish_error(
                            "benchmark unsupported: selected leaf requested manual compaction"
                                .into(),
                        );
                        return;
                    }
                    self.compaction.last_handled_gen = requested_gen;
                    let result = compaction::compact_now(self, CompactionReason::Manual).await;
                    if result
                        .as_ref()
                        .is_err_and(|error| error.is_tool_input_secret())
                    {
                        return;
                    }
                    boundary_compactions.observe(&result);
                    if let Err(error) = result {
                        tracing::warn!(%error, "manual compaction failed");
                    }
                } else if !self.boundary_context_deferred {
                    let visible = self.context.visible_messages();
                    let estimated = self.estimated_context_tokens(&visible);
                    let (window, _) = self.resolved_context_window();
                    // 閾値未満の境界を観測したら自動トリガを再武装する (ラチェット解除)。
                    if (estimated as f64) < window as f64 * self.shared.compaction.threshold {
                        self.compaction.auto_suspended = false;
                    }
                    if compaction::policy::should_trigger(
                        &self.compaction,
                        &self.shared.compaction,
                        estimated,
                        window,
                    ) == TriggerDecision::Trigger
                    {
                        let result =
                            compaction::compact_now(self, CompactionReason::Automatic).await;
                        if result
                            .as_ref()
                            .is_err_and(|error| error.is_tool_input_secret())
                        {
                            return;
                        }
                        boundary_compactions.observe(&result);
                        match result {
                            Ok(outcome) if outcome.still_above_threshold => tracing::warn!(
                                estimated_tokens_before = outcome.estimated_tokens_before,
                                estimated_tokens_after = outcome.estimated_tokens_after,
                                context_window_tokens = window,
                                "automatic compaction remains above threshold"
                            ),
                            Ok(_) => {}
                            Err(error) => {
                                tracing::warn!(%error, "automatic compaction skipped or failed");
                            }
                        }
                    }
                }
            }
            // A compaction of this round that stopped the SDK session and could not take the
            // run over leaves its boundary to be completed: the run's request is not sent.
            if !releasing && let Some(reason) = compaction::sdk_stopped::stopping_reason(self) {
                self.finish_error(reason);
                return;
            }
            let mut invocation = AgentInvocationContext {
                summary_stage: Default::default(),
                video_history: Default::default(),
                sdk_boundary: None,
                attempts: None,
                turn: Some(self.turn.clone()),
                category: self.task.config.category.clone(),
                review_basis: self.task.config.review_basis.clone(),
                run_id: self.task.run_id.to_string(),
                model_preference: self.channels.model_preference_rx.borrow().clone(),
                purpose: event_bus::RequestPurpose::Agent,
                model_system_destination: if recovered.is_some() {
                    // The member of the stopped session, which `recover` proved the request goes
                    // to: the one the frozen instructions were made for.
                    compaction::sdk_stopped::recovery_invocation(self).model_system_destination
                } else {
                    self.model_system_destination()
                },
                // The release request is answered by the session that holds the batch and by
                // nothing else: no side question may be answered from a history with the pair.
                btw: if releasing {
                    None
                } else {
                    self.runtime()
                        .map(|runtime| runtime.btw_publisher(self.task.run_id))
                },
                cache_observation: Some(self.cache_observation.clone()),
            };
            match self.publish_budget() {
                crate::budget_tracker::BudgetDecision::Continue => {}
                crate::budget_tracker::BudgetDecision::Exhausted(_) => return,
            }
            let (window, _) = self.resolved_context_window();
            if !releasing {
                self.append_boundary_context();
                if !self.draw_after_batch() {
                    return;
                }
            }
            let mut visible_messages = self.context.visible_messages();
            let (mut estimated, mut estimate_basis) = self.estimated_context(&visible_messages);
            // A cooldown or the post-compaction latch must not terminate a run
            // when one more compaction can still make the next request fit.
            while !releasing
                && estimated >= window
                && !self.boundary_context_deferred
                && !self.compaction.restart_b_pending
            {
                if self.benchmark.is_some() {
                    self.finish_error(
                        "benchmark unsupported: selected leaf requires context compaction".into(),
                    );
                    return;
                }
                let result = compaction::compact_now(self, CompactionReason::Automatic).await;
                if result
                    .as_ref()
                    .is_err_and(|error| error.is_tool_input_secret())
                {
                    return;
                }
                boundary_compactions.observe(&result);
                match result {
                    Ok(_) => {
                        self.append_boundary_context();
                        if !self.draw_after_batch() {
                            return;
                        }
                        visible_messages = self.context.visible_messages();
                        let after;
                        (after, estimate_basis) = self.estimated_context(&visible_messages);
                        if after >= estimated {
                            estimated = after;
                            break;
                        }
                        estimated = after;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "context limit compaction could not proceed");
                        break;
                    }
                }
            }
            if !releasing && let Some(reason) = compaction::sdk_stopped::stopping_reason(self) {
                self.finish_error(reason);
                return;
            }
            // The release round never compacts; a request that does not fit ends at the provider.
            if estimated >= window && !releasing {
                let reason = compaction::diagnostics::exhausted_reason(
                    estimated,
                    window,
                    estimate_basis,
                    &boundary_compactions,
                    &compaction::diagnostics::ContextBreakdown::measure(
                        &visible_messages,
                        &self.tool_specs,
                    ),
                );
                compaction::diagnostics::emit_exhausted(self, &reason);
                self.finish_error(reason);
                return;
            }
            // The last of the runtime's own additions. It is never added to a request that was
            // prepared or saved earlier, and it needs room of its own.
            if !releasing && self.append_plan_reminder(self.benchmark.is_some(), estimated, window)
            {
                visible_messages = self.context.visible_messages();
                (estimated, _) = self.estimated_context(&visible_messages);
            }
            if !releasing
                && (self.boundary_pending || self.host_inputs().unrecorded().next().is_some())
            {
                self.boundary_pending = false;
                if let Err(error) = crate::restore::persist_checkpoint(self) {
                    self.boundary_pending = true;
                    let cause = EndCause::from_snapshot(&error, self.intent_activity_failed.get());
                    self.finish_persistence_error("Cannot persist prepared provider input", cause);
                    return;
                }
            }
            // Only an actual lane-root request advances activity. In particular,
            // lane_list reads and a completed-turn restore waiting for input do not.
            if self.task.parent.is_none()
                && self.task.config.lane_scope.is_some()
                && let Some(runtime) = self.runtime()
            {
                #[cfg(test)]
                let execution = runtime.execution_snapshot(self.task.run_id).ok();
                #[cfg(test)]
                if let Some(execution) = &execution {
                    runtime
                        .execution_hook(crate::runtime::HookPoint::BeforeLaneActivity, execution);
                }
                if let Err(error) = runtime.record_lane_activity(self.task.run_id) {
                    #[cfg(test)]
                    if let Some(execution) = &execution {
                        runtime.execution_hook(
                            crate::runtime::HookPoint::LaneActivityFailed,
                            execution,
                        );
                    }
                    // Stop/Cancel can fence this write after the earlier
                    // interrupt checks, but must not mask a ledger failure.
                    if matches!(
                        error,
                        crate::lanes::LaneActivityError::Validation(
                            crate::RuntimeError::RunTerminated { .. }
                        )
                    ) && let Some(kind) = self.interrupted()
                    {
                        self.finish_interrupted(kind);
                    } else {
                        self.finish_error(format!("Cannot persist lane activity: {error}"));
                    }
                    return;
                }
            }
            if let Some(runtime) = self.runtime() {
                match runtime.goal_model_request(
                    self.task.run_id,
                    self.task.config.purpose,
                    self.task.config.budget.max_tokens.bounded(),
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        self.finish_error("Goal cumulative budget exhausted".into());
                        return;
                    }
                    Err(error) => {
                        self.finish_error(error);
                        return;
                    }
                }
            }
            if let Err(error) = self.capture_benchmark(&invocation, &visible_messages).await {
                self.finish_error(error.to_string());
                return;
            }
            // Benchmark capture can replace the model with its frozen settings.
            // Retain that effective model for both chat and its hosted tools.
            let invocation_model = self
                .shared
                .model
                .invocation_snapshot()
                .unwrap_or_else(|| Arc::clone(&self.shared.model));
            if let Some(proved) = &recovered
                && !Arc::ptr_eq(&proved.generation, &invocation_model)
            {
                self.finish_error(
                    crate::model::sdk_recovery_refused("the model configuration was reloaded")
                        .to_string(),
                );
                return;
            }
            if !releasing
                && !self
                    .quiesce_safe_point(crate::checkpoint::CheckpointBoundary::BeforeModelRequest)
                    .await
            {
                return;
            }
            if releasing && !self.arm_sdk_release(invocation_model.as_ref()) {
                return;
            }
            if let Some(error) =
                self.first_request_quota_refusal(invocation_model.as_ref(), &invocation)
            {
                self.finish_error(error.to_string());
                return;
            }
            self.publish_context(&visible_messages, estimated, window);
            let started_before = self.provider_request_started;
            self.provider_request_started = true;
            let reservation = self.initial_provider_reservation.take();
            // Every preparation above has declared its facts by now. The boundary goes to the
            // first attempt of this request only.
            invocation.sdk_boundary = self.sdk_boundary.handle(&self.task.run_id.to_string());
            invocation.video_history = self.video.history(&self.context.messages);
            // Only a call that is neither a release round nor a recovered request may leave a
            // wait for a resident SDK place when a quiesce wants its acknowledgement.
            let call = crate::MainCall {
                resident_yield: (!releasing && recovered.is_none()).then(|| self.resident_yield()),
                ..crate::MainCall::default()
            };
            // Whatever the call ends in (and a cancel after a grant included), the route pins it
            // wrote reach the live model, which a reload may have replaced meanwhile.
            let carry = PinCarry {
                from: Arc::clone(&invocation_model),
                to: Arc::clone(&self.shared.model),
                run: self.task.run_id.to_string(),
            };
            let completion = tokio::select! {
                biased;
                changed = self.channels.cancel_rx.changed() => {
                    if changed.is_ok() && let Some(kind) = self.interrupted() {
                        self.finish_interrupted(kind);
                        return;
                    }
                    continue;
                }
                () = crate::AgentRuntime::wait_clean_stop_retirement(self.shared.runtime.clone()) => {
                    self.clean_retired = true;
                    return;
                }
                result = invocation_model.complete_streaming_with_replay_reserved(
                    &invocation,
                    self.task.role,
                    &visible_messages,
                    &self.tool_specs,
                    &self.shared.bus,
                    &self.context.responses_replay,
                    reservation,
                    recovered.as_ref().map(|proved| &proved.first),
                    &call,
                ) => result,
            };
            drop(carry);
            // A call that may have put anything on the wire ends the run's claim that its SDK session
            // was never written to.
            if !call.unsent() && !call.unsent_refusal() {
                self.sdk_unsent_basis = false;
            }
            // Whether that attempt succeeded or not, it used the boundary up.
            self.sdk_boundary.settle();
            invocation.sdk_boundary = None;
            recovered = None;
            // Whether this attempt offered video reading is read off the request that went out,
            // once: taking the input removes it from the model.
            let provider_input =
                invocation_model.checkpoint_provider_input(&self.task.run_id.to_string());
            let video_declared = provider_input
                .as_ref()
                .is_some_and(|input| providers::message::video::declares(&input.request.tools));
            let attempt_captured = provider_input.is_some();
            if let Some(input) = provider_input {
                if let Some(diagnostic) = archive_cache_diagnostic.take()
                    && let Some(previous) = &self.last_provider_input
                {
                    diagnostic.observe(self.task.run_id, previous, &input);
                }
                if self.last_provider_input.as_ref() != Some(&input) {
                    self.input_selection_transition = None;
                }
                if let Some(system) = &mut self.context.model_system {
                    system.observe_wire(&input.member_key());
                }
                self.last_provider_input = Some(input);
            }
            if let Ok(response) = &completion
                && response.usage_reported
            {
                let usage = response.usage;
                self.observe_context_usage(
                    usage
                        .context_tokens
                        .unwrap_or_else(|| usage.input_tokens.saturating_add(usage.output_tokens)),
                    window,
                );
            }
            self.activity(event_bus::RunActivity::Idle);
            let sdk_answered = invocation_model.take_sdk_answer(&self.task.run_id.to_string());
            let response = match completion {
                Ok(response) => {
                    // Preparation can still be refused by goal limits, Stop,
                    // routing or the provider. Only a successful request proves
                    // the post-compaction details reached the model. Refund
                    // before dispatching this response's tool calls.
                    if self.observe_lane_presentations(&visible_messages) {
                        self.boundary_pending = true;
                    }
                    self.context.harness_notice_pending = false;
                    self.model_switches = 0;
                    self.last_switch_failure = None;
                    // The live session that answered keeps what it was sent next to its record,
                    // for a run restored later without an activation (nothing here can fail).
                    if sdk_answered.is_some()
                        && attempt_captured
                        && let (Some(runtime), Some(input)) =
                            (self.runtime(), self.last_provider_input.as_ref())
                    {
                        runtime.record_catalog_evidence(self.task.run_id, input, &self.policy);
                    }
                    response
                }
                Err(crate::RuntimeError::ResidentWithdrawn) => {
                    // The request left the line for a resident place before anything was sent,
                    // offered or recorded: the flag is what it was, and the turn starts again, where
                    // the safe point acknowledges. Not a model switch, and not counted as one.
                    debug_assert!(call.unsent());
                    self.provider_request_started = started_before;
                    continue;
                }
                Err(crate::RuntimeError::ResponsesScopeChanged { actual, selected })
                    if self.model_switches < MAX_MODEL_SWITCHES =>
                {
                    if call.unsent() {
                        self.provider_request_started = started_before;
                    }
                    self.model_switches += 1;
                    if let Err(error) =
                        compaction::prepare_responses_scope(self, &selected, actual.map(|s| *s))
                            .await
                    {
                        if let Some(kind) = self.interrupted() {
                            self.finish_interrupted(kind);
                        } else {
                            self.finish_error(error.to_string());
                        }
                        return;
                    }
                    continue;
                }
                Err(crate::RuntimeError::ModelSwitch {
                    selected,
                    resummarize,
                    member,
                    last_failure,
                }) if self.model_switches < MAX_MODEL_SWITCHES => {
                    // The router already moved the pin; prepare the history and send again.
                    if call.unsent() {
                        self.provider_request_started = started_before;
                    }
                    self.model_switches += 1;
                    self.note_switch_failure(last_failure);
                    if let Err(error) = compaction::prepare_model_switch(
                        self,
                        &selected,
                        resummarize,
                        member.map(|member| *member),
                    )
                    .await
                    {
                        if let Some(kind) = self.interrupted() {
                            self.finish_interrupted(kind);
                        } else {
                            self.finish_error(error.to_string());
                        }
                        return;
                    }
                    invocation_model.model_switch_prepared(&invocation, self.task.role, &selected);
                    continue;
                }
                Err(crate::RuntimeError::ModelSwitch { last_failure, .. }) => {
                    self.note_switch_failure(last_failure);
                    let reason = self.model_switch_limit_reason();
                    tracing::error!(run_id = ?self.task.run_id, reason = %reason, "agent run failed");
                    let _ = self.transition(AgentRunPhase::Error, Some(reason));
                    return;
                }
                Err(error) => {
                    let reason = error.to_string();
                    tracing::error!(run_id = ?self.task.run_id, reason = %reason, "agent run failed");
                    self.unsent_first_pending = self.sdk_unsent_basis
                        && call.unsent_refusal()
                        && crate::restore::holds_no_answer(&self.context.messages)
                        && self.context.checkpoints().is_empty();
                    let _ = self.transition(AgentRunPhase::Error, Some(reason));
                    return;
                }
            };
            self.boundary_context_deferred = false;
            self.compaction.restart_b_pending = false;
            self.plan_notice.response_received();
            if self.plan_reminder_applies() {
                self.plan_reminder.response_accepted();
            }
            // A provider may omit usage (Codex does). The placeholder zero is not a
            // measurement: it must not reach the rules budget, the context baseline or
            // the cumulative budgets as "nothing used". Charge an estimate from the
            // serialized request and response instead, and leave `last_usage` empty so
            // context sizing falls back to the byte estimate too.
            let usage = if response.usage_reported {
                self.last_usage = Some(response.usage);
                response.usage
            } else {
                self.last_usage = None;
                let request = self.estimated_context_tokens(&self.context.visible_messages());
                tracing::warn!(
                    run_id = ?self.task.run_id,
                    estimated_input_tokens = request,
                    "provider reported no usage; charging an estimate"
                );
                compaction::estimator::estimated_usage(request, &response.message)
            };
            if let Some(session) = &mut self.rules_session {
                session.set_last_usage(usage);
            }
            self.budget.usage(usage);
            if let Some(runtime) = self.runtime()
                && let Err(error) =
                    runtime.goal_usage(self.task.run_id, self.task.config.purpose, usage)
            {
                self.finish_error(error);
                return;
            }
            match self.publish_budget() {
                crate::budget_tracker::BudgetDecision::Continue => {}
                crate::budget_tracker::BudgetDecision::Exhausted(_) => return,
            }
            if let Err(error) = crate::tool_input_secret::check_response(&response.message) {
                self.finish_error(error.to_string());
                return;
            }
            // A reserved video call is judged before the response joins the history; a refusal
            // leaves the history as it was, so the run goes on from a new input.
            self.video.declared = video_declared;
            self.video.native_calls = match video::check_response(
                &self.context.messages,
                &response.message,
                video_declared,
            ) {
                Ok(native) => native,
                Err(error) => {
                    self.finish_error(video::refusal_reason(&error));
                    return;
                }
            };
            // A batch the Claude Code CLI itself rejected: the provider holds it and the run
            // commits it as a pair, then releases it once (ADR 0048). Only an SDK answer can
            // carry one; the same name from any other backend is an ordinary unknown tool.
            let rejection = if sdk_answered.is_some() {
                invocation_model.take_sdk_rejection(&self.task.run_id.to_string())
            } else {
                None
            };
            if sdk_answered.is_some() {
                let uses_reserved = response.message.content.iter().any(|block| {
                    matches!(block, ContentBlock::ToolUse { name, .. }
                        if name == providers::SDK_UNAVAILABLE_TOOL)
                });
                let checked = match &rejection {
                    Some(view) => crate::sdk_rejection::resolve(
                        &response.message,
                        view,
                        &self.context.messages,
                    )
                    .and_then(|()| crate::sdk_rejection::check_secrets(&response.message, view)),
                    None if uses_reserved => Err(crate::sdk_rejection::NOT_HELD.to_owned()),
                    None => Ok(()),
                };
                if let Err(reason) = checked {
                    self.finish_error(reason);
                    return;
                }
            }
            let finish_reason = response.finish_reason;
            let mut tool_uses: Vec<(String, String, serde_json::Value)> = response
                .message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse { id, name, input } => {
                        Some((id.clone(), name.clone(), input.clone()))
                    }
                    ContentBlock::Compaction { .. } => {
                        tracing::warn!("この処理では compaction block をスキップします");
                        None
                    }
                    ContentBlock::Image { .. }
                    | ContentBlock::Text { .. }
                    | ContentBlock::Reasoning { .. }
                    | ContentBlock::Anthropic { .. }
                    | ContentBlock::ResponsesReasoning { .. }
                    | ContentBlock::ToolResult { .. } => None,
                })
                .collect();
            // A cloud run judges and keeps the ids of every call, run or not.
            let response_ids = self.cloud_response_ids(&tool_uses);
            // The pair's calls are not run: they are answered by the CLI's results, not dispatched.
            if rejection.is_some() {
                tool_uses.clear();
            }
            let has_tool_uses = !tool_uses.is_empty();
            let continues = has_tool_uses || rejection.is_some();
            // Every call of an SDK response is checked before anything runs or is recorded: a call
            // ID repeated within the response, or one the history already used, would answer two
            // calls with one result. The response that continues a released pair is committed
            // whole or not at all.
            if (sdk_answered.is_some() || releasing) && !tool_uses.is_empty() {
                let reused = {
                    let used = crate::sdk_rejection::used_ids(&self.context.messages);
                    let mut seen = std::collections::HashSet::new();
                    tool_uses
                        .iter()
                        .any(|(id, _, _)| !seen.insert(id.as_str()) || used.contains(id.as_str()))
                };
                if reused {
                    self.finish_error(
                        if releasing {
                            crate::sdk_rejection::SDK_RELEASE_DUPLICATE_TOOL_ID
                        } else {
                            crate::sdk_rejection::SDK_REUSED_TOOL_ID
                        }
                        .to_owned(),
                    );
                    return;
                }
            }
            if let Some(reason) = self.cloud_refusal(&response_ids) {
                self.finish_error(reason);
                return;
            }
            if !self.guard_identical_calls(&tool_uses) {
                return;
            }
            self.observe_retracted_delegates(&tool_uses);
            if let Err(error) = self.validate_execution_mutation().await {
                // Stop/Cancel can be accepted after the select chose a ready
                // response. Its mutation fence is not a new execution error.
                // A stale incarnation without an interrupt remains an error.
                if matches!(error, crate::RuntimeError::RunTerminated { .. })
                    && let Some(kind) = self.interrupted()
                {
                    self.finish_interrupted(kind);
                } else {
                    self.finish_error(error.to_string());
                }
                return;
            }
            // Keep a complete observational copy: display/storage subscribers can
            // lose individual deltas, while the provider response remains intact.
            let reasoning: Vec<String> = response
                .message
                .content
                .iter()
                .filter_map(ContentBlock::reasoning_text)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned)
                .collect();
            let text = response
                .message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    ContentBlock::Compaction { .. } => {
                        tracing::warn!("テキスト抽出では compaction block をスキップします");
                        None
                    }
                    _ => None,
                })
                .collect::<String>();
            let settled_generation = if !continues
                && finish_reason == FinishReason::Stop
                && let Some(btw) = &invocation.btw
            {
                btw.settle(response.message.clone())
            } else {
                None
            };
            // Execution keeps the original arguments extracted above. Only the new
            // history entry gets a valid replay envelope; {} never authorizes a call.
            let mut saved_message = response.message;
            for block in &mut saved_message.content {
                block.normalize_tool_input_for_replay();
            }
            self.context.push_assistant(saved_message);
            if let Some(view) = &rejection {
                self.context.push_sdk_rejection(view.result_messages());
                self.verification_reject_batch();
            }
            self.issue_cloud_ids(&response_ids);
            if let Some(profile) = sdk_answered {
                self.note_sdk_response_adopted(profile);
            }
            self.idle_settled = settled_generation.map(|generation| idle_compaction::Settled {
                generation,
                raw_len: self.context.messages.len(),
                checkpoints: self.context.checkpoints().len(),
            });
            self.completed_turn_end = (!continues && finish_reason == FinishReason::Stop)
                .then_some(self.context.messages.len());
            if self.completed_turn_end.is_some()
                && let Some(runtime) = self.runtime()
                && let Err(error) = runtime.capture_pending_reference_at(
                    self.task.run_id,
                    text.clone(),
                    self.context.messages.len(),
                )
            {
                self.completed_turn_end = None;
                self.finish_error(format!("Cannot persist assistant explanation: {error}"));
                return;
            }
            // Published before the text so a transcript shows the reasoning first. It is
            // a copy: nothing of it enters the context or the provider request.
            for text in reasoning {
                self.shared
                    .bus
                    .emit(Event::new(MessageEvent::ReasoningCompleted {
                        run_id: self.task.run_id.to_string(),
                        text,
                    }));
            }
            self.shared
                .bus
                .emit(Event::new(MessageEvent::MessageCompleted {
                    run_id: self.task.run_id.to_string(),
                    text,
                }));
            self.compaction.last_usage_estimated_tokens = Some(
                compaction::estimator::estimate_tokens(&self.context.visible_messages()),
            );
            self.publish_message_count();
            if has_tool_uses {
                match crate::restore::persist_tool_intent(self) {
                    Ok(saved) => self.arm_cloud_calls(&saved, &tool_uses),
                    Err(error) => {
                        let cause =
                            EndCause::from_snapshot(&error, self.intent_activity_failed.get());
                        self.finish_persistence_error(
                            "Cannot record tool intent before execution",
                            cause,
                        );
                        return;
                    }
                }
            }
            self.activity(event_bus::RunActivity::Tools);
            if let Some(cause) = self.intent_activity_failed.get().cloned() {
                self.finish_persistence_error("durable intent persistence failed", cause);
                return;
            }
            if rejection.is_none() {
                let proceed = self
                    .execute_tools(tool_uses, &invocation, invocation_model.as_ref())
                    .await;
                self.expire_cloud_calls();
                if !proceed {
                    return;
                }
            }
            // The pair has no tools to apply: its round goes straight to the save below.
            if rejection.is_none()
                && !self
                    .quiesce_safe_point(crate::checkpoint::CheckpointBoundary::ToolsApplied)
                    .await
            {
                return;
            }
            if !self.checkpoint_uninterrupted() {
                return;
            }
            let mut write_error = None;
            let snapshot = match self.save_checkpoint(&mut write_error) {
                Ok(snapshot) => snapshot,
                Err(error @ crate::restore::SnapshotError::AssistantReference(_)) => {
                    let cause = EndCause::from_snapshot(&error, self.intent_activity_failed.get());
                    self.finish_persistence_error(
                        "Cannot persist required checkpoint state",
                        cause,
                    );
                    return;
                }
                Err(error) => {
                    self.finish_unsaved(
                        &format!("Cannot persist required checkpoint state: {error}"),
                        write_error,
                    );
                    return;
                }
            };
            if rejection.is_some() {
                // Only a pair that is confirmed saved is released: a later save that succeeds does
                // not make up for this one (the history it saves would hold the pair as well).
                if !matches!(
                    snapshot,
                    crate::checkpoint::SnapshotReference::RunContext { .. }
                ) {
                    self.finish_unsaved(crate::sdk_rejection::NOT_SAVED, write_error);
                    return;
                }
                self.release_next = true;
            } else if releasing
                && !matches!(
                    snapshot,
                    crate::checkpoint::SnapshotReference::RunContext { .. }
                )
            {
                // The answer to a release that is not confirmed saved ends the run: the saved
                // history still ends in the pair, and only the terminal save can commit the answer.
                self.finish_unsaved(crate::sdk_rejection::RELEASE_NOT_SAVED, write_error);
                return;
            }
            if continues {
                self.budget.finish_round();
                match self.publish_budget() {
                    crate::budget_tracker::BudgetDecision::Continue => {}
                    crate::budget_tracker::BudgetDecision::Exhausted(_) => return,
                }
                continue;
            }

            match finish_reason {
                FinishReason::ToolUse => continue,
                FinishReason::Stop => {
                    if let Some(kind) = self.interrupted() {
                        self.finish_interrupted(kind);
                        return;
                    }
                    match self.flush_user_answers() {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(error) => {
                            self.finish_error(error);
                            return;
                        }
                    }
                    if self
                        .shared
                        .executor
                        .has_unobserved_shell_jobs(&self.task.run_id.to_string())
                    {
                        // The model keeps answering without dealing with the jobs; asking
                        // again with the same words would never end. Name them, and stop the
                        // run when naming them did not help. Only a job being dealt with
                        // (read, stopped, acknowledged) restarts the count: other tool calls,
                        // failed ones included, do not, and the total is capped as well.
                        let jobs = self
                            .shared
                            .executor
                            .unobserved_shell_job_summaries(&self.task.run_id.to_string());
                        let handles: std::collections::BTreeSet<String> = jobs
                            .iter()
                            .filter_map(|job| job.split(' ').next().map(str::to_owned))
                            .collect();
                        if self.reminded_jobs.difference(&handles).next().is_some() {
                            self.unobserved_job_reminders = 0;
                        }
                        self.reminded_jobs = handles;
                        self.unobserved_job_reminders += 1;
                        self.total_job_reminders += 1;
                        if self.unobserved_job_reminders > MAX_UNOBSERVED_JOB_REMINDERS
                            || self.total_job_reminders > MAX_TOTAL_JOB_REMINDERS
                        {
                            let reminders =
                                if self.unobserved_job_reminders > MAX_UNOBSERVED_JOB_REMINDERS {
                                    format!("{MAX_UNOBSERVED_JOB_REMINDERS} reminders")
                                } else {
                                    format!("{MAX_TOTAL_JOB_REMINDERS} reminders in all")
                                };
                            self.finish_error(format!(
                                "shell jobs stayed unobserved after {reminders}: {}",
                                jobs.join(", ")
                            ));
                            return;
                        }
                        self.context
                            .push_generated_user(&unobserved_jobs_reminder(&jobs));
                        continue;
                    }
                    if self.flush_aside() {
                        continue;
                    }
                    match self.user_question_readiness() {
                        Ok(questions::UserQuestionReadiness::Ready) => {}
                        Ok(questions::UserQuestionReadiness::AnswersAvailable) => continue,
                        Ok(questions::UserQuestionReadiness::Waiting) => {
                            if !self.wait_for_input().await {
                                return;
                            }
                            continue;
                        }
                        Err(error) => {
                            self.finish_error(error);
                            return;
                        }
                    }
                    if let Some(runtime) = self.runtime() {
                        match runtime.pending_direct_child_questions(self.task.run_id) {
                            Ok(children) if !children.is_empty() => {
                                self.context.push_generated_user(&format!(
                                    "Direct children need answers: {}. Use subagent_questions, then answer_subagent_question or ask_user before finishing.",
                                    children.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
                                ));
                                self.publish_message_count();
                                continue;
                            }
                            Ok(_) => {}
                            Err(error) => {
                                self.finish_error(error);
                                return;
                            }
                        }
                    }
                    if self.thread_goal_boundary().await {
                        continue;
                    }
                    if let Some(kind) = self.interrupted() {
                        self.finish_interrupted(kind);
                        return;
                    }
                    if self.flush_aside() {
                        continue;
                    }
                    if !self.task.config.interactive
                        || (self.resumed && !self.task.config.keep_alive)
                    {
                        if self.finish_success() {
                            return;
                        }
                        continue;
                    }
                    if !self.wait_for_input_boundary(true).await {
                        return;
                    }
                }
                FinishReason::Length => {
                    self.finish_error("model response reached length limit".to_string());
                    return;
                }
                FinishReason::ContentFilter => {
                    self.finish_error("model response was blocked by content filter".to_string());
                    return;
                }
                FinishReason::Other(reason) => {
                    self.finish_error(format!("model stopped: {reason}"));
                    return;
                }
            }
        }
    }

    /// Waiting because `user_question_readiness` reported blocking questions.
    async fn wait_for_input(&mut self) -> bool {
        self.wait_for_input_boundary_as(false, InputWait::BlockingQuestions)
            .await
    }

    async fn wait_for_input_boundary(&mut self, completed_turn: bool) -> bool {
        self.wait_for_input_boundary_as(completed_turn, InputWait::Turn)
            .await
    }

    async fn wait_for_input_boundary_as(&mut self, completed_turn: bool, wait: InputWait) -> bool {
        let resumed = self
            .wait_for_input_boundary_inner(completed_turn, wait)
            .await;
        if resumed && let Err(error) = self.resume_scratch() {
            self.finish_error(format!("scratch resume failed: {error}"));
            return false;
        }
        resumed
    }
    async fn wait_for_input_boundary_inner(
        &mut self,
        completed_turn: bool,
        wait: InputWait,
    ) -> bool {
        self.release_initial_provider_reservation();
        if let Some(kind) = self.interrupted() {
            self.finish_interrupted(kind);
            return false;
        }
        // A previous cut may have drained newer channel input into local
        // pending storage. There need not be another channel event to wake us.
        if self.has_pending_user_messages() && self.flush_user_messages() {
            return true;
        }
        // Resume can arrive after the final goal boundary but before Waiting.
        // Keep the scheduling bit when the post-boundary inbox drain sees it.
        if self.goal_wake_pending {
            self.goal_wake_pending = false;
            if self.user_question_completion_check().is_ok() && self.thread_goal_boundary().await {
                return true;
            }
        }
        self.activity(event_bus::RunActivity::User);
        let Some(runtime) = self.runtime() else {
            return false;
        };
        let mut answers = runtime.shared.question_version.subscribe();
        let mut deliveries = runtime.shared.lanes.delivery.version.subscribe();
        match self.flush_lane_deliveries() {
            Ok(true) => return true,
            Ok(false) => {}
            Err(error) => {
                self.finish_error(error);
                return false;
            }
        }
        match self.flush_user_answers() {
            Ok(true) => return true,
            Ok(false) => {}
            Err(error) => {
                self.finish_error(error);
                return false;
            }
        }
        // A turn that ends without a blocking question pending ends this root's
        // work period: unfinished items are marked before Waiting and
        // TurnCompleted are published. The new state reaches the model only with
        // its next request, after the next input.
        if completed_turn {
            self.reconcile_finished_turn();
        }
        let turn_end = self.persist_turn_boundary();
        let completed_turn = (completed_turn
            && !runtime.has_unanswered_questions(self.task.run_id))
        .then(|| crate::runtime::output::CompletedTurn {
            output: self.final_assistant_text(),
            observed: matches!(wait, InputWait::RestoredTurn { observed: true }),
        });
        let scratch_idle = completed_turn.is_some();
        let cause = match (wait, completed_turn.is_some()) {
            (InputWait::BlockingQuestions, _) => WaitingCause::BlockingQuestions,
            (_, true) => WaitingCause::TurnCompleted,
            (_, false) => WaitingCause::InputBoundary,
        };
        let turn_completed_wait = cause == WaitingCause::TurnCompleted;
        if self
            .transition_with_turn(AgentRunPhase::Waiting, None, Some(cause), completed_turn)
            .is_err()
        {
            return false;
        }
        if scratch_idle {
            self.release_scratch_usage();
        }
        if let Some(context_len) = turn_end {
            self.shared
                .bus
                .emit(Event::new(event_bus::LifecycleEvent::TurnCompleted {
                    run_id: self.task.run_id.to_string(),
                    context_len,
                }));
        }
        let mut quiesce = runtime.shared.quiesce.subscribe();
        // Only a completed turn has a prompt cache worth keeping warm.
        let mut idle = if turn_completed_wait {
            let idle = self.begin_idle_wait();
            runtime.shared.idle_compaction.note_decision();
            idle
        } else {
            None
        };
        let mut learning_idle = if turn_completed_wait {
            self.begin_learning_idle()
        } else {
            None
        };
        loop {
            if !self
                .quiesce_safe_point(crate::checkpoint::CheckpointBoundary::BeforeModelRequest)
                .await
            {
                return false;
            }
            use wake_adoption::InputWake;
            match self
                .next_input_wake_with_idle(
                    &mut quiesce,
                    &mut deliveries,
                    &mut answers,
                    &mut idle,
                    &mut learning_idle,
                )
                .await
            {
                InputWake::Idle(event) => {
                    if let Some(wait) = idle.as_mut() {
                        match event {
                            idle_compaction::IdleEvent::Due => {
                                self.idle_due(wait, &quiesce, &deliveries, &answers).await;
                                runtime.shared.idle_compaction.note_decision();
                            }
                            idle_compaction::IdleEvent::Settings => {
                                self.idle_evaluate(wait);
                                runtime.shared.idle_compaction.note_decision();
                            }
                            idle_compaction::IdleEvent::Archive => {
                                self.idle_archive_changed(wait);
                                runtime.shared.idle_compaction.note_decision();
                            }
                        }
                    }
                    continue;
                }
                InputWake::Learning(event) => {
                    if let Some(learning) = learning_idle.as_mut() {
                        match event {
                            idle_learning::LearningIdleEvent::Due => {
                                self.learning_idle_due(learning, &quiesce, &deliveries, &answers);
                            }
                            idle_learning::LearningIdleEvent::Descendants => {
                                self.learning_idle_changed(learning);
                            }
                        }
                    }
                    continue;
                }
                InputWake::Quiesce => {
                    continue;
                }
                InputWake::Cancel(changed) => {
                    if changed.is_ok()
                        && let Some(kind) = self.interrupted()
                    {
                        self.finish_interrupted(kind);
                    }
                    return false;
                }
                InputWake::Deliveries(changed) => {
                    if changed.is_err() {
                        return false;
                    }
                    match self.flush_lane_deliveries() {
                        Ok(true) => return self.transition(AgentRunPhase::Running, None).is_ok(),
                        Ok(false) => {}
                        Err(error) => {
                            self.finish_error(error);
                            return false;
                        }
                    }
                }
                InputWake::Answers(changed) => {
                    if changed.is_err() {
                        return false;
                    }
                    match self.flush_user_answers() {
                        Ok(true) => return self.transition(AgentRunPhase::Running, None).is_ok(),
                        Ok(false) => {}
                        Err(error) => {
                            self.finish_error(error);
                            return false;
                        }
                    }
                }
                InputWake::Inbox(message) => {
                    let Some(message) = message else {
                        self.finish_error("interactive inbox closed".to_string());
                        return false;
                    };
                    if !message.1 && message.0 == crate::thread_goals::CHECKS_WAKE {
                        if self.user_question_completion_check().is_ok()
                            && self.thread_goal_boundary().await
                        {
                            return self.transition(AgentRunPhase::Running, None).is_ok();
                        }
                        continue;
                    }
                    if !self.take_user_input(message) {
                        continue;
                    }
                    self.publish_message_count();
                    self.resumed = true;
                    return self.transition(AgentRunPhase::Running, None).is_ok();
                }
                InputWake::Mailbox(changed) => {
                    if changed.is_err() {
                        continue;
                    }
                    if self.task.mailbox.is_empty() {
                        continue;
                    }
                    let messages = self.task.mailbox.drain_queued_where(|_| true);
                    if messages.is_empty() {
                        continue;
                    }
                    self.inject_messages(messages);
                    self.resumed = true;
                    return self.transition(AgentRunPhase::Running, None).is_ok();
                }
            }
        }
    }

    pub(crate) fn transition(
        &mut self,
        phase: AgentRunPhase,
        reason: Option<String>,
    ) -> Result<(), ()> {
        self.transition_with_turn(phase, reason, None, None)
    }

    /// The only way into `Waiting`: a typed cause is required, and the string
    /// reason stays `None` so failure/terminal reasons keep their meaning.
    pub(crate) fn enter_waiting(&mut self, cause: WaitingCause) -> Result<(), ()> {
        self.transition_with_turn(AgentRunPhase::Waiting, None, Some(cause), None)
    }

    fn transition_with_turn(
        &mut self,
        phase: AgentRunPhase,
        reason: Option<String>,
        waiting: Option<WaitingCause>,
        completed_turn: Option<crate::runtime::output::CompletedTurn>,
    ) -> Result<(), ()> {
        let previous = self.run_state;
        let event = match waiting {
            Some(cause) => self.run_state.transition_waiting(self.task.run_id, cause),
            None => self
                .run_state
                .transition(self.task.run_id, phase, reason.clone()),
        }
        .map_err(|_| ())?;
        // Waiting 位相の時間は max_elapsed に計上しない (ユーザ回答待ちなど)。
        // 遷移失敗時は位相が変わっていないため時計も触らない。
        if phase == AgentRunPhase::Waiting {
            self.budget.pause();
        } else if previous.phase() == AgentRunPhase::Waiting {
            self.budget.resume();
        }
        if matches!(
            phase,
            AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
        ) {
            self.activity(event_bus::RunActivity::Idle);
            self.shared
                .executor
                .cancel_shell_jobs(&self.task.run_id.to_string());
            self.shared.executor.end_run(&self.task.run_id.to_string());
            if let Some(runtime) = self.runtime() {
                runtime.close_artifact_page(&self.task.run_id.to_string());
            }
            self.channels.inbox_rx.close();
            self.foreground_completions.clear();
            if let Some(runtime) = self.runtime() {
                runtime.close_notification_mailbox(self.task.run_id, &self.task.mailbox);
            } else {
                self.task.mailbox.close();
            }
            // Public terminal state permits same-ID restoration. Publish only after
            // process teardown, final persistence, and workspace cleanup finish.
            self.pending_terminal = Some((previous, event));
        } else {
            self.publish_durable_task(phase, reason);
            let adopted = phase == AgentRunPhase::Running || completed_turn.is_some();
            #[cfg(any(test, feature = "idle-test-support"))]
            if adopted && self.wake_adoption.is_some() {
                self.channels.user_inbox.hold_wake_adoption_gate();
            }
            if let Some(runtime) = self.runtime() {
                #[cfg(test)]
                if completed_turn.is_some()
                    && let Ok(execution) = runtime.execution_snapshot(self.task.run_id)
                {
                    runtime.execution_hook(
                        crate::runtime::HookPoint::CompletedTurnBeforePublish,
                        &execution,
                    );
                }
                runtime.publish_live_phase(
                    self.task.run_id,
                    event,
                    completed_turn,
                    &self.channels.phase_tx,
                    || {
                        if adopted {
                            self.input_adoptions.clear();
                            self.wake_adoption = None;
                        }
                    },
                );
                #[cfg(test)]
                if phase == AgentRunPhase::Waiting
                    && adopted
                    && let Ok(execution) = runtime.execution_snapshot(self.task.run_id)
                {
                    runtime.execution_hook(
                        crate::runtime::HookPoint::CompletedTurnPublished,
                        &execution,
                    );
                }
            } else {
                self.channels.phase_tx.send_replace(phase);
                self.shared.bus.emit(Event::new(event));
            }
            // Release only after the public phase/boundary replaces old Waiting.
            // Failure/cancellation also releases on LoopState drop.
            if adopted {
                self.input_adoptions.clear();
                self.wake_adoption = None;
            }
        }
        Ok(())
    }

    /// Persist the finished turn before it becomes a fork boundary. Only an
    /// assistant reply without tool calls ends a turn; a failed write publishes none.
    fn persist_turn_boundary(&self) -> Option<u64> {
        let last = self.context.messages.last()?;
        if last.role != providers::Role::Assistant
            || last
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
        {
            return None;
        }
        if let Err(error) = crate::restore::persist_checkpoint(self) {
            tracing::warn!(run_id = %self.task.run_id, %error, "turn checkpoint failed");
            self.snapshot_diagnostic(&error);
            return None;
        }
        u64::try_from(crate::restore::conversation_len(&self.context.messages)).ok()
    }

    /// `write_error` receives the error of a failed write that is only diagnosed here, for a
    /// caller that ends the run because nothing was saved.
    fn save_checkpoint(
        &self,
        write_error: &mut Option<EndCause>,
    ) -> Result<crate::checkpoint::SnapshotReference, crate::restore::SnapshotError> {
        let snapshot = self.save_checkpoint_reference(write_error)?;
        // A store-backed run must record unknown shell effects before another
        // round can proceed, including failed or skipped writes. A standalone
        // runtime without a run store has no durable checkpoint obligation.
        // In particular, attaching a store later must enable this check then.
        let persistence_required = self
            .runtime()
            .is_some_and(|runtime| runtime.shared.run_store.get().is_some());
        if persistence_required
            && self
                .shared
                .executor
                .has_unobserved_shell_jobs(&self.task.run_id.to_string())
            && !matches!(
                snapshot,
                crate::checkpoint::SnapshotReference::RunContext { .. }
            )
        {
            return Err(crate::restore::SnapshotError::UnrecordedShellEffects);
        }
        Ok(snapshot)
    }

    fn save_checkpoint_reference(
        &self,
        write_error: &mut Option<EndCause>,
    ) -> Result<crate::checkpoint::SnapshotReference, crate::restore::SnapshotError> {
        match crate::restore::persist_checkpoint(self) {
            Ok(snapshot) => {
                if matches!(
                    snapshot,
                    crate::checkpoint::SnapshotReference::RunContext { .. }
                ) {
                    self.snapshot_saved_diagnostic();
                }
                Ok(snapshot)
            }
            Err(error @ crate::restore::SnapshotError::AssistantReference(_)) => Err(error),
            Err(error) => {
                tracing::warn!(run_id = %self.task.run_id, %error, "context checkpoint failed");
                self.snapshot_diagnostic(&error);
                *write_error = Some(EndCause::from_snapshot(
                    &error,
                    self.intent_activity_failed.get(),
                ));
                Ok(crate::checkpoint::SnapshotReference::none(
                    crate::checkpoint::SnapshotNoneReason::WriteFailed,
                ))
            }
        }
    }

    fn snapshot_saved_diagnostic(&self) {
        if self
            .runtime()
            .is_some_and(|r| r.shared.run_store.get().is_some())
        {
            self.shared.bus.emit(Event::new(event_bus::DiagnosticEvent {
                source: "run_context".into(),
                severity: event_bus::DiagnosticSeverity::Info,
                code: diagnostic_codes::CONTEXT_CHECKPOINT_SAVED.into(),
                detail: "Valid conversation checkpoint saved".into(),
                run_id: Some(self.task.run_id.to_string()),
                thread_id: None,
                call_id: None,
            }));
        }
    }

    fn snapshot_diagnostic(&self, error: &impl std::fmt::Display) {
        self.shared.bus.emit(Event::new(event_bus::DiagnosticEvent {
            source: "run_context".into(),
            severity: event_bus::DiagnosticSeverity::Warning,
            code: diagnostic_codes::CONTEXT_SNAPSHOT_FAILED.into(),
            detail: format!("Could not save the conversation checkpoint: {error}"),
            run_id: Some(self.task.run_id.to_string()),
            thread_id: None,
            call_id: None,
        }));
    }

    /// Runtime state appended after a complete tool round, right before the next
    /// provider input, so the already-sent prefix is never edited.
    fn append_boundary_context(&mut self) {
        let raw_start = self.context.messages.len();
        self.append_plan_notice();
        self.append_scratch_context();
        self.append_allowed_directories_context();
        self.context
            .provenance
            .generated_since(&self.context.messages, raw_start);
    }

    pub(crate) fn publish_message_count(&self) {
        self.channels
            .message_count_tx
            .send_replace(self.context.messages.len());
    }

    pub(crate) fn push_final_result(&mut self, result: &str) {
        self.context.push_assistant(providers::Message {
            role: providers::Role::Assistant,
            content: vec![ContentBlock::Text {
                text: result.to_string(),
            }],
        });
        self.publish_message_count();
        self.shared
            .bus
            .emit(Event::new(MessageEvent::FinalResultPublished {
                run_id: self.task.run_id.to_string(),
                text: result.to_string(),
            }));
    }

    pub(crate) fn interrupted(&self) -> Option<InterruptKind> {
        self.channels.cancel_rx.borrow().kind()
    }

    fn cancelled(&self) -> bool {
        self.interrupted() == Some(InterruptKind::Cancel)
    }

    pub(crate) fn finish_interrupted(&mut self, kind: InterruptKind) {
        match kind {
            InterruptKind::Cancel => self.finish_cancelled(),
            InterruptKind::Stop => self.finish_stopped(),
        }
    }

    /// False keeps the loop alive for answers accepted before input closure.
    pub(crate) fn finish_success(&mut self) -> bool {
        let runtime = self.runtime();
        let _completion = runtime
            .as_ref()
            .and_then(|runtime| runtime.shared.run_store.get())
            .map(|store| {
                store
                    .restore_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
        match self.user_question_readiness() {
            Ok(questions::UserQuestionReadiness::Ready) => {}
            Ok(
                questions::UserQuestionReadiness::AnswersAvailable
                | questions::UserQuestionReadiness::Waiting,
            ) => return false,
            Err(error) => {
                self.finish_error(error);
                return true;
            }
        }
        // 位相遷移より先に公開する。wait() は Done 位相で return するため、
        // run_result() を wait 後に読む利用者に最終テキストが確定済みであることを
        // 保証するためである。
        if let Some(text) = self.final_assistant_text() {
            self.channels.result_tx.send_replace(Some(text));
        }
        let _ = self.transition(AgentRunPhase::Done, None);
        true
    }

    /// エスカレーションで run を終端させる。
    ///
    /// [`LoopState::finish_success`] と異なり最終テキストを `result_tx` へ公開しない。
    /// 昇格 run の成果物は自然文の final result ではなく [`EscalationMemo`] であり、
    /// 公開すべき final text を持たないためである。メモは `pending_escalation` に
    /// 退避され、引き継ぎ側 (handoff タスク) が [`LoopState::take_pending_escalation`]
    /// で回収する。
    pub(crate) fn finish_escalated(&mut self, memo: EscalationMemo) {
        self.pending_escalation = Some(memo);
        let _ = self.transition(AgentRunPhase::Done, Some("escalated".to_string()));
    }

    /// 記録済みのエスカレーションメモを取り出す (取り出し後は `None`)。
    pub(crate) fn take_pending_escalation(&mut self) -> Option<EscalationMemo> {
        self.pending_escalation.take()
    }

    /// 最終 assistant メッセージの Text ブロックを連結して返す。
    ///
    /// Text を持つ assistant メッセージが履歴になければ `None` (自然 Stop の
    /// model 応答と finish meta-op の push_final_result の両方が Text を持つため、
    /// 通常は `Some`)。Text 以外のブロック (ToolUse / Reasoning / ToolResult) は
    /// 対象外とする。
    fn final_assistant_text(&self) -> Option<String> {
        final_assistant_text(&self.context.messages)
    }

    fn note_switch_failure(&mut self, failure: Option<String>) {
        if failure.is_some() {
            self.last_switch_failure = failure;
        }
    }

    /// The end reason once model switches reached [`MAX_MODEL_SWITCHES`] without a response.
    fn model_switch_limit_reason(&self) -> String {
        let mut reason =
            format!("モデルの切り替えが {MAX_MODEL_SWITCHES} 回続いて、応答を得られませんでした");
        if let Some(failure) = &self.last_switch_failure {
            reason.push_str(&format!("。最後の provider 失敗: {failure}"));
        }
        reason
    }

    pub(crate) fn finish_error(&mut self, reason: String) {
        let _ = self.transition(AgentRunPhase::Error, Some(reason));
    }

    /// [`Self::finish_error`] for a failed durable write: both the end reason and the lane
    /// report carry the storage error.
    pub(crate) fn finish_persistence_error(&mut self, context: &str, cause: EndCause) {
        self.finish_error(format!("{context}: {}", cause.text));
        self.persistence_failure.get_or_insert(cause);
    }

    /// The cause a snapshot of `terminal_phase` records: this run's own failure at an Error
    /// end, the earlier one while it goes on, and none once it ends in any other way.
    pub(crate) fn end_cause_for(&self, terminal_phase: &str) -> Option<EndCause> {
        match terminal_phase {
            "Error" => self.persistence_failure.as_ref().map(EndCause::for_record),
            "Checkpoint" => self.previous_end_cause.clone(),
            _ => None,
        }
    }

    /// Ends a run that cannot go on without a save: with [`Self::finish_persistence_error`]
    /// when a write failed, and with `reason` alone when none was made.
    fn finish_unsaved(&mut self, reason: &str, write_error: Option<EndCause>) {
        match write_error {
            Some(cause) => self.finish_persistence_error(reason, cause),
            None => self.finish_error(reason.to_owned()),
        }
    }

    /// Draws the batch that completed after an SDK checkpoint (A6) before the request that
    /// starts from it is built; the run ends with the reason when it cannot be drawn. A drawing
    /// is saved with the request's own checkpoint.
    fn draw_after_batch(&mut self) -> bool {
        match compaction::sdk_after_batch::draw_after_batch(self) {
            Ok(drawn) => {
                self.boundary_pending |= drawn;
                true
            }
            Err(error) => {
                self.finish_error(error.to_string());
                false
            }
        }
    }

    /// Arms the release round's one request: the provider evaluates this fence once, just before
    /// it writes the release. Stop, Cancel and a clean retirement are both monotonic, so a fence
    /// that reads the cancel value and then the retirement flag cannot let a later retirement
    /// through that an earlier read would have refused. The lock is held only to read the value.
    fn arm_sdk_release(&mut self, model: &dyn AgentModel) -> bool {
        let cancel = self.channels.cancel_rx.clone();
        let runtime = self.shared.runtime.clone();
        let fence = providers::sdk_boundary::ReleaseFence::new(move || {
            let stopped = cancel.borrow().kind().is_some();
            if stopped {
                return false;
            }
            crate::AgentRuntime::from_weak(&runtime)
                .is_some_and(|runtime| !runtime.clean_retiring())
        });
        if model.arm_sdk_release(&self.task.run_id.to_string(), fence) {
            true
        } else {
            self.finish_error(crate::sdk_rejection::NOT_HELD.to_owned());
            false
        }
    }

    /// Do not commit a normal checkpoint after an accepted Stop/Cancel.
    /// Terminal finalization persists the interrupted history independently.
    fn checkpoint_uninterrupted(&mut self) -> bool {
        if let Some(kind) = self.interrupted() {
            self.finish_interrupted(kind);
            false
        } else {
            true
        }
    }

    /// Recheck the in-process incarnation and Stop/tombstone fence after waits.
    /// No serialized recipe or reused RunId can stand in for the live execution.
    pub(super) async fn validate_execution_mutation(&self) -> Result<(), crate::RuntimeError> {
        let runtime = self
            .runtime()
            .ok_or_else(|| crate::RuntimeError::RunTerminated {
                run_id: self.task.run_id.to_string(),
            })?;
        runtime.validate_run_mutation(self.task.run_id)?;
        let execution = runtime.execution_snapshot(self.task.run_id)?;
        if execution.publication().incarnation() != self.task.publication.incarnation() {
            return Err(crate::RuntimeError::RunTerminated {
                run_id: self.task.run_id.to_string(),
            });
        }
        Ok(())
    }

    fn finish_stopped(&mut self) {
        let _ = self.transition(AgentRunPhase::Stopped, Some("stopped".into()));
    }

    fn finish_cancelled(&mut self) {
        self.finish_error(event_bus::CANCELLED_REASON.to_owned());
    }
}

/// Keep the original bytes of the last assistant message, not an earlier turn.
pub(crate) fn final_assistant_text(messages: &[providers::Message]) -> Option<String> {
    let message = messages
        .iter()
        .rev()
        .find(|message| message.role == providers::Role::Assistant)?;
    let text = message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod workspace_tests {
    use super::{shared_active_root, update_workspace_system_message};
    use crate::{
        AgentContext, CompactionCheckpoint, ProjectTrust, Role, RulesSettings, RulesSource, RunId,
    };
    use providers::{ContentBlock, Message, Role as MessageRole};
    use std::path::{Path, PathBuf};

    fn text_message(role: MessageRole, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    #[test]
    fn workspace_system_message_appends_without_changing_existing_history() {
        let mut context = AgentContext::new(RunId::new(1), Role::Worker);
        context.push_user("work");
        context.push_assistant(text_message(MessageRole::Assistant, "answer"));
        let before = context.messages.clone();

        update_workspace_system_message(&mut context, Path::new("/workspace"));

        assert_eq!(context.messages.len(), before.len() + 1);
        assert_eq!(&context.messages[..before.len()], before.as_slice());
        assert_eq!(
            context.messages.last().unwrap(),
            &text_message(
                MessageRole::System,
                "Current workspace (evorch): /workspace."
            ),
        );
        let after = context.clone();
        update_workspace_system_message(&mut context, Path::new("/workspace"));
        assert_eq!(context, after);
    }

    #[test]
    fn workspace_system_message_appends_to_empty_context() {
        let mut context = AgentContext::new(RunId::new(1), Role::Worker);

        update_workspace_system_message(&mut context, Path::new("/workspace"));

        assert_eq!(
            context.messages,
            vec![text_message(
                MessageRole::System,
                "Current workspace (evorch): /workspace."
            )],
        );
    }

    #[test]
    fn workspace_system_message_appends_block_to_existing_system() {
        let mut context = AgentContext::new(RunId::new(1), Role::Worker);
        context.push_system("stable instructions");
        context.messages[0].content.push(ContentBlock::Text {
            text: "Mention Current workspace (evorch): without replacing this block".to_string(),
        });
        context.push_user("work");
        let mut expected = context.clone();
        expected.messages[0].content.push(ContentBlock::Text {
            text: "Current workspace (evorch): /workspace.".to_string(),
        });

        update_workspace_system_message(&mut context, Path::new("/workspace"));
        assert_eq!(context, expected);
        update_workspace_system_message(&mut context, Path::new("/workspace"));
        assert_eq!(context, expected);
    }

    #[test]
    fn workspace_system_message_updates_only_matching_block_in_place() {
        let mut context = AgentContext::new(RunId::new(1), Role::Worker);
        context.push_user("work");
        context.push_system("stable instructions");
        context.messages[1].content.extend([
            ContentBlock::Text {
                text: "Current workspace (evorch): /old.".to_string(),
            },
            ContentBlock::Text {
                text: "keep trailing instructions".to_string(),
            },
        ]);
        context.push_system("another system message");
        let mut expected = context.clone();
        expected.messages[1].content[1] = ContentBlock::Text {
            text: "Current workspace (evorch): /new.".to_string(),
        };

        update_workspace_system_message(&mut context, Path::new("/new"));

        assert_eq!(context, expected);
    }

    #[test]
    fn workspace_refresh_on_restore_keeps_the_allowed_directories_section() {
        // Given: a restored system message whose composed text ends with the allowed directories
        let allowed = crate::allowed_directories::section_text(&[
            crate::allowed_directories::ToldDirectory {
                path: "/shared".into(),
                access: crate::allowed_directories::DirectoryAccess::ReadOnly,
                delegated_access: None,
            },
        ])
        .unwrap();
        let mut context = AgentContext::new(RunId::new(1), Role::Worker);
        context.push_system(&format!("stable instructions\n\n{allowed}"));
        context.messages[0].content.push(ContentBlock::Text {
            text: "Current workspace (evorch): /old.".to_string(),
        });
        context.push_system(&allowed);
        let mut expected = context.clone();
        expected.messages[0].content[1] = ContentBlock::Text {
            text: "Current workspace (evorch): /new.".to_string(),
        };

        // When: restore refreshes the workspace note
        update_workspace_system_message(&mut context, Path::new("/new"));

        // Then: only the workspace block changed
        assert_eq!(context, expected);
    }

    #[test]
    fn workspace_system_message_preserves_restored_checkpoints_and_visible_prefix() {
        let mut context = AgentContext::new(RunId::new(1), Role::Worker);
        context.push_user("old");
        context.push_assistant(text_message(MessageRole::Assistant, "answer"));
        context.push_user("recent");
        context.apply_checkpoint(CompactionCheckpoint {
            id: "checkpoint".to_string(),
            summary: text_message(MessageRole::User, "summary"),
            range: (0, 2),
            protects_history: false,
            sdk_projection: None,
        });
        let mut expected = context.clone();
        let mut expected_visible = context.visible_messages();
        let workspace = text_message(
            MessageRole::System,
            "Current workspace (evorch): /workspace.",
        );
        expected.messages.push(workspace.clone());
        expected_visible.push(workspace);

        update_workspace_system_message(&mut context, Path::new("/workspace"));

        assert_eq!(context, expected);
        assert_eq!(context.visible_messages(), expected_visible);
    }

    #[test]
    fn shared_active_root_prefers_mounted_sandbox_root_over_rules_root() {
        let rules_root = PathBuf::from("/rules-project");
        let sandbox_root = PathBuf::from("/sandbox-project");
        let rules = RulesSource::new(
            ProjectTrust::Approved,
            RulesSettings::from(&config::RulesConfig::default()),
            None,
            Some(rules_root.clone()),
            None,
        );
        assert_eq!(
            shared_active_root(Some(&rules), Some(sandbox_root.clone())),
            Some(sandbox_root),
        );
        assert_eq!(shared_active_root(Some(&rules), None), Some(rules_root));
    }

    #[test]
    fn shared_active_root_falls_back_to_sandbox_or_none() {
        let sandbox_root = PathBuf::from("/sandbox-project");
        let rules = RulesSource::new(
            ProjectTrust::Approved,
            RulesSettings::from(&config::RulesConfig::default()),
            None,
            None,
            None,
        );
        for source in [None, Some(&rules)] {
            assert_eq!(
                shared_active_root(source, Some(sandbox_root.clone())),
                Some(sandbox_root.clone()),
            );
            assert_eq!(shared_active_root(source, None), None);
        }
    }
}

#[cfg(test)]
mod browser_observation_tests;
