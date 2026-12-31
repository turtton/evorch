//! Sending a message to a thread, and resuming one.

use config::agent_categories::CategoryId;
use runtime::{IntakeKind, Role, RunConfig, RunId};

use super::{
    ChatInput, CommandService, ComposerRole, HostEvent, NoticeOutcome, RejectKind, ReservedFork,
};

#[cfg(test)]
mod tests;

/// The command a chat submission came from, fixed when it is dispatched, before a thread's
/// configuration replaces the one it carried. Only an explicit send may start an intake root
/// again after the first start of one was refused.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SubmitOrigin {
    Send,
    Goal,
    Continue,
}

impl CommandService {
    /// The run the host would start or resume on `thread` as an intake, with its service.
    /// `None`: the thread is not an intake the host holds now.
    fn intake_config(&self, thread: &str) -> Option<(IntakeKind, RunConfig)> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(found) = self
            .intake_override
            .as_ref()
            .and_then(|source| source(thread))
        {
            return Some(found);
        }
        let dir = self.sidebar_path.as_deref()?.parent()?;
        crate::discord::host::intake_config(dir, thread)
            .map(|config| (IntakeKind::Discord, config))
            .or_else(|| {
                crate::github::host::intake_config(dir, thread)
                    .map(|config| (IntakeKind::Github, config))
            })
    }

    /// Reject a known first-send role mismatch before committing attachments
    /// or saving the model choice. A bare binding is not a saved chat.
    pub(crate) fn preflight_fork_role(
        &self,
        submission: &ChatInput,
        fork: &ReservedFork,
    ) -> Result<(), (RejectKind, String)> {
        if !fork.role_differs(submission.composer_role) {
            return Ok(());
        }
        let thread = &submission.thread_id;
        if self.root_recovery_pending(thread) {
            return Err((
                RejectKind::Busy,
                "restart_busy: restoring conversation; retry the same request".into(),
            ));
        }
        let unavailable =
            |error: &dyn std::fmt::Display| (RejectKind::Unavailable, error.to_string());
        let existing = if let Some(run) = self.bindings.root_of(thread) {
            use event_bus::AgentRunPhase::{Pending, Running, Waiting};
            let live = self
                .runtime
                .inspect_agent(run)
                .is_ok_and(|r| matches!(r.phase, Pending | Running | Waiting));
            let may_restart = self.stop_restart_requested(thread);
            if live && !may_restart {
                true
            } else {
                let saved = self
                    .runtime
                    .with_storage_reader(|db| db.run_context_meta(&run.to_string()))
                    .map_err(|error| unavailable(&error))?
                    .flatten()
                    .is_some();
                // With Stop already requested, a live, unsaved root can still
                // settle into the no-context restart path during preparation.
                if live && !saved {
                    return Err((
                        RejectKind::Busy,
                        "the previous branch run is stopping; retry after it settles".into(),
                    ));
                }
                saved
            }
        } else {
            self.runtime
                .latest_chat_run(thread)
                .map_err(|error| unavailable(&error))?
                .is_some()
        };
        if !existing {
            return Err((RejectKind::Invalid, FORK_ROLE_MISMATCH.into()));
        }
        Ok(())
    }

    /// Pressing the Continue button with an empty composer renews the
    /// automatic-wake budget; a runtime-requested resume only delivers the
    /// reports/questions held for the root.
    pub(super) fn resume_chat(
        &self,
        run_id: RunId,
        authority: RunConfig,
        observation: Option<runtime::ChatResumeObservation>,
    ) -> Result<Option<RunId>, runtime::RuntimeError> {
        if self.automatic_resume {
            if !self.runtime.prepare_held_wake(run_id, &authority)? {
                return Ok(None);
            }
            self.runtime.wake_chat(run_id, authority).map(Some)
        } else {
            let observation = self.explicit_continue_observation(run_id, observation);
            self.runtime
                .resume_chat_observed(run_id, authority, observation)
                .map(Some)
        }
    }

    /// The observation of a user's explicit Continue (ContinueChat): marked as the confirmation of the stop
    /// refusal the user saw (the number is the one observed with it). A wake, and a plain
    /// message, never take this path.
    pub(super) fn explicit_continue_observation(
        &self,
        run_id: RunId,
        observation: Option<runtime::ChatResumeObservation>,
    ) -> runtime::ChatResumeObservation {
        observation
            .unwrap_or_else(|| self.runtime.observe_chat_resume(run_id))
            .confirming_stop()
    }

    pub(super) fn submit_chat(
        &mut self,
        submission: ChatInput,
        resume_only: bool,
    ) -> Vec<HostEvent> {
        self.submit_chat_config(
            submission,
            resume_only,
            RunConfig::default(),
            None,
            SubmitOrigin::Continue,
        )
    }

    pub(super) fn submit_chat_config(
        &mut self,
        submission: ChatInput,
        resume_only: bool,
        mut initial: RunConfig,
        reserved_fork: Option<ReservedFork>,
        origin: SubmitOrigin,
    ) -> Vec<HostEvent> {
        if self.root_recovery_pending(&submission.thread_id) {
            return vec![HostEvent::chat_rejected(
                &submission.thread_id,
                RejectKind::Busy,
                "restart_busy: restoring conversation; retry the same request",
            )];
        }
        if self
            .runtime
            .retained_chat_root(&submission.thread_id)
            .is_some()
        {
            // Only explicit wire ingress owns the sidebar proof and the split
            // required to deliver without holding CommandHost.
            if resume_only && self.automatic_resume {
                return vec![HostEvent::ChatNotice {
                    outcome: NoticeOutcome::NotApplied,
                    thread_id: submission.thread_id,
                    text: "Automatic continuation was not applied to a retained wait".into(),
                }];
            }
            return vec![HostEvent::chat_rejected(
                &submission.thread_id,
                RejectKind::Busy,
                "retained conversation requires explicit host delivery; retry the same request",
            )];
        }
        if !resume_only {
            // Host-generated goal/answer chats have no GUI submission row; give
            // them their own ID rather than storing the empty string.
            initial.initial_prompt_id = Some(if submission.submission_id.is_empty() {
                uuid::Uuid::new_v4().to_string()
            } else {
                submission.submission_id.clone()
            });
        }

        // The runtime reads the mentioned skills with the new prompt; a resume
        // sends no prompt and attaches nothing.
        if !resume_only {
            initial.skill_mentions.clone_from(&submission.skills);
        }
        let thread_id = submission.thread_id;
        let setup = submission
            .project_root
            .as_deref()
            .is_some_and(|requested| self.runtime.setup_workspace() == Some(requested));
        if setup {
            let renewed = (|| {
                let sidebar = self
                    .sidebar_path
                    .as_deref()
                    .ok_or_else(crate::setup::unavailable)?;
                let bound = crate::setup::binding(sidebar, &thread_id)?
                    .ok_or_else(crate::setup::unavailable)?;
                let config = crate::setup::config_dir_load(
                    sidebar.parent().ok_or_else(crate::setup::unavailable)?,
                )?;
                let mut authority =
                    crate::setup::run_config(&self.runtime, sidebar, &config, &bound)?;
                if submission.composer_role != ComposerRole::Worker
                    || self.automatic_resume
                    || submission.fork_seed.is_some()
                    || !submission.skills.is_empty()
                    || submission
                        .model_preference
                        .selection()
                        .flatten()
                        .is_some_and(|p| Some(p) != authority.model_preference)
                {
                    return Err(crate::setup::denied());
                }
                if bound.submission_id == submission.submission_id {
                    authority.setup_summary = Some(crate::setup::summary(&config, &bound));
                }
                authority.initial_prompt_id = initial.initial_prompt_id.clone();
                Ok(authority)
            })();
            match renewed {
                Ok(authority) => initial = authority,
                Err(error) => {
                    if error.code == workbench_protocol::errors::ErrorCode::Conflict {
                        let _ = self.stop_chat_for_setup(thread_id.clone());
                    }
                    return vec![HostEvent::chat_rejected(
                        &thread_id,
                        RejectKind::Fenced,
                        error.message,
                    )];
                }
            }
        }
        let intake = self.intake_config(&thread_id);
        let intake_thread = intake.is_some();
        // Judged on the one resolution above, never on a second one that could answer otherwise.
        if !intake_thread
            && self
                .sidebar_path
                .as_deref()
                .and_then(std::path::Path::parent)
                .is_some_and(|dir| {
                    crate::github::designation::is_designated(dir, &self.runtime, &thread_id)
                })
        {
            return vec![HostEvent::chat_rejected(
                &thread_id,
                RejectKind::Fenced,
                crate::github::designation::REFUSAL,
            )];
        }
        if let Some((kind, mut authority)) = intake {
            // The intake is the owner's own conversation: typed input or an explicit
            // resume. Nothing else (an automatic continuation, a fork, attached skills)
            // starts or revives it, and the host, not the request, decides its shape.
            if self.automatic_resume
                || submission.fork_seed.is_some()
                || !submission.skills.is_empty()
            {
                return vec![HostEvent::chat_rejected(
                    &thread_id,
                    RejectKind::Fenced,
                    match kind {
                        IntakeKind::Discord => {
                            "The Discord intake conversation is started or resumed by the owner only"
                        }
                        IntakeKind::Github => {
                            "The GitHub intake conversation is started or resumed by the owner only"
                        }
                    },
                )];
            }
            authority.initial_prompt_id = initial.initial_prompt_id.clone();
            initial = authority;
        }
        let requested_project = initial
            .project_root
            .as_deref()
            .or(submission.project_root.as_deref())
            .or_else(|| {
                self.bindings
                    .thread_roots
                    .get(&thread_id)
                    .map(|root| root.as_path())
            });
        initial.project_root = match crate::lane::current_thread_project(
            &self.runtime,
            self.sidebar_path.as_deref(),
            &thread_id,
            requested_project,
        ) {
            Ok(root) => root,
            Err(error) => {
                return vec![HostEvent::chat_rejected(
                    &thread_id,
                    match error.code {
                        workbench_protocol::errors::ErrorCode::NotFound => RejectKind::NotFound,
                        workbench_protocol::errors::ErrorCode::PermissionDenied => {
                            RejectKind::Fenced
                        }
                        workbench_protocol::errors::ErrorCode::Conflict => RejectKind::Conflict,
                        _ => RejectKind::Unavailable,
                    },
                    error.message,
                )];
            }
        };
        // A refused request must not replace the project later resumes use.
        if let Some(root) = &initial.project_root {
            self.bindings
                .thread_roots
                .insert(thread_id.clone(), root.clone());
        }
        if !setup && !intake_thread {
            initial.memory = self.capture_memory(initial.project_root.as_deref());
        }
        // A lane thread has one conversation root, the lane ledger's, which report and close
        // are authorized against. Resolve it ahead of every binding and saved-chat lookup, and
        // never answer a failure here by starting another root.
        let lane_thread = match self.runtime.lane_continuation_root(&thread_id) {
            Ok(None) => false,
            Ok(Some(root)) => {
                self.bindings.chat_runs.insert(thread_id.clone(), root);
                true
            }
            Err(error) => {
                return vec![HostEvent::ChatRejected {
                    kind: if error.code == "lane_starting" {
                        RejectKind::Busy
                    } else {
                        RejectKind::Failed
                    },
                    thread_id,
                    reason: error.to_string(),
                }];
            }
        };
        // Send and Continue use the same saved root. Removing the process owner
        // must not create a new conversation just because this core is cold.
        if !self.bindings.chat_runs.contains_key(&thread_id)
            && !self.bindings.goal_runs.contains_key(&thread_id)
        {
            match self.runtime.latest_chat_run(&thread_id) {
                Ok(Some(root)) => {
                    if let Err(error) = self.runtime.bind_thread_root(&thread_id, root) {
                        return vec![HostEvent::chat_rejected(
                            &thread_id,
                            RejectKind::Conflict,
                            error.to_string(),
                        )];
                    }
                    self.bindings.chat_runs.insert(thread_id.clone(), root);
                }
                Ok(None) => (),
                Err(error) => {
                    return vec![HostEvent::chat_rejected(
                        &thread_id,
                        RejectKind::Unavailable,
                        error.to_string(),
                    )];
                }
            }
        }
        let mut resume_observation = None;
        if resume_only {
            if !self.bindings.chat_runs.contains_key(&thread_id)
                && !self.bindings.goal_runs.contains_key(&thread_id)
            {
                match self.runtime.latest_chat_run(&thread_id) {
                    Ok(Some(run)) => {
                        self.bindings.chat_runs.insert(thread_id.clone(), run);
                    }
                    Ok(None) => {
                        return vec![HostEvent::ChatNotice {
                            outcome: NoticeOutcome::NotApplied,
                            thread_id,
                            text: "No conversation to continue; send a message first".into(),
                        }];
                    }
                    Err(error) => {
                        return vec![HostEvent::ChatRejected {
                            kind: RejectKind::Failed,
                            thread_id,
                            reason: error.to_string(),
                        }];
                    }
                }
            }
            let run = self
                .bindings
                .chat_runs
                .get(&thread_id)
                .or_else(|| self.bindings.goal_runs.get(&thread_id))
                .copied()
                .expect("resolved conversation root");
            let observation = self.runtime.observe_chat_resume(run);
            let graceful_stop = observation.graceful_stop_requested();
            resume_observation = Some(observation);
            // A graceful Stop can still publish a live phase while its terminal
            // snapshot commits. Only an explicit user Continue bypasses this
            // live-run guard; runtime owns deferring it until that snapshot.
            let phase = self
                .runtime
                .inspect_agent(run)
                .ok()
                .filter(|_| self.automatic_resume || !graceful_stop)
                .map(|run| run.phase);
            if phase == Some(event_bus::AgentRunPhase::Waiting) {
                return vec![HostEvent::ChatNotice {
                    outcome: NoticeOutcome::NotApplied,
                    thread_id,
                    text: "Run is already waiting for input".into(),
                }];
            }
            if phase.is_some_and(|phase| {
                matches!(
                    phase,
                    event_bus::AgentRunPhase::Pending | event_bus::AgentRunPhase::Running
                )
            }) {
                return vec![HostEvent::ChatNotice {
                    outcome: NoticeOutcome::NotApplied,
                    thread_id,
                    text: "Run is still running or stopping; try the Continue button with an empty composer once it settles".into(),
                }];
            }
        }

        #[cfg(test)]
        if resume_only {
            tests::after_resume_guard();
        }

        if let Some(&run_id) = self.bindings.goal_runs.get(&thread_id) {
            // A missing-context fallback may have replaced the original goal root.
            let run_id = self
                .bindings
                .chat_runs
                .get(&thread_id)
                .copied()
                .unwrap_or(run_id);
            let authority = RunConfig {
                model_preference: if setup {
                    initial.model_preference.clone()
                } else {
                    submission.model_preference.selection().flatten()
                },
                ..initial.clone()
            };
            let _guard = self.handle.enter();
            let continuation = if resume_only {
                self.resume_chat(run_id, authority, resume_observation.clone())
            } else {
                self.runtime
                    .continue_goal_with_model_update(
                        run_id,
                        submission.text.clone(),
                        authority,
                        submission.model_preference.clone(),
                    )
                    .map(Some)
            };
            match continuation {
                Ok(Some(run_id)) => {
                    self.bindings.chat_runs.insert(thread_id.clone(), run_id);
                    self.bindings.stop_marked.remove(&thread_id);
                    self.bindings.stopped_by_us.remove(&thread_id);
                    return vec![HostEvent::ChatAccepted {
                        thread_id,
                        run_id: run_id.to_string(),
                    }];
                }
                Ok(None) => {
                    return vec![HostEvent::ChatNotice {
                        outcome: NoticeOutcome::NotApplied,
                        thread_id,
                        text: "Automatic continuation was not applied: the conversation is stopped or its pending report/question was already handled. Continue explicitly if needed.".into(),
                    }];
                }
                Err(error)
                    if !resume_only
                        && !setup
                        && !lane_thread
                        && self.can_restart_stopped(&thread_id, &error) =>
                {
                    self.bindings.stop_marked.remove(&thread_id);
                    self.bindings.stopped_by_us.remove(&thread_id);
                    self.bindings.chat_runs.remove(&thread_id);
                }
                Err(error) => {
                    return vec![HostEvent::ChatRejected {
                        kind: RejectKind::Failed,
                        thread_id,
                        reason: error.to_string(),
                    }];
                }
            }
        }
        if let Some(&run_id) = self.bindings.chat_runs.get(&thread_id) {
            // continue_goal preserves the saved role, regardless of the current composer.
            let saved_role = self
                .runtime
                .restore_diagnostics(run_id)
                .ok()
                .flatten()
                .map(|saved| saved.role_name);
            let conversation = saved_role.as_deref().is_some_and(|role| {
                role == Role::Worker.name() || role == Role::Orchestrator.name()
            });
            let worker = saved_role.as_deref() == Some(Role::Worker.name());
            let authority = RunConfig {
                conversation,
                // The host fixes an intake's category; it restores only with it.
                category: if intake_thread {
                    initial.category.clone()
                } else {
                    (worker && !setup).then(|| CategoryId::Conversation.to_string())
                },
                model_preference: if setup {
                    initial.model_preference.clone()
                } else {
                    submission.model_preference.selection().flatten()
                },
                ..initial.clone()
            };
            let _guard = self.handle.enter();
            let continuation = if resume_only {
                self.resume_chat(run_id, authority, resume_observation.clone())
            } else {
                self.runtime
                    .continue_goal_with_model_update(
                        run_id,
                        submission.text.clone(),
                        authority,
                        submission.model_preference.clone(),
                    )
                    .map(Some)
            };
            match continuation {
                Ok(Some(run_id)) => {
                    self.bindings.stop_marked.remove(&thread_id);
                    self.bindings.stopped_by_us.remove(&thread_id);
                    return vec![HostEvent::ChatAccepted {
                        thread_id,
                        run_id: run_id.to_string(),
                    }];
                }
                Ok(None) => {
                    return vec![HostEvent::ChatNotice {
                        outcome: NoticeOutcome::NotApplied,
                        thread_id,
                        text: "Automatic continuation was not applied: the conversation is stopped or its pending report/question was already handled. Continue explicitly if needed.".into(),
                    }];
                }
                Err(error)
                    if !resume_only
                        && !setup
                        && !lane_thread
                        && self.can_restart_stopped(&thread_id, &error) =>
                {
                    self.bindings.stop_marked.remove(&thread_id);
                    self.bindings.stopped_by_us.remove(&thread_id);
                    self.bindings.chat_runs.remove(&thread_id);
                }
                // The intake's first start was refused and never registered: an explicit send
                // starts it again, as a new root.
                Err(error)
                    if origin == SubmitOrigin::Send
                        && intake_thread
                        && !lane_thread
                        && matches!(
                            &error,
                            runtime::RuntimeError::RunRestoreFailed {
                                reason: runtime::RunRestoreFailure::MissingContext,
                                ..
                            }
                        )
                        && self.runtime.failed_intake_start(run_id) =>
                {
                    self.bindings.stop_marked.remove(&thread_id);
                    self.bindings.stopped_by_us.remove(&thread_id);
                    self.bindings.chat_runs.remove(&thread_id);
                }
                Err(error) => {
                    return vec![HostEvent::ChatRejected {
                        kind: RejectKind::Failed,
                        thread_id,
                        reason: error.to_string(),
                    }];
                }
            }
        }
        if resume_only {
            return vec![HostEvent::ChatNotice {
                outcome: NoticeOutcome::NotApplied,
                thread_id,
                text: "No conversation to continue; send a message first".into(),
            }];
        }
        if setup && initial.setup_summary.is_none() {
            return vec![HostEvent::chat_rejected(
                &thread_id,
                RejectKind::Fenced,
                crate::setup::unavailable().message,
            )];
        }
        // Existing live and recoverable roots returned above. A stopped root
        // that never saved context may fall through here even with a binding.
        let seed = match (submission.fork_seed, reserved_fork) {
            (None, Some(fork)) => {
                if fork.role_differs(submission.composer_role) {
                    return vec![HostEvent::chat_rejected(
                        &thread_id,
                        RejectKind::Invalid,
                        FORK_ROLE_MISMATCH,
                    )];
                }
                Some(fork.seed)
            }
            (seed, _) => seed,
        };
        let worker = submission.composer_role == ComposerRole::Worker && !intake_thread;
        let run_id = self.start_chat_root(
            &thread_id,
            match submission.composer_role {
                _ if intake_thread => Role::Orchestrator,
                ComposerRole::Worker => Role::Worker,
                ComposerRole::Orchestrator => Role::Orchestrator,
            },
            submission.text,
            RunConfig {
                conversation: true,
                category: if intake_thread {
                    initial.category.clone()
                } else {
                    (worker && !setup).then(|| CategoryId::Conversation.to_string())
                },
                interactive: true,
                keep_alive: true,
                model_preference: if setup {
                    initial.model_preference.clone()
                } else {
                    submission.model_preference.selection().flatten()
                },
                ..initial
            },
            seed,
        );
        let run_id = match run_id {
            Ok(run_id) => run_id,
            Err((kind, reason)) => {
                return vec![HostEvent::ChatRejected {
                    kind,
                    thread_id,
                    reason,
                }];
            }
        };
        self.bindings.chat_runs.insert(thread_id.clone(), run_id);
        self.bindings.stop_marked.remove(&thread_id);
        self.bindings.stopped_by_us.remove(&thread_id);
        // The model applied at this moment decides the title; later steps of the
        // acceptance (the lane bindings published) must not change it.
        if let Some(root) = self.title_root.take() {
            self.title_model = Some(self.runtime.project_model_snapshot(&root));
        }
        vec![HostEvent::ChatAccepted {
            thread_id,
            run_id: run_id.to_string(),
        }]
    }
}

const FORK_ROLE_MISMATCH: &str = "chat role differs from the reserved branch role";
