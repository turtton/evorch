//! The command services: what a thread-targeting request does to the runtime.
//!
//! [`CommandService`] holds the host-side state that the commands share (which
//! root run a thread is bound to and which stops this host issued) and executes [`HostCommand`]s against the runtime. It is
//! the one implementation behind every ingress: the desktop GUI adapter and
//! the protocol handler both reach it through [`crate::CommandHost`], which authorises
//! and deduplicates before [`CommandService`] runs anything.
//!
//! Nothing here reaches a GUI or client crate, and nothing here puts client
//! provenance into a model prompt (the prompt cache contract): provenance is
//! kept beside the command in [`crate::receipts`], not inside the run config.

mod chat;
mod compaction;
mod goal;
mod invocation;
pub(crate) use invocation::InvocationRun;
mod lanes;
mod question;
mod recovery;
pub use recovery::{RootRecoveryActivity, RootRecoveryGuard};
mod root;
mod stop;
mod types;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use event_bus::{Event, EventBus};
use runtime::{AgentRuntime, Role, RunConfig, RunId};

use chat::SubmitOrigin;

use crate::lane::{BindingTable, ThreadBinding, memory_boundary};

pub use goal::render_entry_prompt;
pub use types::{
    ChatInput, ComposerRole, ContinueInput, GoalInput, GroupAnswerInput, HostCommand, HostEvent,
    NoticeOutcome, PacketReference, ReferenceKind, RejectKind, StopExpectation,
};

/// The sidebar's fallback for a wire send that may have to start a root.
/// This is not part of the submitted input or its deduplication fingerprint.
pub(crate) struct ReservedFork {
    pub seed: runtime::ChatForkSeed,
    pub role: Option<ComposerRole>,
}

impl ReservedFork {
    fn role_differs(&self, role: ComposerRole) -> bool {
        self.role.is_some_and(|saved| saved != role)
    }
}

/// Per-thread state shared by the commands.
///
/// The fields are public so the in-process adapter and its tests can seed and
/// inspect bindings the way the desktop sidebar restores them; the commands are
/// the only code that changes them while a host runs.
#[derive(Default)]
pub struct ThreadBindings {
    pub chat_runs: BTreeMap<String, RunId>,
    pub goal_runs: BTreeMap<String, RunId>,
    pub running_children: BTreeMap<String, usize>,
    /// A second press must escalate before the async root phase changes.
    pub stop_marked: BTreeSet<String>,
    /// Retain resume eligibility even after stage two clears `stop_marked`.
    pub stopped_by_us: BTreeSet<String>,
    pub goal_projects: BTreeMap<String, String>,
    /// Project each thread last submitted from, for host follow-ups that carry none.
    pub thread_roots: BTreeMap<String, PathBuf>,
}

impl ThreadBindings {
    /// The root run commands for `thread` act on: the chat root, else the goal root.
    pub fn root_of(&self, thread: &str) -> Option<RunId> {
        self.chat_runs
            .get(thread)
            .or_else(|| self.goal_runs.get(thread))
            .copied()
    }

    fn rebind_conversation_root(&mut self, thread: &str, run: RunId) {
        self.chat_runs
            .retain(|owner, root| owner == thread || *root != run);
        self.goal_runs
            .retain(|owner, root| owner == thread || *root != run);
    }
}

/// Executes [`HostCommand`]s against one runtime.
pub struct CommandService {
    restart_gate: crate::bootstrap::restart::HostRestartGate,
    restart_stop: crate::invocations::StopSlot,
    invocations: Arc<crate::invocations::InvocationRegistry>,
    event_bus: Option<Arc<EventBus>>,
    memory_config: Option<storage::StorageConfig>,
    reminder_writer: Option<storage::StorageHandle>,
    sidebar_path: Option<PathBuf>,
    host_zone: Option<crate::lane_delivery::HostZoneSource>,
    recovering_roots: recovery::PendingRoots,
    runtime: AgentRuntime,
    shell_cwd: Option<PathBuf>,
    handle: tokio::runtime::Handle,
    pub bindings: ThreadBindings,
    /// Set while serving a runtime-requested resume, which is not user input.
    automatic_resume: bool,
    compaction_jobs: BTreeMap<String, compaction::CompactionJob>,
    background_work: Arc<tokio::sync::Notify>,
    /// What the lane delivery host reads; republished after every change of the bindings.
    lane_bindings: BindingTable,
    /// The project of a message that may begin a conversation, until its root is created.
    title_root: Option<PathBuf>,
    /// The model applied to that project when the root was created.
    title_model: Option<Arc<dyn runtime::AgentModel>>,
    /// Stands in for a host intake that no build configures yet.
    #[cfg(any(test, feature = "test-support"))]
    intake_override: Option<IntakeConfigSource>,
}

/// The intake configuration a test's host holds for a thread.
#[cfg(any(test, feature = "test-support"))]
pub type IntakeConfigSource =
    Arc<dyn Fn(&str) -> Option<(runtime::IntakeKind, RunConfig)> + Send + Sync>;

impl CommandService {
    /// A service over `runtime`, spawning its async work on `handle`.
    pub fn new(runtime: AgentRuntime, handle: tokio::runtime::Handle) -> Self {
        let restart_gate = crate::bootstrap::restart::HostRestartGate::default();
        let restart_stop = crate::invocations::StopSlot::default();
        let invocations = crate::invocations::InvocationRegistry::new(
            runtime.clone(),
            handle.clone(),
            restart_gate.clone(),
        );
        Self {
            restart_gate,
            restart_stop,
            invocations,
            event_bus: None,
            memory_config: None,
            reminder_writer: None,
            sidebar_path: None,
            host_zone: None,
            runtime,
            recovering_roots: Default::default(),
            shell_cwd: None,
            handle,
            bindings: ThreadBindings::default(),
            automatic_resume: false,
            compaction_jobs: BTreeMap::new(),
            background_work: Arc::new(tokio::sync::Notify::new()),
            lane_bindings: BindingTable::default(),
            title_root: None,
            title_model: None,
            #[cfg(any(test, feature = "test-support"))]
            intake_override: None,
        }
    }

    /// Answer for the intakes of a host before the host's own bindings do.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_intake_config_for_test(&mut self, source: IntakeConfigSource) {
        self.intake_override = Some(source);
    }

    /// Bind delivery to this exact runtime and its authoritative host bindings.
    /// The owner joins the returned worker after closing the runtime producer gate.
    pub fn bind_lane_delivery(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.publish_lane_bindings();
        let host = Arc::new(self.lane_delivery_host());
        let _guard = self.handle.enter();
        self.runtime.bind_lane_delivery_host(host)
    }

    pub(crate) fn lane_delivery_host(&self) -> crate::lane_delivery::HostLaneDeliveryHost {
        crate::lane_delivery::HostLaneDeliveryHost::new(
            self.runtime.downgrade(),
            self.lane_bindings(),
            self.memory_config.clone(),
            self.reminder_writer.clone(),
            self.sidebar_path.clone(),
            self.host_zone.clone(),
        )
    }

    /// Replace the operating system as the source of the host's own zone.
    #[cfg(test)]
    pub(crate) fn with_host_zone(
        mut self,
        zone: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.host_zone = Some(Arc::new(zone));
        self
    }

    // Share the single storage writer; reminder registration and archive fences
    // must use the same writer as runtime delivery.
    pub(crate) fn with_reminder_writer(mut self, writer: storage::StorageHandle) -> Self {
        self.reminder_writer = Some(writer);
        self
    }

    pub(crate) fn reminder_writer(&self) -> Option<&storage::StorageHandle> {
        self.reminder_writer.as_ref()
    }

    pub fn with_web_tools_enabled(mut self, enabled: bool) -> Self {
        self.set_web_tools_enabled(enabled);
        self
    }

    pub fn with_event_bus(mut self, event_bus: Arc<EventBus>) -> Self {
        self.set_event_bus(event_bus);
        self
    }

    pub fn with_memory_storage(mut self, config: storage::StorageConfig) -> Self {
        self.set_memory_storage(config);
        self
    }

    pub fn with_sidebar_path(mut self, path: PathBuf) -> Self {
        self.sidebar_path = Some(path);
        self
    }

    pub fn set_web_tools_enabled(&mut self, enabled: bool) {
        self.runtime.set_web_tools_enabled(enabled);
    }

    pub fn set_event_bus(&mut self, event_bus: Arc<EventBus>) {
        self.event_bus = Some(event_bus);
    }

    pub fn set_memory_storage(&mut self, config: storage::StorageConfig) {
        self.memory_config = Some(config);
    }

    pub fn restart_gate(&self) -> crate::bootstrap::restart::HostRestartGate {
        self.restart_gate.clone()
    }
    pub fn restart_stop_handler(
        &self,
    ) -> Option<Arc<dyn crate::bootstrap::restart::RestartStopHandler>> {
        self.restart_stop.get()
    }
    pub fn set_restart_stop_handler(
        &mut self,
        handler: Arc<dyn crate::bootstrap::restart::RestartStopHandler>,
    ) {
        self.restart_stop.set(handler);
    }
    /// The CLI invocations this host serves (see [`crate::invocations`]).
    pub fn invocations(&self) -> &Arc<crate::invocations::InvocationRegistry> {
        &self.invocations
    }
    pub(crate) fn stop_for_host(
        &self,
        run: RunId,
        scope: runtime::StopScope,
    ) -> Result<(), runtime::RuntimeError> {
        match self.restart_stop.get() {
            Some(handler) => handler.stop(run, scope),
            None => self.runtime.stop(run, scope),
        }
    }
    pub fn runtime(&self) -> &AgentRuntime {
        &self.runtime
    }

    pub fn handle(&self) -> &tokio::runtime::Handle {
        &self.handle
    }

    /// The bindings snapshot the lane delivery host reads.
    pub fn lane_bindings(&self) -> BindingTable {
        self.lane_bindings.clone()
    }

    pub fn memory_config(&self) -> Option<&storage::StorageConfig> {
        self.memory_config.as_ref()
    }

    /// Asks for the model applied to the project at `root` to be kept when the next
    /// chat creates its conversation root, before the acceptance is published.
    pub(crate) fn keep_model_at_acceptance(&mut self, root: PathBuf) {
        self.title_root = Some(root);
        self.title_model = None;
    }

    /// The model kept at acceptance, if the chat created a root; clears the request.
    pub(crate) fn take_model_at_acceptance(&mut self) -> Option<Arc<dyn runtime::AgentModel>> {
        self.title_root = None;
        self.title_model.take()
    }

    /// Republish the bindings the lane delivery host reads. Every change of the
    /// bindings, the project roots or the working directory ends with this.
    pub fn publish_lane_bindings(&self) {
        let threads: BTreeSet<&String> = self
            .bindings
            .chat_runs
            .keys()
            .chain(self.bindings.goal_runs.keys())
            .collect();
        self.lane_bindings.publish_roles(
            threads
                .into_iter()
                .filter_map(|thread| {
                    let root = self.bindings.root_of(thread)?;
                    Some((
                        thread.clone(),
                        ThreadBinding {
                            root,
                            project_root: self
                                .bindings
                                .thread_roots
                                .get(thread)
                                .cloned()
                                .or_else(|| self.shell_cwd.clone()),
                            goal_project: self.bindings.goal_projects.get(thread).cloned(),
                        },
                    ))
                })
                .collect(),
            &self.bindings.chat_runs,
            &self.bindings.goal_runs,
            &self.bindings.goal_projects,
        );
    }

    /// Whether a compaction job started by [`HostCommand::CompactChat`] is still
    /// tracked, so a caller knows [`Self::poll`] has a result to collect.
    pub fn has_background_work(&self) -> bool {
        !self.compaction_jobs.is_empty()
    }

    /// After ingress closes, await saved-chat compaction before flushing
    /// checkpoints and releasing storage resources.
    pub(crate) fn take_background_tasks(&mut self) -> Vec<tokio::task::JoinHandle<()>> {
        std::mem::take(&mut self.compaction_jobs)
            .into_values()
            .map(|job| job.task)
            .collect()
    }

    /// Wake an event-driven host when [`Self::poll`] can collect a completion.
    pub fn background_work_notify(&self) -> Arc<tokio::sync::Notify> {
        self.background_work.clone()
    }

    /// A background run that belongs to no thread.
    pub fn start_background_run(&self, text: String) -> RunId {
        let _guard = self.handle.enter();
        self.runtime.delegate_background(
            Role::Worker,
            text,
            RunConfig {
                interactive: false,
                keep_alive: false,
                ..RunConfig::default()
            },
        )
    }

    /// Lessons are keyed by the slug post-run learning stores them under, not the sidebar id.
    pub fn capture_memory(&self, root: Option<&Path>) -> Option<runtime::memory::MemoryBoundary> {
        memory_boundary(
            &self.runtime,
            self.memory_config.as_ref(),
            root.or(self.shell_cwd.as_deref()),
        )
    }

    fn stop_restart_requested(&self, thread: &str) -> bool {
        self.bindings.stop_marked.contains(thread) || self.bindings.stopped_by_us.contains(thread)
    }

    /// Whether a stop this host issued left a chat whose saved context is gone, so the
    /// next message may start it over instead of failing.
    pub fn can_restart_stopped(&self, thread: &str, error: &runtime::RuntimeError) -> bool {
        self.stop_restart_requested(thread)
            && matches!(
                error,
                runtime::RuntimeError::RunRestoreFailed {
                    reason: runtime::RunRestoreFailure::MissingContext
                        | runtime::RunRestoreFailure::StorageNotConfigured,
                    ..
                }
            )
    }

    /// Withdraw an accepted input before it enters the live agent context.
    pub fn withdraw_follow_up(
        &mut self,
        thread: &str,
        prompt_id: &str,
    ) -> Result<(), runtime::RuntimeError> {
        let run = self
            .bindings
            .root_of(thread)
            .ok_or(runtime::FollowUpWithdrawalError::Unknown)?;
        self.runtime.withdraw_follow_up(run, prompt_id)
    }

    /// Runtime receipt observation, not an acknowledgement of command acceptance.
    pub fn follow_up_status(&self, thread: &str) -> Option<runtime::FollowUpStatus> {
        let run = self.bindings.root_of(thread)?;
        self.runtime.follow_up_status(run).ok()
    }

    /// Live count of the root's running descendants, remembered for the stopped banner.
    pub fn running_children(&mut self, thread: &str) -> Option<usize> {
        let run = self.bindings.root_of(thread)?;
        let count = self.runtime.live_descendants(run).len();
        self.bindings.running_children.insert(thread.into(), count);
        Some(count)
    }

    pub fn observe_lifecycle(&mut self, event: &Event) {
        if matches!(event.kind, event_bus::EventKind::Lifecycle(_)) {
            // Refresh all bound roots: a stopped/completed child is no longer in
            // live_descendants, so filtering by the live set would miss it.
            let threads: BTreeSet<_> = self
                .bindings
                .chat_runs
                .keys()
                .chain(self.bindings.goal_runs.keys())
                .cloned()
                .collect();
            for thread in threads {
                self.running_children(&thread);
            }
        }
    }

    pub fn bind_thread_goal(&mut self, snapshot: &event_bus::ThreadGoalSnapshot, project: &str) {
        self.bindings
            .goal_projects
            .insert(snapshot.thread_id.clone(), project.into());
        if let Ok(id) = snapshot.root_run_id.parse::<RunId>() {
            self.bindings
                .rebind_conversation_root(&snapshot.thread_id, id);
            self.bindings
                .chat_runs
                .insert(snapshot.thread_id.clone(), id);
        }
        self.publish_lane_bindings();
    }

    /// Point a lane thread at the root run the runtime itself started, without spawning
    /// work. Stop and follow-ups then reach it like any other conversation root.
    pub fn bind_lane_root(&mut self, thread: &str, run: &str) {
        // The runtime decides what a lane root is; a name or a child never qualifies.
        if let Ok(id) = run.parse::<RunId>()
            && self.runtime.is_lane_root(thread, id)
        {
            self.bindings.rebind_conversation_root(thread, id);
            self.bindings.chat_runs.insert(thread.into(), id);
            self.publish_lane_bindings();
        }
    }

    /// Rebind a thread to a root run (escalation handoff), without spawning work.
    pub fn bind_goal_context(&mut self, thread: &str, project: &str, run: &str) {
        if let Ok(id) = run.parse::<RunId>() {
            self.bindings.rebind_conversation_root(thread, id);
            self.bindings.goal_runs.insert(thread.into(), id);
            self.bindings
                .goal_projects
                .insert(thread.into(), project.into());
            self.publish_lane_bindings();
        }
    }

    pub fn set_default_cwd(&mut self, cwd: Option<PathBuf>) -> Result<(), String> {
        // cwd 未指定時は起動済み executor を維持し、不要な sandbox 構築を避ける。
        let Some(root) = cwd else {
            self.shell_cwd = None;
            return Ok(());
        };
        if self.shell_cwd.as_ref() == Some(&root) {
            return Ok(());
        }
        self.runtime
            .set_project_root(root.clone())
            .map_err(|error| error.to_string())?;
        self.shell_cwd = Some(root);
        self.publish_lane_bindings();
        Ok(())
    }

    /// Collect the results of finished background jobs (saved-context compaction).
    pub fn poll(&mut self) -> Vec<HostEvent> {
        self.poll_compactions()
    }

    /// Run a command after host admission and submission deduplication.
    pub(crate) fn submit_authorized(&mut self, command: HostCommand) -> Vec<HostEvent> {
        self.submit_authorized_tracked(command, None, None)
    }

    /// Drive the in-process Continue adapter without exposing it to wire input.
    #[cfg(feature = "test-support")]
    pub fn submit_automatic_continue_for_test(
        &mut self,
        mut input: ContinueInput,
    ) -> Vec<HostEvent> {
        input.automatic = true;
        self.submit_authorized(HostCommand::ContinueChat(input))
    }

    pub(crate) fn submit_authorized_tracked(
        &mut self,
        command: HostCommand,
        restart: Option<crate::bootstrap::restart::HostCommandPermit>,
        reserved_fork: Option<ReservedFork>,
    ) -> Vec<HostEvent> {
        let events = self.dispatch_authorized(command, restart, reserved_fork);
        self.publish_lane_bindings();
        events
    }

    fn dispatch_authorized(
        &mut self,
        command: HostCommand,
        restart: Option<crate::bootstrap::restart::HostCommandPermit>,
        reserved_fork: Option<ReservedFork>,
    ) -> Vec<HostEvent> {
        if let Some(thread) = command.thread()
            && let Some(guard) = self.runtime.tombstone_guard()
            && let Err(deleted) = guard.check_thread(thread)
        {
            return vec![HostEvent::chat_rejected(
                thread,
                RejectKind::NotFound,
                deleted.to_string(),
            )];
        }
        if let Some(thread) = Self::compaction_excluded_thread(&command)
            && self.compaction_jobs.contains_key(thread)
        {
            let reason = "Context compaction is in progress; try again after it completes";
            if matches!(command, HostCommand::SendChat(_)) {
                return vec![HostEvent::chat_rejected(thread, RejectKind::Busy, reason)];
            }
            return vec![HostEvent::notice(thread, reason)];
        }
        match command {
            HostCommand::AnswerUserQuestionGroup {
                thread_id,
                group_id,
                answers,
            } => self.answer_user_question_group(thread_id, group_id, answers),
            HostCommand::SetWebToolsEnabled { enabled } => {
                self.runtime.set_web_tools_enabled(enabled);
                Vec::new()
            }
            HostCommand::DecideToolApproval { call_id, approved } => {
                if let Some(bus) = &self.event_bus
                    && let Err(error) = sandbox::approval::ApprovalRegistry::for_bus(bus)
                        .resolve_presented(
                            &call_id,
                            approved,
                            sandbox::approval::ApprovalProvenance::DESKTOP,
                        )
                {
                    return vec![HostEvent::rejected(RejectKind::Invalid, error.to_string())];
                }
                Vec::new()
            }
            HostCommand::CompactChat { thread_id } => self.compact_chat(thread_id, restart),
            HostCommand::ResumeLaneDeliveries { thread_id } => {
                self.resume_lane_deliveries(thread_id)
            }
            HostCommand::DeliverFollowUpsNextTurn { thread_id } => {
                self.deliver_follow_ups_next_turn(thread_id)
            }
            HostCommand::StopRun { thread_id, run_id } => self.stop_run(thread_id, run_id),
            HostCommand::StopChat {
                thread_id,
                expected_root,
                expected,
            } => self.stop_chat(thread_id, expected_root, expected),
            HostCommand::SubmitGoal(submission) => self.submit_goal(submission),
            HostCommand::SetGoalReview {
                thread_id,
                goal_id,
                enabled,
            } => {
                self.goal_control(|runtime| runtime.set_goal_review(&thread_id, &goal_id, enabled))
            }
            HostCommand::SetGoalChecksPaused {
                thread_id,
                goal_id,
                paused,
            } => self.goal_control(|runtime| {
                runtime.set_goal_checks_paused(&thread_id, &goal_id, paused)
            }),
            HostCommand::SendChat(submission) => self.submit_chat_config(
                submission,
                false,
                RunConfig::default(),
                reserved_fork,
                SubmitOrigin::Send,
            ),
            HostCommand::ContinueChat(continuation) => {
                self.automatic_resume = continuation.automatic;
                let events = self.submit_chat(
                    ChatInput {
                        submission_id: String::new(),
                        fork_seed: None,
                        project_root: continuation.project_root,
                        thread_id: continuation.thread_id,
                        composer_role: continuation.composer_role,
                        model_preference: runtime::ModelPreferenceUpdate::Keep,
                        attachments: Vec::new(),
                        // The resume_only path never submits this placeholder as input.
                        text: String::new(),
                        skills: Vec::new(),
                        thread_review: None,
                    },
                    true,
                );
                self.automatic_resume = false;
                events
            }
        }
    }

    /// The thread whose running compaction excludes this command.
    fn compaction_excluded_thread(command: &HostCommand) -> Option<&str> {
        match command {
            HostCommand::CompactChat { thread_id }
            | HostCommand::StopChat { thread_id, .. }
            | HostCommand::StopRun { thread_id, .. } => Some(thread_id),
            HostCommand::ContinueChat(chat) => Some(&chat.thread_id),
            HostCommand::SendChat(chat) => Some(&chat.thread_id),
            _ => None,
        }
    }

    fn deliver_follow_ups_next_turn(&mut self, thread_id: String) -> Vec<HostEvent> {
        let Some(run) = self.bindings.root_of(&thread_id) else {
            return vec![HostEvent::chat_rejected(
                thread_id,
                RejectKind::NotFound,
                "No conversation to deliver follow-ups to",
            )];
        };
        match self.runtime.deliver_follow_ups_next_turn(run) {
            Ok(()) => Vec::new(),
            Err(error) => vec![HostEvent::chat_rejected(
                thread_id,
                RejectKind::Failed,
                error.to_string(),
            )],
        }
    }
}
