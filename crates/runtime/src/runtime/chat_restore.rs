use super::*;
use crate::restore::{RestoredState, RunRestoreDescriptor};
use crate::{CorruptContextError, RunRestoreFailure};
pub(crate) use reservation::SnapshotReservation;

mod cloud_recovery;
mod deferred_resume;
mod finished;
mod lane_wait;
pub use deferred_resume::ChatResumeObservation;
pub(super) use deferred_resume::ResumeFence;
mod recovery;
mod renewal;
mod reservation;
#[cfg(test)]
mod tests;

pub(super) enum RunContinuation {
    Fresh,
    /// The first root run of a new chat thread, which records the thread's start state.
    FreshThread(String),
    Awaited,
    Foreground(Arc<AtomicBool>),
    Handoff(RunHandoff),
    /// History reused by a host chat entry point alongside a new human prompt.
    /// The restored state itself supplies no review authorization.
    Restored(RestoredState),
    /// Resume the saved turn without submitting any new model input.
    Resume {
        restored: Box<RestoredState>,
        handoff: Option<RunHandoff>,
        after_stop: Option<ResumeFence>,
        /// The runtime requested this resume (a wake), not the user.
        automatic: bool,
    },
}

enum ChatContinuation {
    Followup(String, crate::ModelPreferenceUpdate),
    Resume,
    /// A resume the runtime requested for held messages, not by the user.
    Wake,
    Retained {
        incarnation: String,
        archive_revision: u64,
        input: Option<(String, crate::ModelPreferenceUpdate)>,
    },
}

/// Only its user's message, or the user's own Continue (not a deferred one), is a human wake; a
/// runtime wake, a delivery and a resume with no such mark are not.
fn wake_of(
    continuation: &ChatContinuation,
    after_stop: Option<&ResumeFence>,
) -> crate::sdk_entry::Wake {
    match continuation {
        ChatContinuation::Followup(..) => crate::sdk_entry::Wake::Human,
        ChatContinuation::Resume if after_stop.is_some_and(ResumeFence::confirms_explicitly) => {
            crate::sdk_entry::Wake::Human
        }
        _ => crate::sdk_entry::Wake::Other,
    }
}

/// Whether the run's user started what restores it now, so that a host summary it brings neither
/// needs nor uses the non-human recovery allowance: their message, a retained wait's wake (the
/// user's Continue, with or without input) and their Continue, deferred or not. Wider than
/// [`wake_of`], which decides who may start a completed batch's summary.
fn user_origin(continuation: &ChatContinuation, after_stop: Option<&ResumeFence>) -> bool {
    match continuation {
        ChatContinuation::Followup(..) | ChatContinuation::Retained { .. } => true,
        ChatContinuation::Resume => after_stop.is_some_and(ResumeFence::confirms_stop),
        ChatContinuation::Wake => false,
    }
}

/// What the start record of a new root says it began as: `None` for an ordinary
/// conversation. Each service judges the shape with its own check, and a service this build
/// cannot start is refused here, before anything is written.
fn intake_start_record(config: &RunConfig, role: Role) -> Result<Option<String>, RuntimeError> {
    if let Some(generation) = config.purpose.discord_intake() {
        if !crate::discord_intake::valid_config(config, role, None) {
            return Err(RuntimeError::Model {
                reason: crate::discord_intake::REFUSED.into(),
            });
        }
        return Ok(Some(generation.to_string()));
    }
    match config.purpose.github_intake() {
        Some(generation) => crate::github_intake::start_record(config, role, generation).map(Some),
        None => Ok(None),
    }
}

/// A new chat run whose prompt is accepted, waiting to be started.
struct SeededChat {
    run_id: RunId,
    provenance: HostProvenance,
    review: crate::escalation_review::ReviewRunContext,
    restored: Option<RestoredState>,
    restored_source: Option<RunId>,
    route_pins: Vec<crate::RoutePinRecord>,
    prompt_id: Option<String>,
}

impl ChatContinuation {
    fn prompt(&self) -> Option<&str> {
        match self {
            Self::Followup(prompt, _) => Some(prompt),
            Self::Retained { input, .. } => input.as_ref().map(|(text, _)| text.as_str()),
            Self::Resume | Self::Wake => None,
        }
    }
}

impl AgentRuntime {
    /// Restore a stopped chat using only its saved history and current authority.
    /// A completed turn returns to input waiting; an unfinished turn continues.
    /// A Continue during graceful Stop is durably queued for the terminal snapshot.
    /// Other live runs are unchanged. Images and goal creation belong to a new
    /// human submission through `continue_goal`, not to this scheduling operation.
    pub fn resume_chat(&self, run_id: RunId, authority: RunConfig) -> Result<RunId, RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        self.require_manual_resume_open()?;
        let _dispatch = self.dispatch_registration_guard()?;
        self.deny_deleted_run(&run_id.to_string())
            .map_err(|deleted| RuntimeError::RunRestoreFailed {
                run_id: run_id.to_string(),
                reason: RunRestoreFailure::ThreadDeleted(deleted),
            })?;
        let observation = self.observe_chat_resume(run_id);
        self.resume_chat_observed(run_id, authority, observation)
    }

    /// Resume only the execution observed by the host before its live-run guard.
    /// A later interrupt or replacement rejects this action, not a fresh action.
    pub fn resume_chat_observed(
        &self,
        run_id: RunId,
        authority: RunConfig,
        observation: ChatResumeObservation,
    ) -> Result<RunId, RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        let _manual = self
            .shared
            .quiesce
            .manual_launch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.require_manual_resume_open()?;
        let _dispatch = self.dispatch_registration_guard()?;
        self.deny_deleted_run(&run_id.to_string())
            .map_err(|deleted| RuntimeError::RunRestoreFailed {
                run_id: run_id.to_string(),
                reason: RunRestoreFailure::ThreadDeleted(deleted),
            })?;
        let result = (|| {
            if self.defer_chat_resume(run_id, &authority, &observation)? {
                return Ok(run_id);
            }
            self.resume_chat_fenced(run_id, authority, Some(ResumeFence::observed(observation)))
        })();
        if let Err(error) = &result {
            self.deferred_resume_diagnostic(run_id, &error.to_string());
        }
        result
    }

    fn resume_chat_fenced(
        &self,
        run_id: RunId,
        mut authority: RunConfig,
        after_stop: Option<ResumeFence>,
    ) -> Result<RunId, RuntimeError> {
        authority.initial_thread_goal = None;
        self.continue_chat_fenced(run_id, ChatContinuation::Resume, authority, after_stop)
            .map(|outcome| outcome.expect("ordinary Continue always has a run"))
    }

    // Called with StopGate retained from validation through admission and commit.
    // G serializes Cancel; I revalidates the accepted incarnation before writing.
    fn commit_chat_resume(
        &self,
        run: RunId,
        execution: &Arc<ExecutionControl>,
    ) -> Result<(), RuntimeError> {
        execution.commit_resume(run, || {
            if !Arc::ptr_eq(execution, &self.execution_snapshot(run)?) {
                return Err(RuntimeError::RunTerminated {
                    run_id: run.to_string(),
                });
            }
            self.explicitly_resume_lane_delivery(run)?;
            self.lift_operator_stops(run);
            Ok(())
        })
    }

    /// Resume a root the runtime asked the host to wake
    /// ([`event_bus::LifecycleEvent::RootWakeRequested`]) so that it receives
    /// the messages held for it. Like [`Self::resume_chat`] it reuses saved
    /// history under current authority, but it is not user input.
    pub fn wake_chat(&self, run_id: RunId, authority: RunConfig) -> Result<RunId, RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        let _dispatch = self.dispatch_registration_guard()?;
        self.resume(run_id, ChatContinuation::Wake, authority)
    }

    /// The host holds the sidebar lease for this revision until delivery is
    /// resolved. Never fall back to history if the observed endpoint retired.
    /// Prepare external input only after acquiring the gate and checking the
    /// original endpoint. Stop winning the gate must not claim attachments or
    /// change the saved model preference of an otherwise refused submission.
    pub fn deliver_retained_archived_waiting_prepared<E>(
        &self,
        run_id: RunId,
        incarnation: String,
        archive_revision: u64,
        prepare: impl FnOnce() -> Result<(RunConfig, Option<(String, crate::ModelPreferenceUpdate)>), E>,
        error: impl Fn(RuntimeError) -> E,
    ) -> Result<Option<RunId>, E> {
        let _retention_admission = self.retention_run_admission(run_id);
        let _dispatch = self.dispatch_registration_guard().map_err(&error)?;
        // A retained root has no lane authority. The sidebar lease and
        // writer CAS fence its thread and intent; the per-run gate serializes
        // Stop through registration. Taking the global lane restore gate here
        // would make unrelated host commands wait for this writer ACK.
        let stop_gate = self.stop_restore_gate(run_id);
        let _stop_guard = stop_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.retained_endpoint_current(run_id, &incarnation) {
            return Err(error(RuntimeError::RestartBusy));
        }
        self.require_manual_resume_open().map_err(&error)?;
        self.deny_deleted_run(&run_id.to_string())
            .map_err(|deleted| {
                error(RuntimeError::RunRestoreFailed {
                    run_id: run_id.to_string(),
                    reason: RunRestoreFailure::ThreadDeleted(deleted),
                })
            })?;
        self.ensure_replay_allowed(run_id).map_err(&error)?;
        let (mut authority, input) = prepare()?;
        authority.initial_thread_goal = None;
        self.continue_chat_under_gates(
            run_id,
            ChatContinuation::Retained {
                incarnation,
                archive_revision,
                input,
            },
            authority,
            None,
            self.shared.run_store.get(),
        )
        .map_err(&error)
    }

    fn resume(
        &self,
        run_id: RunId,
        continuation: ChatContinuation,
        mut authority: RunConfig,
    ) -> Result<RunId, RuntimeError> {
        authority.initial_thread_goal = None;
        self.continue_chat(run_id, continuation, authority)
    }

    /// Continue a goal root in place, including after process restart.
    /// Persisted root identity supplies the role; the caller supplies current authority.
    /// `prompt` must be a new human submission from the host, never replayed history
    /// or an agent-authored continuation. It establishes fresh review evidence.
    pub fn continue_goal(
        &self,
        run_id: RunId,
        prompt: String,
        authority: RunConfig,
    ) -> Result<RunId, RuntimeError> {
        self.continue_goal_with_model_update(
            run_id,
            prompt,
            authority,
            crate::ModelPreferenceUpdate::Keep,
        )
    }

    /// A normal host submission carries its resolved choice until adoption.
    pub fn continue_goal_with_model_update(
        &self,
        run_id: RunId,
        prompt: String,
        authority: RunConfig,
        update: crate::ModelPreferenceUpdate,
    ) -> Result<RunId, RuntimeError> {
        let _retention_admission = self.retention_run_admission(run_id);
        let _manual = self
            .shared
            .quiesce
            .manual_launch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !lock_runs(&self.shared.runs)
            .get(&run_id)
            .is_some_and(is_live)
        {
            self.require_manual_resume_open()?;
        }
        let _dispatch = self.dispatch_registration_guard()?;
        self.continue_chat(
            run_id,
            ChatContinuation::Followup(prompt, update),
            authority,
        )
    }

    fn continue_chat(
        &self,
        run_id: RunId,
        continuation: ChatContinuation,
        authority: RunConfig,
    ) -> Result<RunId, RuntimeError> {
        self.continue_chat_fenced(run_id, continuation, authority, None)
            .map(|outcome| outcome.expect("ordinary chat always has a run"))
    }

    fn continue_chat_fenced(
        &self,
        run_id: RunId,
        continuation: ChatContinuation,
        authority: RunConfig,
        after_stop: Option<ResumeFence>,
    ) -> Result<Option<RunId>, RuntimeError> {
        self.with_chat_restore_gates(run_id, std::convert::identity, |store| {
            self.continue_chat_under_gates(run_id, continuation, authority, after_stop, store)
        })
    }

    fn with_chat_restore_gates<T, E>(
        &self,
        run_id: RunId,
        error: impl FnOnce(RuntimeError) -> E,
        run: impl FnOnce(Option<&crate::RunStore>) -> Result<T, E>,
    ) -> Result<T, E> {
        let _dispatch = self.dispatch_registration_guard().map_err(error)?;
        let store = self.shared.run_store.get();
        let _guard = store.map(|store| {
            store
                .restore_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let stop_gate = self.stop_restore_gate(run_id);
        let _stop_guard = stop_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        run(store)
    }

    fn continue_chat_under_gates(
        &self,
        run_id: RunId,
        continuation: ChatContinuation,
        mut authority: RunConfig,
        after_stop: Option<ResumeFence>,
        store: Option<&crate::RunStore>,
    ) -> Result<Option<RunId>, RuntimeError> {
        let update = match &continuation {
            ChatContinuation::Followup(_, update)
            | ChatContinuation::Retained {
                input: Some((_, update)),
                ..
            } => update.clone(),
            _ => crate::ModelPreferenceUpdate::Keep,
        };
        let prompt = continuation.prompt();
        // Only a new prompt takes mentions; a resume attaches nothing.
        let mentions = std::mem::take(&mut authority.skill_mentions);
        let mentions: &[String] = if prompt.is_some() { &mentions } else { &[] };
        // The host's ID for this prompt, or a fresh one: its receipt is tracked.
        let prompt_id = prompt.map(|_| {
            authority
                .initial_prompt_id
                .take()
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| providers::RequestTurnContext::unattributed(false).prompt_id)
        });
        let wake = wake_of(&continuation, after_stop.as_ref());
        let archive_wake = matches!(continuation, ChatContinuation::Retained { .. });
        let operator_resume = !matches!(
            continuation,
            ChatContinuation::Wake | ChatContinuation::Retained { .. }
        );
        let fail = |reason| RuntimeError::RunRestoreFailed {
            run_id: run_id.to_string(),
            reason,
        };
        self.deny_deleted_run(&run_id.to_string())
            .map_err(|deleted| fail(RunRestoreFailure::ThreadDeleted(deleted)))?;
        let live = lock_runs(&self.shared.runs)
            .get(&run_id)
            .is_some_and(|entry| {
                entry.archived_waiting.is_none()
                    && matches!(
                        *entry.phase_rx.borrow(),
                        AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
                    )
            });
        if !live {
            self.ensure_replay_allowed(run_id)?;
        }
        if matches!(continuation, ChatContinuation::Resume) {
            self.reset_auto_wakes(run_id);
        }
        if let Some(fence) = &after_stop {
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
            let execution =
                super::cancellation::current_execution(run_id, &intents, &admissions, &runs);
            if !fence.is_current(execution.as_ref(), intents.get(&run_id)) {
                return Err(RuntimeError::RunTerminated {
                    run_id: run_id.to_string(),
                });
            }
        }
        if let ChatContinuation::Retained { incarnation, .. } = &continuation
            && !self.retained_endpoint_current(run_id, incarnation)
        {
            return Err(RuntimeError::RestartBusy);
        }
        #[cfg(test)]
        let source_execution = self.execution_snapshot(run_id).ok();
        // Ordinary automatic wakes share restore_gate with lane management so
        // detach cannot commit between checking a claim and scheduling its root.
        // Retained wakes neither accept nor act on a lane claim.
        let _reminder_archive = if !operator_resume && !archive_wake {
            self.validate_pending_lane_wake(run_id)
                .map_err(|reason| fail(RunRestoreFailure::LaneDeliveryFenced(reason)))?
        } else {
            None
        };
        if prompt.is_none()
            && let Some(store) = store
            && let Some(receipt) = store
                .handle
                .handoff_for_source(run_id.to_string())
                .map_err(|e| {
                    fail(RunRestoreFailure::CorruptContext(
                        CorruptContextError::handoff_read(e),
                    ))
                })?
            && receipt.state.is_committed()
            && !(self.inspect_agent(run_id).is_ok_and(|entry| {
                matches!(
                    entry.phase,
                    AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
                )
            }) && self.execution_snapshot(run_id).is_ok_and(|execution| {
                execution.publication().incarnation() != receipt.source_incarnation
            }))
        {
            return Err(fail(RunRestoreFailure::UnsupportedConfig(format!(
                "responsibility handed off to {}",
                receipt.target_run_id
            ))));
        }
        self.ensure_no_saved_compaction(run_id)?;
        // Stop shares the run-local gate through registration/admission reservation:
        // a delayed automatic wake cannot replace an operator-stopped entry.
        if !operator_resume && !archive_wake && self.operator_stopped(run_id) {
            return Err(fail(RunRestoreFailure::StoppedByOperator));
        }
        let (previous, retained) = {
            let runs = lock_runs(&self.shared.runs);
            match runs.get(&run_id) {
                Some(entry) => (
                    Some((entry.role, *entry.phase_rx.borrow())),
                    entry.archived_waiting.clone(),
                ),
                None => (None, None),
            }
        };
        if archive_wake && retained.is_none() {
            return Err(RuntimeError::RestartBusy);
        }
        if !archive_wake && retained.is_some() {
            return Err(fail(RunRestoreFailure::UnsupportedConfig(
                "archived wait has no matching delivery authority".into(),
            )));
        }
        if let Some(entry) = lock_runs(&self.shared.runs).get(&run_id)
            && retained.is_none()
            && live
            && (authority.purpose.setup_binding().is_some()
                || entry.config.purpose.setup_binding().is_some()
                || authority.purpose.is_intake()
                || entry.config.purpose.is_intake())
            && (entry.config.purpose != authority.purpose
                || authority.project_root != entry.config.project_root
                || authority.model_preference != entry.config.model_preference
                || !mentions.is_empty()
                || authority.initial_thread_goal.is_some()
                || update
                    .selection()
                    .is_some_and(|p| p != entry.config.model_preference))
        {
            return Err(fail(RunRestoreFailure::UnsupportedConfig(
                crate::setup::START_AGAIN.into(),
            )));
        }
        if retained.is_none()
            && matches!(
                previous,
                Some((
                    _,
                    AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
                ))
            )
        {
            let Some(prompt) = prompt else {
                if operator_resume {
                    self.commit_chat_resume(run_id, &self.execution_snapshot(run_id)?)?;
                }
                return Ok(Some(run_id));
            };
            let project_root = lock_runs(&self.shared.runs)
                .get(&run_id)
                .and_then(|entry| entry.config.project_root.clone());
            // Read the skills before anything is recorded: a failure refuses the whole message.
            let host = self.expand_host_prompt(prompt.into(), mentions, project_root.as_deref())?;
            self.send_inbox_message(
                run_id,
                host,
                true,
                authority.initial_thread_goal,
                prompt_id,
                update,
                None,
            )?;
            if operator_resume {
                self.commit_chat_resume(run_id, &self.execution_snapshot(run_id)?)?;
            }
            return Ok(Some(run_id));
        }
        if operator_resume || archive_wake {
            self.require_manual_resume_open()?;
        }
        let store = store.ok_or_else(|| fail(RunRestoreFailure::StorageNotConfigured))?;
        let bundle = store
            .restore_bundle(run_id)
            .map_err(|error| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::snapshot_bundle_read(error),
                ))
            })?
            .ok_or_else(|| fail(RunRestoreFailure::MissingContext))?;
        let mut record = bundle.record.clone();
        if !operator_resume && record.terminal_phase == "Stopped" {
            return Err(fail(RunRestoreFailure::StoppedByOperator));
        }
        let mut descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json)
            .map_err(|error| fail(RunRestoreFailure::from_descriptor_decode(error)))?;
        if retained.is_some() {
            self.validate_retained_history_restore(&record, &descriptor, &authority)?;
        } else {
            self.validate_history_restore(&record, &descriptor, &authority)?;
        }
        // The pending mark of this very run's own accepted continuation (its message was refused
        // before it reached a session, or the core stopped meanwhile) is taken up again by this
        // message when the run is continued as a finished one; every other record refuses.
        let mut stopped_refusal = None;
        if prompt.is_some()
            && let Err(refusal) = Self::refuse_input_over_stopped_sdk_boundary(&record)
        {
            if matches!(
                providers::provider::claude_agent_sdk::pending_of(&run_id.to_string()),
                Ok(Some(_))
            ) {
                stopped_refusal = Some(refusal);
            } else if crate::sdk_finished::phase_of(&record.terminal_phase).is_some()
                && matches!(
                    providers::provider::claude_agent_sdk::staged_of(&run_id.to_string()),
                    Ok(Some(staged)) if !staged.redone
                )
                && Self::never_redone_sdk_continuation(
                    &record,
                    &crate::compaction::sdk_stopped::record(&record.run_id),
                )
                .is_none()
            {
                // A message is not accepted over a started continuation of a finished run;
                // what is left to the user is its redo.
                return Err(fail(RunRestoreFailure::UnsupportedConfig(
                    crate::sdk_finished::STAGED_REFUSED.into(),
                )));
            } else {
                return Err(refusal);
            }
        }
        // Expand once, before any evidence, receipt or snapshot is written.
        let host = prompt
            .map(|prompt| {
                self.expand_host_prompt(
                    prompt.into(),
                    mentions,
                    descriptor
                        .project_root
                        .as_deref()
                        .or(authority.project_root.as_deref()),
                )
            })
            .transpose()?;
        let sent = host.as_ref().map(|host| host.prompt.as_str());
        #[cfg(test)]
        if let Ok(execution) = self.execution_snapshot(run_id) {
            self.execution_hook(
                super::cancellation::HookPoint::RootRestoreValidated,
                &execution,
            );
        }
        let role = Role::from_name(&descriptor.role).map_err(|_| {
            fail(RunRestoreFailure::CorruptContext(
                CorruptContextError::goal_identity(),
            ))
        })?;
        if previous.is_some_and(|(previous_role, _)| previous_role != role)
            || record.role != descriptor.role
            || descriptor.parent_run_id.is_some()
            || record.parent_run_id.is_some()
        {
            return Err(fail(RunRestoreFailure::CorruptContext(
                CorruptContextError::goal_identity(),
            )));
        }
        // The user's confirmation of an unconfirmed stop: only an explicit Continue marked as one,
        // for the refusal it observed, and only once the run is confirmed to be a root. A wake, a
        // lane's resume, an activation and a Followup are never one.
        let confirmed_refusal = match &continuation {
            ChatContinuation::Resume => {
                after_stop.as_ref().and_then(ResumeFence::confirmed_refusal)
            }
            _ => None,
        };
        let named_thread = descriptor.name.as_deref().and_then(|name| {
            let (saved_role, thread) = name.strip_prefix("chat:")?.split_once(':')?;
            (Role::from_name(saved_role) == Ok(role)).then(|| thread.to_owned())
        });
        // Escalated roots retain thread_id in ordinary snapshots, but their
        // display name is not a chat identity. Rebind even without a saved goal.
        let thread = self
            .goal_thread(run_id)
            .or_else(|| descriptor.thread_id.clone())
            .or_else(|| named_thread.clone());
        if let Some((objective, criteria)) = &authority.initial_thread_goal {
            let thread = thread.as_deref().ok_or_else(|| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::missing_thread_binding(),
                ))
            })?;
            self.validate_new_thread_goal(thread, objective, criteria)
                .map_err(|reason| {
                    fail(RunRestoreFailure::CorruptContext(
                        CorruptContextError::goal_rejected(reason),
                    ))
                })?;
        }
        let deferred = after_stop.as_ref().filter(|fence| fence.is_deferred());
        if deferred.is_some() || operator_resume {
            // Pin I -> A -> R through the retirement ACK: neither registration
            // nor cancellation may invalidate the proof after validation.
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
            let execution =
                super::cancellation::current_execution(run_id, &intents, &admissions, &runs);
            let entry = runs.get(&run_id).filter(|entry| {
                execution
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &entry.execution))
            });
            let terminated = || RuntimeError::RunTerminated {
                run_id: run_id.to_string(),
            };
            let still_active = || RuntimeError::Model {
                reason: "durable intent is still active".into(),
            };
            if let Some(fence) = deferred {
                if !fence.is_current(execution.as_ref(), intents.get(&run_id))
                    || !entry.is_some_and(|entry| {
                        matches!(
                            *entry.phase_rx.borrow(),
                            AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                        )
                    })
                {
                    return Err(terminated());
                }
                self.retry_published_retirement(run_id, entry, store)
                    .map_err(crate::quiesce::runtime::error)?;
                if self.shared.quiesce.active(run_id) {
                    return Err(still_active());
                }
            } else if entry.is_some() {
                self.retry_published_retirement(run_id, entry, store)
                    .map_err(crate::quiesce::runtime::error)?;
            } else if let Some(execution) = execution.as_ref() {
                // An older terminal entry cannot vouch for the current execution.
                let incarnation = execution.publication().incarnation();
                if admissions
                    .get(&run_id)
                    .is_some_and(|admission| admission.proves_unregistered_refusal(execution))
                {
                    if after_stop.as_ref().is_some_and(|fence| {
                        !fence.is_current(Some(execution), intents.get(&run_id))
                    }) {
                        return Err(terminated());
                    }
                    self.shared
                        .quiesce
                        .retry_terminal_retirement(run_id, &incarnation, store)
                        .map_err(crate::quiesce::runtime::error)?;
                } else if self
                    .shared
                    .quiesce
                    .has_pending_active_retirement(run_id, &incarnation)
                {
                    // Leave non-retirement active intents to the recovery checks.
                    return Err(still_active());
                }
            }
        }
        let new_input = prompt.map(|_| crate::quiesce::DurableInput {
            id: prompt_id.clone().unwrap_or_else(|| "initial".into()),
            text: sent.unwrap_or_default().into(),
            trusted_user: true,
            model_preference_update: update.clone(),
        });
        let mut recovery_continue = if let (
            Some(receipt),
            ChatContinuation::Retained {
                archive_revision, ..
            },
        ) = (retained, &continuation)
        {
            Some(self.prepare_archived_waiting_continue(
                store,
                run_id,
                receipt,
                *archive_revision,
                &authority,
                new_input,
            )?)
        } else {
            match self.prepare_recovery_continue(store, run_id, operator_resume, new_input) {
                Ok(prepared) => prepared,
                Err(recovery::RecoveryContinueRefusal::Runtime(error)) => return Err(error),
                Err(recovery::RecoveryContinueRefusal::ActivatedClaim) => {
                    return Err(self.activated_claim_refusal(run_id, store, &bundle, &descriptor));
                }
            }
        };
        let archived = recovery_continue
            .as_ref()
            .is_some_and(|r| r.fence.archived_waiting.is_some());
        if archive_wake
            && prompt.is_none()
            && !self.retained_child_completion(run_id, &descriptor.recovery_waits)
        {
            return Ok(None);
        }
        let abort_waits = !archived && operator_resume && !descriptor.recovery_waits.is_empty();
        if archived || abort_waits {
            if let Some(category) = descriptor.category.as_deref()
                && config::agent_categories::CategoryId::parse(category)
                    .is_none_or(|id| id.role() != role.config_key())
            {
                return Err(fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::wait_category(),
                )));
            }
            authority.category.clone_from(&descriptor.category);
        }
        // Before anything is written: the continuation is judged with the role, category, model
        // choice and project the send below will use (the input's own choice, else the saved one).
        // A finished SDK root that its user continues is judged here too, and on what basis.
        let mut finished_basis = None;
        let mut proven_unsent_first = false;
        {
            let preference = update
                .selection()
                .unwrap_or_else(|| descriptor.model_preference.clone());
            let project_root = if _reminder_archive.is_some() {
                authority.project_root.clone()
            } else {
                descriptor
                    .project_root
                    .clone()
                    .or_else(|| authority.project_root.clone())
            };
            let route = super::child_renewal::SdkRoute {
                category: authority.category.as_deref(),
                preference: preference.as_ref(),
                review_basis: authority.review_basis.as_ref(),
                project_root: project_root.as_deref(),
            };
            let entry = match &continuation {
                ChatContinuation::Followup(..) => super::child_renewal::FinishedEntry::Input,
                ChatContinuation::Resume => super::child_renewal::FinishedEntry::Resume {
                    refusal: confirmed_refusal,
                    confirms: after_stop
                        .as_ref()
                        .is_some_and(ResumeFence::confirms_explicitly),
                },
                ChatContinuation::Wake => super::child_renewal::FinishedEntry::Wake,
                _ => super::child_renewal::FinishedEntry::Delivery,
            };
            use super::child_renewal::RootContinuation;
            match self.finished_root_basis(&record, &descriptor, &route, entry, stopped_refusal)? {
                RootContinuation::Ordinary => {}
                RootContinuation::ProvenUnsent => proven_unsent_first = true,
                RootContinuation::Finished {
                    basis,
                    unanswered_first,
                } => finished_basis = Some((basis, unanswered_first)),
            }
        }
        let mut restored = if archived {
            RestoredState::from_recovery_bundle(&bundle, &descriptor.recovery_waits)?
        } else if abort_waits {
            RestoredState::for_human_recovery_bundle(&bundle)?
        } else {
            match RestoredState::for_conversation_bundle(&bundle) {
                Ok(restored) => restored,
                Err(error) if matches!(continuation, ChatContinuation::Wake) => {
                    return Err(self.classify_lane_wake_failure(
                        run_id,
                        store,
                        &bundle,
                        &descriptor,
                        error,
                    ));
                }
                Err(error) => return Err(error),
            }
        };
        // E-in1: a saved history that ends in an SDK rejection that was not continued is refused
        // before anything is written for the new input.
        if crate::sdk_rejection::pending(&restored.messages, crate::sdk_rejection::Extent::Whole) {
            return Err(fail(RunRestoreFailure::UnsupportedConfig(
                crate::sdk_rejection::CONTINUATION_REFUSED.into(),
            )));
        }
        // ADR 0056 §10: what a run with a cloud ledger is refused for is refused here, before
        // anything is written, and its recovery notices follow what was already sent. The saved
        // `record` is left as it was read until the write below.
        let mut cloud = self
            .recover_cloud_calls(
                store,
                run_id,
                &descriptor,
                thread.as_deref(),
                prompt_id.as_deref(),
                archived,
                &mut restored,
            )
            .map_err(|refusal| {
                fail(RunRestoreFailure::UnsupportedConfig(
                    refusal.reason().into(),
                ))
            })?;
        // Whether a branch below saves the restored history itself.
        let mut history_written = false;
        if let Some(recovery) = &recovery_continue
            && let Some(wake) = &recovery.fence.archived_waiting
        {
            let old_build = store
                .with_database(|db| {
                    db.archived_waiting_source_build(
                        &wake.receipt,
                        &recovery.fence.expected_incarnation,
                        recovery.fence.expected_revision,
                    )
                })
                .ok()
                .flatten();
            restored.archive_cache_diagnostic = Some(crate::quiesce::ArchiveCacheDiagnostic {
                old_build,
                current_build: self
                    .shared
                    .planned_adoption
                    .get()
                    .map(|proof| proof.successor_build().to_owned()),
            });
        }
        if abort_waits || (operator_resume && record.terminal_phase == "Checkpoint") {
            // Retirement removes execution authority, not the last provider
            // input. An idle checkpoint need not have any durable tool wait.
            // There is no separate retirement marker to attribute its build.
            restored.archive_cache_diagnostic = Some(crate::quiesce::ArchiveCacheDiagnostic {
                old_build: None,
                current_build: self
                    .shared
                    .planned_adoption
                    .get()
                    .map(|proof| proof.successor_build().to_owned()),
            });
        }
        if abort_waits {
            descriptor.recovery_waits.clear();
            descriptor.recovery_boundary = None;
            record.messages_json =
                serde_json::to_string(&restored.messages).expect("validated history serializes");
            history_written = true;
        }
        // Cold continuation adopts the persisted human input in the snapshot transaction.
        authority.model_preference = descriptor.model_preference.clone();
        if let Some(selection) = update.selection() {
            if descriptor.model_preference != selection {
                let transition = crate::restore::InputSelectionTransition {
                    previous_preference: descriptor
                        .input_selection_transition
                        .as_ref()
                        .map(|t| t.previous_preference.clone())
                        .unwrap_or_else(|| descriptor.model_preference.clone()),
                    prepared: false,
                };
                descriptor.input_selection_transition = Some(transition.clone());
                restored.input_selection_transition = Some(transition);
            }
            authority.model_preference = selection.clone();
            descriptor.model_preference = selection;
        }
        let mut host_input = storage::HostInputWrite {
            reconcile_reason: Some("restored".into()),
            ..Default::default()
        };
        if !matches!(&continuation, ChatContinuation::Retained { .. })
            && !lock_runs(&self.shared.runs).contains_key(&run_id)
        {
            restored.saved_children = self.prepare_saved_children(store, run_id)?;
        }
        self.reserve_restored_shell_handles(run_id, &restored)?;
        self.restore_committed_handoff(run_id)
            .map_err(|reason| fail(RunRestoreFailure::UnsupportedConfig(reason)))?;
        let pending_handoff = descriptor.pending_escalation.clone();
        let pending_request = pending_handoff.as_ref().and_then(|pending| {
            let original = pending
                .trusted_request
                .as_deref()
                .filter(|_| pending.trusted_request_complete);
            match (original, prompt) {
                (Some(original), Some(prompt)) => Some(
                    crate::thread_goals::continued_thread_request(original, prompt),
                ),
                (Some(original), None) => Some(original.into()),
                (None, Some(prompt)) => Some(prompt.into()),
                (None, None) => None,
            }
        });
        if pending_handoff.is_some() && role != Role::Orchestrator {
            return Err(fail(RunRestoreFailure::UnsupportedConfig(
                "handoff requires orchestrator role".into(),
            )));
        }
        // A finished SDK root: what its continuation needs is proved from the saved record, and
        // the accepted input is recorded durably, before the host writes anything for the input.
        if let Some((basis, unanswered_first)) = finished_basis {
            // A Continue carries no message: the host issues the ID of its fixed input.
            let continue_id = (basis == crate::sdk_finished::Basis::Continue).then(|| {
                format!(
                    "{}{}",
                    crate::sdk_finished::CONTINUE_INPUT_PREFIX,
                    providers::RequestTurnContext::unattributed(false).prompt_id
                )
            });
            let accepted = match &continue_id {
                Some(prompt_id) => Some((prompt_id.as_str(), crate::sdk_finished::CONTINUE_INPUT)),
                None => prompt_id.as_deref().zip(sent),
            }
            .map(|(prompt_id, text)| finished::Accepted { prompt_id, text });
            let plan = self.finished_plan(
                basis,
                unanswered_first,
                &record,
                &descriptor,
                &restored,
                accepted,
            )?;
            if plan.continue_input == Some(crate::sdk_finished::ContinueInput::Append) {
                restored.append_continue_input();
                record.messages_json =
                    serde_json::to_string(&restored.messages).map_err(|error| {
                        fail(RunRestoreFailure::CorruptContext(
                            CorruptContextError::messages_encode(error),
                        ))
                    })?;
                // The notices of unknown outcomes are saved with it.
                descriptor.outcome_notices_persisted = true;
                history_written = true;
            }
            restored.sdk_finished = Some(plan);
        }
        if let (Some(prompt), Some(sent)) = (prompt, sent) {
            let after_wait = archived && !descriptor.recovery_waits.is_empty();
            // For a retained wait the CAS already holds the durable input.
            // Keep the snapshot at its validated tool boundary; stack the new
            // user message after the old call's result, not between call/result.
            if !after_wait {
                let mut history = restored.messages.clone();
                history.push(providers::Message {
                    role: providers::Role::User,
                    content: vec![providers::ContentBlock::Text { text: sent.into() }],
                });
                record.messages_json = serde_json::to_string(&history).map_err(|error| {
                    fail(RunRestoreFailure::CorruptContext(
                        CorruptContextError::messages_encode(error),
                    ))
                })?;
                history_written = true;
            }
            if let Some(prompt_id) = &prompt_id {
                if !after_wait {
                    restored.host_inputs.push(prompt_id.clone());
                    record.host_inputs_json = serde_json::to_string(&restored.host_inputs)
                        .map_err(|error| {
                            fail(RunRestoreFailure::CorruptContext(
                                CorruptContextError::host_inputs_encode(error),
                            ))
                        })?;
                }
                let now = crate::run_store::review_time_ns();
                host_input.inserts.push(storage::HostInputReceipt {
                    provenance: storage::HostInputProvenance::User,
                    prompt_id: prompt_id.clone(),
                    run_id: run_id.to_string(),
                    root_run_id: String::new(),
                    text: prompt.into(),
                    status: if after_wait {
                        storage::HostInputStatus::Accepted
                    } else {
                        storage::HostInputStatus::Delivered
                    },
                    reason: None,
                    accepted_at_ns: now,
                    status_at_ns: now,
                    evidence_id: None,
                });
            }
            // Persist atomically with the notices, retaining call diagnostics and
            // disk-delivery restrictions even when admission returns the snapshot.
            descriptor.outcome_notices_persisted = true;
            if let Some(pending) = &mut descriptor.pending_escalation {
                pending.trusted_request = pending_request.clone();
                pending.trusted_request_complete = true;
            }
            descriptor.turn = Some(crate::request_turn::human(
                prompt_id.clone().unwrap_or_default(),
                Default::default(),
                false,
                restored.turn.as_ref(),
            ));
            // Their new input restores the non-human recovery allowance, in this very write.
            descriptor.sdk_unattended_boundary = false;
            restored.sdk_unattended_boundary = false;
        }
        // The record of a refused first SDK request is used up by the admission of the continuation
        // it allowed, before any retry copy of the descriptor is made: a release that comes before the
        // registration puts back a descriptor that no longer holds it, and the next continuation is
        // judged as any run whose first SDK request is unproven. Only a gate that proved it gives the
        // restored run the basis for the next record.
        descriptor.sdk_unsent_first = None;
        restored.sdk_unsent_basis = proven_unsent_first;
        // The stop evidence of a completed tool batch (ADR 0048, case (2)): read before anything
        // is written, under the gates this restore already holds, and used up by the write that
        // admits the run.
        let settlement = match &mut recovery_continue {
            // A recovery Continue replaces the very intent that holds the evidence, whoever woke
            // the run. A retained wait keeps its checkpoint, which its recovery reads.
            Some(recovery) if recovery.fence.archived_waiting.is_none() => {
                Some(recovery.take_stop_evidence(&bundle.record, abort_waits)?)
            }
            // #2358: a root saved mid-run reads what its intent proves whoever woke it; only the
            // wake decides what that may start (`check_entry`). Nothing else can prove
            // `ToolsApplied`.
            None if wake == crate::sdk_entry::Wake::Human
                || bundle.record.terminal_phase == "Checkpoint" =>
            {
                Some(self.read_stop_evidence(store, run_id, &bundle.record, abort_waits))
            }
            // A retained wait's checkpoint is never `ToolsApplied`.
            Some(_) | None => None,
        };
        restored.sdk_wake = wake;
        restored.sdk_user_origin = user_origin(&continuation, after_stop.as_ref());
        restored.sdk_safe_stop =
            settlement.and_then(|settlement| crate::sdk_entry::check_entry(wake, settlement).ok());
        restored.sdk_stop_proven = settlement
            == Some(crate::sdk_entry::Settlement::Settled(
                crate::checkpoint::CheckpointBoundary::ToolsApplied,
            ));
        cloud
            .keep_notices(
                &mut record,
                &mut descriptor,
                &restored,
                &mut host_input,
                history_written,
            )
            .map_err(|error| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::messages_encode(error),
                ))
            })?;
        let reservation = if pending_handoff.is_none() {
            let reservation = SnapshotReservation::new(store, run_id, &record, &descriptor)?;
            descriptor.admission_reservation_id = Some(reservation.id().into());
            descriptor.restorable = false;
            descriptor.non_restorable_reason = Some("snapshot_consumed".into());
            record.restorable = false;
            Some(reservation)
        } else {
            None
        };
        record.config_json = serde_json::to_string(&descriptor).map_err(|error| {
            fail(RunRestoreFailure::CorruptContext(
                CorruptContextError::descriptor_encode(error),
            ))
        })?;
        let review = self.chat_review_context(store, run_id)?;
        for receipt in &mut host_input.inserts {
            receipt.root_run_id.clone_from(&review.root_run_id);
        }
        let pending_reference =
            self.resolve_pending_reference(descriptor.pending_reference_id.as_deref())?;
        let mut evidence = host
            .as_ref()
            .map(|host| {
                crate::run_store::evidence_row_with_attachments(
                    &review.root_run_id,
                    &run_id.to_string(),
                    "host_chat",
                    &host.typed,
                    host.attachments.clone(),
                )
            })
            .into_iter()
            .collect::<Vec<_>>();
        if let (Some(reference), Some(row)) = (&pending_reference, evidence.first_mut()) {
            reference.annotate(row);
            descriptor.pending_reference_id = None;
            restored.pending_reference_id = None;
            record.config_json = serde_json::to_string(&descriptor).map_err(|error| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::descriptor_encode(error),
                ))
            })?;
        }
        // The receipt names the evidence it stands for (its final key); only human input has any.
        if let Some(row) = evidence.first() {
            for receipt in &mut host_input.inserts {
                if receipt.provenance == storage::HostInputProvenance::User {
                    receipt.evidence_id = Some(row.id.clone());
                }
            }
        }
        cloud.fix_report_lane(self, store, run_id, thread.as_deref());
        let consumed_revision = restored.snapshot_revision.get();
        {
            let mut shared = review
                .user_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let expected = restored.snapshot_revision.get().ok_or_else(|| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::unknown_snapshot_revision(),
                ))
            })?;
            let write = restored
                .provenance
                .write(record.clone(), expected)
                .map_err(|e| {
                    fail(RunRestoreFailure::CorruptContext(
                        CorruptContextError::provenance_write(e),
                    ))
                })?;
            let reference = prompt
                .and(pending_reference.as_ref())
                .map(|p| p.reference_id.as_str());
            let write_result = if let Some(recovery) = &recovery_continue {
                store.handle.save_recovery_continue(
                    &write,
                    &evidence,
                    reference,
                    &host_input,
                    recovery.fence.clone(),
                )
            } else {
                store
                    .handle
                    .save_snapshot_bundle_with_evidence_and_host_inputs(
                        &write,
                        &evidence,
                        &[],
                        reference,
                        &host_input,
                    )
            };
            let (snapshot_revision, reconciled) = match write_result {
                Ok((saved, reconciled)) => (saved.snapshot_revision, reconciled),
                Err(storage::thread_index::SnapshotApiError::Storage(
                    storage::StorageError::WriterClosed,
                )) if archived => {
                    let recovery = recovery_continue
                        .as_ref()
                        .expect("retained wake uses recovery CAS");
                    let revision =
                        self.readback_retained_continue(store, &recovery.fence, expected)?;
                    (revision, Vec::new())
                }
                Err(
                    storage::thread_index::SnapshotApiError::RevisionConflict
                    | storage::thread_index::SnapshotApiError::Storage(
                        storage::StorageError::StaleMutation,
                    ),
                ) if archived => return Err(RuntimeError::RestartBusy),
                Err(error) => {
                    return Err(Self::review_error(
                        run_id,
                        storage::StorageError::from(error),
                    ));
                }
            };
            #[cfg(feature = "recovery-test-support")]
            if archived {
                self.recovery_activation_probe(
                    super::recovery_activation::RecoveryActivationBoundary::RetainedContinuationAck,
                )?;
            }
            if let Some(recovery) = &recovery_continue {
                // Only a retained wait woken by this restart's capture is an activation of it;
                // an operator's Continue of a run the restart already activated is not.
                if recovery.fence.archived_waiting.is_some() {
                    self.note_activated_restart([&recovery.intent]);
                }
                self.shared.quiesce.adopt([recovery.intent.clone()], true);
            }
            restored.snapshot_revision.commit(snapshot_revision);
            for row in evidence {
                shared.add_request(crate::run_store::request_from_evidence(row));
            }
            self.emit_host_input_transitions(run_id, &reconciled);
            let inserted: Vec<_> = host_input
                .inserts
                .iter()
                .filter(|receipt| receipt.provenance == storage::HostInputProvenance::User)
                .map(|receipt| {
                    storage::HostInputTransition::new(
                        receipt.prompt_id.clone(),
                        receipt.status,
                        None,
                    )
                })
                .collect();
            self.emit_host_input_transitions(run_id, &inserted);
        }
        restored.admission_reservation =
            reservation.map(|reservation| reservation.arm(&descriptor));
        #[cfg(test)]
        crate::cloud_exec::recovery::test_hooks::after_restore_commit(
            restored.admission_reservation.as_mut(),
        )?;
        if let Some(revision) = consumed_revision {
            cloud.report(self, run_id, revision);
        }
        let review_seed = Some(ReviewSeed {
            provenance: HostProvenance::PersistedHostSubmission { run_id },
            context: review,
        });
        // A reminder wake is authorized by the current host project, not the
        // execution recipe previously saved by this run.
        let project_root = if _reminder_archive.is_some() {
            authority.project_root.clone()
        } else {
            descriptor
                .project_root
                .take()
                .or_else(|| authority.project_root.clone())
        };
        let mut config = RunConfig {
            // Keep role and chat identity canonical together, including mixed
            // snapshots written by versions that only renamed the role.
            name: named_thread
                .as_ref()
                .map(|thread| format!("chat:{}:{thread}", role.name()))
                .or(descriptor.name),
            interactive: if archived
                || (descriptor.lane_scope.is_some()
                    && pending_handoff.is_some()
                    && prompt.is_none())
            {
                descriptor.interactive
            } else {
                true
            },
            keep_alive: if archived
                || (descriptor.lane_scope.is_some()
                    && pending_handoff.is_some()
                    && prompt.is_none())
            {
                descriptor.keep_alive
            } else {
                true
            },
            lane_scope: descriptor.lane_scope,
            spawn_credits: descriptor.spawn_credits.clone(),
            budget: pending_handoff
                .as_ref()
                .map(|pending| pending.budget.clone().normalize_persisted())
                .unwrap_or_else(|| authority.budget.clone()),
            project_root,
            initial_prompt_id: prompt_id,
            ..authority
        };
        // The pins go back to the model this run's loop will take: its project's, which is
        // not the startup model when the project selected its own role configuration.
        self.shared
            .model_for(&config)
            .restore_route_pins(&run_id.to_string(), &descriptor.route_pins);
        let handoff = pending_handoff.map(|pending| RunHandoff {
            continuity: descriptor.continuity.clone(),
            pending_reference_id: descriptor.pending_reference_id.clone(),
            source_run_id: pending.source_run_id,
            restored: None,
            // The restored state below carries its own revision.
            seed_revision: 0,
        });
        let continuation = if prompt.is_none() {
            RunContinuation::Resume {
                restored: Box::new(restored),
                handoff,
                after_stop,
                automatic: matches!(continuation, ChatContinuation::Wake),
            }
        } else if let Some(mut handoff) = handoff {
            handoff.restored = Some(restored);
            RunContinuation::Handoff(handoff)
        } else {
            RunContinuation::Restored(restored)
        };
        if let Some(thread) = &thread
            && (_reminder_archive.is_none() || self.goal_thread(run_id).as_ref() != Some(thread))
        {
            self.bind_thread_root(thread, run_id).map_err(|reason| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::thread_binding(reason),
                ))
            })?;
        }
        if prompt.is_some()
            && let Err(error) = self.record_lane_user_intervention(run_id, "")
        {
            self.lane_delivery_diagnostic(
                Some(run_id),
                "lane_user_input_schedule_failed",
                &error.to_string(),
            );
        }
        if let Some((objective, criteria)) = config.initial_thread_goal.take() {
            let thread = self.goal_thread(run_id).ok_or_else(|| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::missing_thread_binding(),
                ))
            })?;
            self.create_thread_goal(&thread, run_id, objective, criteria)
                .map_err(|reason| {
                    fail(RunRestoreFailure::CorruptContext(
                        CorruptContextError::goal_rejected(reason),
                    ))
                })?;
        }
        if let Some(prompt) = prompt {
            self.goal_user_input(run_id, prompt);
        }
        #[cfg(test)]
        if let Ok(execution) = self.execution_snapshot(run_id) {
            self.execution_hook(super::cancellation::HookPoint::RootGoalUpdated, &execution);
        }
        if let Some(request) = pending_request {
            self.remember_thread_request(run_id, &request);
        }
        // Resuming the root is the operator's go-ahead for the tree they
        // stopped. A wake requested by the runtime is not.
        if operator_resume {
            // Recovery also uses resume_chat. Only a new trusted human prompt
            // may lift a handoff's durable pre-start cancellation here; the
            // dedicated stopped-lane API lifts a stop before scheduling a resume.
            if prompt.is_some() {
                store
                    .handle
                    .resume_handoff_start(run_id.to_string())
                    .map_err(|e| {
                        fail(RunRestoreFailure::CorruptContext(
                            CorruptContextError::handoff_write(e),
                        ))
                    })?;
            }
        }
        // Before the loop that restarts the run can reach its stop judgement, so that the
        // confirmation is there when it asks. A resume that fails after this does not take it back.
        if let Some(refusal) = confirmed_refusal {
            self.grant_stop_confirmation(run_id, refusal);
        }
        let admission = self.try_spawn_run_preadmitted(
            run_id,
            None,
            role,
            sent.unwrap_or_default().into(),
            config,
            continuation,
            review_seed,
            recovery_continue.map(|recovery| recovery.execution),
        )?;
        // A root that was cancelled has a new execution and a new intent now: the leaf of its
        // lane goes back to what the lane's current facts say.
        self.sync_lane_plan_of_root(run_id);
        #[cfg(test)]
        if let Some(execution) = source_execution {
            self.execution_hook(super::cancellation::HookPoint::ResumeRegistered, &execution);
        }
        if operator_resume {
            self.commit_chat_resume(run_id, &admission.execution)?;
        }
        Ok(Some(admission.run))
    }

    /// Hands the user's confirmation of the refusal numbered `refusal` to the provider, which
    /// grants it only while that is still the run's refusal and its records are unchanged.
    fn grant_stop_confirmation(&self, run_id: RunId, refusal: u64) {
        #[cfg(test)]
        stop_confirmation_observer::record(run_id, refusal);
        let _ = providers::provider::claude_agent_sdk::grant_continue(
            &run_id.to_string(),
            Some(refusal),
        );
    }

    /// Resolve a thread's latest saved chat root without starting a new run.
    /// The caller must still renew current authority through `resume_chat` or `continue_goal`.
    pub fn latest_chat_run(&self, thread_id: &str) -> Result<Option<RunId>, RuntimeError> {
        let Some(store) = self.shared.run_store.get() else {
            return Ok(None);
        };
        let fail = |cause: CorruptContextError| RuntimeError::RunRestoreFailed {
            run_id: format!("chat:{thread_id}"),
            reason: RunRestoreFailure::CorruptContext(cause),
        };
        let mut latest = None;
        for role in [Role::Worker, Role::Orchestrator] {
            if let Some(record) = store
                .latest_terminal_named(&format!("chat:{}:{thread_id}", role.name()))
                .map_err(|error| fail(CorruptContextError::terminal_record_read(error)))?
                && latest
                    .as_ref()
                    .is_none_or(|previous: &storage::RunContextRecord| {
                        record.updated_at_ns > previous.updated_at_ns
                    })
            {
                latest = Some(record);
            }
        }
        // A snapshot saved without the chat name (a restart that did not carry
        // it) is still the thread's conversation: the durable binding names it.
        // Binding, tombstone and restore guards apply as for a named root.
        if latest.is_none() {
            latest = store
                .bound_root_terminal(thread_id)
                .map_err(|error| fail(CorruptContextError::terminal_record_read(error)))?;
        }
        latest
            .map(|record| {
                record
                    .run_id
                    .parse::<RunId>()
                    .map_err(|error| fail(CorruptContextError::saved_run_id(error)))
            })
            .transpose()
    }

    /// Test whether a new chat root of this role has a saved history candidate.
    /// Unlike [`Self::latest_chat_run`], this uses the same names as root
    /// delegation and never substitutes another role or the thread binding.
    /// Delegation still validates the chosen snapshot before accepting input.
    pub fn has_saved_chat_for_role(
        &self,
        thread_id: &str,
        role: Role,
    ) -> Result<bool, storage::StorageError> {
        let Some(store) = self.shared.run_store.get() else {
            return Ok(false);
        };
        Ok(store
            .latest_terminal_chat_for_role(thread_id, role)?
            .is_some())
    }

    /// Start a chat run with the thread's latest terminal context, if one exists.
    /// Current configuration supplies fresh execution authority; only history is reused.
    /// `prompt` must be a new human submission from the host and supplies fresh review
    /// evidence; neither persisted user-role messages nor summaries grant authority.
    ///
    /// # Errors
    /// Rejects unreadable or invalid snapshots rather than silently dropping history.
    pub fn delegate_chat(
        &self,
        thread_id: &str,
        role: Role,
        prompt: String,
        config: RunConfig,
    ) -> Result<RunId, RuntimeError> {
        let _retention_admission = self.retention_admission();
        self.delegate_chat_seeded(thread_id, role, prompt, config, None)
    }

    /// Like [`Self::delegate_chat`], but a thread without saved history starts from
    /// `seed`: another root chat's context truncated at a completed turn.
    /// The source run keeps its execution, questions and saved context unchanged.
    ///
    /// # Errors
    /// Rejects a seed whose boundary or identity no longer matches saved history.
    pub fn delegate_chat_seeded(
        &self,
        thread_id: &str,
        role: Role,
        prompt: String,
        mut config: RunConfig,
        seed: Option<crate::restore::ChatForkSeed>,
    ) -> Result<RunId, RuntimeError> {
        // Held until the root start below is committed: online deletion cannot seal meanwhile.
        let held = self.retention_global_admission();
        let _external = self.external_admission_guard()?;
        let _dispatch = self.dispatch_registration_guard()?;
        // Before any write: the intake shape is judged on the config as submitted (the skill
        // mentions are taken out of it below), and an intake root is never forked.
        intake_start_record(&config, role)?;
        if let Some(intake) = config.purpose.intake_kind()
            && seed.is_some()
        {
            return Err(RuntimeError::Model {
                reason: intake.refusal().into(),
            });
        }
        let deleted = |deleted| RuntimeError::RunRestoreFailed {
            run_id: format!("chat:{thread_id}"),
            reason: RunRestoreFailure::ThreadDeleted(deleted),
        };
        self.deny_deleted_thread(thread_id).map_err(deleted)?;
        if let Some(seed) = &seed {
            self.deny_deleted_run(&seed.source_run_id)
                .map_err(deleted)?;
        }
        if let Some(store) = self.shared.run_store.get() {
            let lane = store.handle.lane_by_thread(thread_id).map_err(|e| {
                RuntimeError::ReviewEvidence {
                    run_id: format!("chat:{thread_id}"),
                    reason: format!("Cannot establish thread scope: {e}"),
                }
            })?;
            if lane.is_some() {
                // A lane has one conversation root, the ledger's: report and close are
                // authorized against it. Input continues that root (`continue_goal`); no
                // role may start a second one here.
                return Err(RuntimeError::RunRestoreFailed {
                    run_id: format!("chat:{thread_id}"),
                    reason: RunRestoreFailure::UnsupportedConfig(
                        "a lane thread is continued at its ledger root, not restarted as a new chat"
                            .into(),
                    ),
                });
            }
        }
        let mentions = std::mem::take(&mut config.skill_mentions);
        if let Some((objective, criteria)) = &config.initial_thread_goal {
            self.validate_new_thread_goal(thread_id, objective, criteria)
                .map_err(|reason| RuntimeError::RunRestoreFailed {
                    run_id: format!("chat:{thread_id}"),
                    reason: RunRestoreFailure::CorruptContext(CorruptContextError::goal_rejected(
                        reason,
                    )),
                })?;
        }
        let name = format!("chat:{}:{thread_id}", role.name());
        let mut restored_source = None;
        let mut route_pins = Vec::new();
        let mut restored = match self.shared.run_store.get() {
            None => None,
            Some(store) => {
                let _guard = store
                    .restore_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let fail = |reason| RuntimeError::RunRestoreFailed {
                    run_id: name.clone(),
                    reason,
                };
                let corrupt =
                    |cause: CorruptContextError| fail(RunRestoreFailure::CorruptContext(cause));
                let record = store
                    .latest_terminal_chat_for_role(thread_id, role)
                    .map_err(|error| corrupt(CorruptContextError::terminal_record_read(error)))?;
                match record {
                    None => match seed.as_ref() {
                        None => None,
                        Some(seed) => {
                            if let Some(source) =
                                store
                                    .restore_record(seed.source_run_id.parse::<RunId>().map_err(
                                        |e| corrupt(CorruptContextError::saved_run_id(e)),
                                    )?)
                                    .map_err(|e| {
                                        corrupt(CorruptContextError::snapshot_bundle_read(e))
                                    })?
                            {
                                let descriptor: RunRestoreDescriptor =
                                    serde_json::from_str(&source.config_json).map_err(|e| {
                                        fail(RunRestoreFailure::from_descriptor_decode(e))
                                    })?;
                                config.lane_scope = config.lane_scope.or(descriptor.lane_scope);
                                config.spawn_credits = descriptor.spawn_credits.clone();
                            }
                            Some(self.fork_seed_history(store, seed, role)?)
                        }
                    },
                    Some(record) => {
                        let source = record
                            .run_id
                            .parse::<RunId>()
                            .map_err(|reason| corrupt(CorruptContextError::saved_run_id(reason)))?;
                        self.ensure_replay_allowed(source)?;
                        self.ensure_no_saved_compaction(source)?;
                        let descriptor: RunRestoreDescriptor =
                            serde_json::from_str(&record.config_json).map_err(|error| {
                                fail(RunRestoreFailure::from_descriptor_decode(error))
                            })?;
                        self.validate_history_restore(&record, &descriptor, &config)?;
                        self.refuse_stopped_sdk_boundary(&record, &name)?;
                        // A new run ID holds no SDK session: its history cannot start one. Judged
                        // before any evidence is written or an ID is registered.
                        let route = super::child_renewal::SdkRoute {
                            category: config.category.as_deref(),
                            preference: config.model_preference.as_ref(),
                            review_basis: config.review_basis.as_ref(),
                            project_root: descriptor
                                .project_root
                                .as_deref()
                                .or(config.project_root.as_deref()),
                        };
                        let new_run = super::child_renewal::SdkContinuation::NewRun;
                        self.refuse_finished_sdk_run(&record, &descriptor, &route, new_run)?;
                        self.refuse_unproven_first_sdk_request(
                            &record,
                            &descriptor,
                            &route,
                            new_run,
                        )?;
                        config.lane_scope = config.lane_scope.or(descriptor.lane_scope);
                        config.spawn_credits = descriptor.spawn_credits.clone();
                        if Role::from_name(&record.role) != Ok(role)
                            || Role::from_name(&descriptor.role) != Ok(role)
                            || record.parent_run_id.is_some()
                            || descriptor.parent_run_id.is_some()
                        {
                            return Err(fail(RunRestoreFailure::UnsupportedConfig(
                                descriptor
                                    .non_restorable_reason
                                    .unwrap_or_else(|| "chat identity".into()),
                            )));
                        }
                        // A continued conversation stays in the project it was started in.
                        if let Some(root) = descriptor.project_root {
                            config.project_root = Some(root);
                        }
                        route_pins = descriptor.route_pins;
                        restored_source =
                            Some(record.run_id.parse::<RunId>().map_err(|reason| {
                                corrupt(CorruptContextError::saved_run_id(reason))
                            })?);
                        let mut restored = RestoredState::for_conversation(&record)?;
                        // The history continues under a new run ID, whose first
                        // snapshot is revision 1; the source's revision is not carried.
                        restored.snapshot_revision =
                            crate::restore::revision::SnapshotRevision::fresh();
                        let receipts = restored.take_lifecycle_receipts();
                        let source = record
                            .run_id
                            .parse::<RunId>()
                            .map_err(|reason| corrupt(CorruptContextError::saved_run_id(reason)))?;
                        if let Some(bundle) = store.restore_bundle(source).map_err(|error| {
                            corrupt(CorruptContextError::snapshot_bundle_read(error))
                        })? {
                            if bundle.record.messages_json == record.messages_json
                                && bundle.record.checkpoints_json == record.checkpoints_json
                            {
                                restored.provenance =
                                    crate::restore::provenance::ConversationProvenance::from_bundle(
                                        &bundle,
                                    );
                                let messages: Vec<providers::Message> =
                                    serde_json::from_str(&record.messages_json).map_err(
                                        |error| corrupt(CorruptContextError::messages_json(error)),
                                    )?;
                                let context_len = messages
                                    .iter()
                                    .filter(|message| message.role != providers::Role::System)
                                    .count();
                                restored.provenance.fork(&bundle, context_len);
                                restored
                                    .provenance
                                    .generated_since(&restored.messages, messages.len());
                            } else {
                                restored.provenance =
                                    crate::restore::provenance::ConversationProvenance::unknown();
                            }
                        }
                        restored.retain_lifecycle_receipts(receipts);
                        // E-in3: no new run, evidence or receipt for a history that ends in an SDK
                        // rejection that was not continued.
                        if crate::sdk_rejection::pending(
                            &restored.messages,
                            crate::sdk_rejection::Extent::Whole,
                        ) {
                            return Err(fail(RunRestoreFailure::UnsupportedConfig(
                                crate::sdk_rejection::CONTINUATION_REFUSED.into(),
                            )));
                        }
                        Some(restored)
                    }
                }
            }
        };
        config.name = Some(name);
        // Expand once, before any evidence or receipt is written; a failure
        // refuses the message whole.
        let host = self.expand_host_prompt(prompt, &mentions, config.project_root.as_deref())?;
        let run_id = self.shared.run_ids.next();
        let prompt_id = Some(
            config
                .initial_prompt_id
                .take()
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| providers::RequestTurnContext::unattributed(false).prompt_id),
        );
        let provenance = restored_source.map_or(HostProvenance::FreshHostSubmission, |run_id| {
            HostProvenance::PersistedHostSubmission { run_id }
        });
        let review =
            if let (Some(source), Some(store)) = (restored_source, self.shared.run_store.get()) {
                // Validate the existing ancestry before extending it with a fresh ID.
                let mut review = self.chat_review_context(store, source)?;
                review.lineage_run_ids.push(run_id.to_string());
                review
            } else {
                crate::escalation_review::ReviewRunContext::empty(&run_id.to_string())
            };
        let kind = if restored_source.is_some() {
            "host_chat"
        } else {
            "initial_prompt"
        };
        let mut row = crate::run_store::evidence_row_with_attachments(
            &review.root_run_id,
            &run_id.to_string(),
            kind,
            &host.typed,
            host.attachments.clone(),
        );
        let pending_reference = self.resolve_pending_reference(
            restored
                .as_ref()
                .and_then(|state| state.pending_reference_id.as_deref()),
        )?;
        if let Some(reference) = &pending_reference {
            reference.annotate(&mut row);
            if let Some(state) = restored.as_mut() {
                state.pending_reference_id = None;
            }
        }
        // RAM-only host submissions have exactly the same validation contract.
        row.validate()
            .map_err(|error| Self::review_error(run_id, error))?;
        // The final shape of the config, judged once more before the input is accepted.
        let start_record = intake_start_record(&config, role)?;
        if let Some(store) = self.shared.run_store.get() {
            let edges = restored_source.map(|source| storage::LineageEdge {
                child_run_id: run_id.to_string(),
                parent_run_id: source.to_string(),
                created_at_ns: crate::run_store::review_time_ns(),
            });
            let consumed = pending_reference
                .as_ref()
                .map(|pending| pending.reference_id.as_str());
            match &prompt_id {
                // The run ID is fixed before spawning, so the receipt is
                // accepted with the prompt's evidence.
                Some(prompt_id) => {
                    let now = crate::run_store::review_time_ns();
                    store
                        .handle
                        .append_host_input_accepted_with_root_start(
                            &held,
                            std::slice::from_ref(&row),
                            edges.as_slice(),
                            consumed,
                            &storage::HostInputReceipt {
                                provenance: storage::HostInputProvenance::User,
                                prompt_id: prompt_id.clone(),
                                run_id: run_id.to_string(),
                                root_run_id: review.root_run_id.clone(),
                                text: host.typed.clone(),
                                status: storage::HostInputStatus::Accepted,
                                reason: None,
                                accepted_at_ns: now,
                                status_at_ns: now,
                                evidence_id: Some(row.id.clone()),
                            },
                            &storage::thread_root_start::ThreadRootStart {
                                run_id: run_id.to_string(),
                                thread_id: thread_id.to_owned(),
                                intake_generation: start_record,
                                created_at_ns: now,
                            },
                        )
                        // The count is reported after the commit, so a refused input says nothing.
                        .map(|skipped| {
                            self.announce_pr_guard_skips(
                                Some(&run_id.to_string()),
                                thread_id,
                                skipped,
                            );
                        })
                }
                None => store
                    .handle
                    .append_review_evidence_with_reference_consumption(
                        std::slice::from_ref(&row),
                        edges.as_slice(),
                        consumed,
                    ),
            }
            .map_err(|error| Self::review_error(run_id, error))?;
        }
        // Accepted: a failure before the run starts drops the prompt.
        let started = self.start_seeded_chat(
            thread_id,
            role,
            host,
            config,
            seed,
            SeededChat {
                run_id,
                provenance,
                review,
                restored,
                restored_source,
                route_pins,
                prompt_id: prompt_id.clone(),
            },
        );
        if started.is_err()
            && let Some(prompt_id) = prompt_id
        {
            self.settle_host_inputs(
                run_id,
                &[storage::HostInputTransition::new(
                    prompt_id,
                    storage::HostInputStatus::Dropped,
                    Some("spawn_failed"),
                )],
            );
        }
        started
    }

    fn start_seeded_chat(
        &self,
        thread_id: &str,
        role: Role,
        host: HostPrompt,
        mut config: RunConfig,
        seed: Option<crate::restore::ChatForkSeed>,
        chat: SeededChat,
    ) -> Result<RunId, RuntimeError> {
        let SeededChat {
            run_id,
            provenance,
            mut review,
            restored,
            restored_source,
            route_pins,
            prompt_id,
        } = chat;
        if let Some(store) = self.shared.run_store.get() {
            // Materialize the committed graph, including depth/unique-root checks.
            // An invalid graph still fails closed before the run is installed.
            review = self.chat_review_context(store, run_id)?;
        } else {
            review.add_user_request_with_skills(
                &run_id.to_string(),
                &host.typed,
                host.attachments.clone(),
            );
        }
        let review_seed = Some(ReviewSeed {
            provenance,
            context: review,
        });
        // The continuation is a new run, so its chain pins move to the new ID, on the model of
        // the project it continues in.
        self.shared
            .model_for(&config)
            .restore_route_pins(&run_id.to_string(), &route_pins);
        if let Some(restored) = &restored {
            self.reserve_restored_shell_handles(run_id, restored)?;
        }
        if let (Some(source), Some(restored)) = (restored_source, restored.as_ref()) {
            self.inherit_user_questions(source, run_id, &restored.messages)
                .map_err(|reason| RuntimeError::RunRestoreFailed {
                    run_id: source.to_string(),
                    reason: RunRestoreFailure::CorruptContext(
                        CorruptContextError::question_inheritance(reason),
                    ),
                })?;
        }
        let continuation = match restored {
            Some(restored) => RunContinuation::Restored(restored),
            None if self.shared.run_store.get().is_some() => {
                RunContinuation::FreshThread(thread_id.to_owned())
            }
            None => RunContinuation::Fresh,
        };
        self.bind_thread_root(thread_id, run_id).map_err(|reason| {
            RuntimeError::RunRestoreFailed {
                run_id: run_id.to_string(),
                reason: RunRestoreFailure::CorruptContext(CorruptContextError::thread_binding(
                    reason,
                )),
            }
        })?;
        crate::thread_lineage::record_chat_root(
            self,
            thread_id,
            run_id,
            role,
            &config,
            seed.as_ref().filter(|_| restored_source.is_none()),
        );
        if let Some((objective, criteria)) = config.initial_thread_goal.take() {
            self.create_thread_goal(thread_id, run_id, objective, criteria)
                .map_err(|reason| RuntimeError::RunRestoreFailed {
                    run_id: run_id.to_string(),
                    reason: RunRestoreFailure::CorruptContext(CorruptContextError::goal_rejected(
                        reason,
                    )),
                })?;
        }
        self.goal_user_input(run_id, &host.typed);
        config.initial_prompt_id = prompt_id;
        if !host.attachments.is_empty() {
            config.prompt_origin = Some(crate::PromptOrigin {
                typed: host.typed.clone(),
                skills: host
                    .attachments
                    .iter()
                    .map(|attachment| attachment.name.clone())
                    .collect(),
            });
        }
        let started = self.spawn_run_with_handoff(
            run_id,
            None,
            role,
            host.prompt,
            config,
            continuation,
            review_seed,
        );
        // The first Send of a conversation is the owner using it, as every later one is (it is
        // recorded with the receipt of the input): this core has seen the owner use this root.
        self.candidate_owner_acted(thread_id, run_id);
        Ok(started)
    }

    pub(super) fn chat_review_context(
        &self,
        store: &crate::RunStore,
        run_id: RunId,
    ) -> Result<crate::escalation_review::ReviewRunContext, RuntimeError> {
        let mut runs = self
            .shared
            .review_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ancestors = store
            .review_lineage_ancestors(&run_id.to_string())
            .map_err(|error| Self::review_error(run_id, error))?;
        if let Some(review) = runs.get(&run_id) {
            if review.stamp().synced
                && review.lineage_run_ids.len() == ancestors.len() + 1
                && ancestors
                    .iter()
                    .all(|id| review.lineage_run_ids.contains(id))
            {
                return Ok(review.clone());
            }
            let review = self.materialize_review_locked(store, run_id, &mut runs)?;
            runs.insert(run_id, review.clone());
            return Ok(review);
        }
        // Legacy chat history can resume without authority; trusted send cannot.
        let id = run_id.to_string();
        if store
            .review_lineage_ancestors(&id)
            .map_err(|error| Self::review_error(run_id, error))?
            .is_empty()
            && store
                .review_evidence_for_lineage(std::slice::from_ref(&id))
                .map_err(|error| Self::review_error(run_id, error))?
                .is_empty()
        {
            let review = crate::escalation_review::ReviewRunContext::empty(&id);
            runs.insert(run_id, review.clone());
            return Ok(review);
        }
        let review = self.materialize_review_locked(store, run_id, &mut runs)?;
        // Publish under the materialization fence, before provider admission can
        // await. Host answers must reach this exact Arc even before run install.
        runs.insert(run_id, review.clone());
        Ok(review)
    }

    /// Read-only check shared with seed application. This neither claims the
    /// source snapshot nor admits a run.
    pub fn validate_chat_fork_seed(
        &self,
        seed: &crate::restore::ChatForkSeed,
        role: Role,
    ) -> Result<(), RuntimeError> {
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| RuntimeError::RunRestoreFailed {
                run_id: seed.source_run_id.clone(),
                reason: RunRestoreFailure::StorageNotConfigured,
            })?;
        self.fork_seed_history(store, seed, role).map(|_| ())
    }

    fn fork_seed_history(
        &self,
        store: &crate::run_store::RunStore,
        seed: &crate::restore::ChatForkSeed,
        role: Role,
    ) -> Result<RestoredState, RuntimeError> {
        let fail = |reason| RuntimeError::RunRestoreFailed {
            run_id: seed.source_run_id.clone(),
            reason,
        };
        self.deny_deleted_run(&seed.source_run_id)
            .map_err(|deleted| fail(RunRestoreFailure::ThreadDeleted(deleted)))?;

        let source = seed.source_run_id.parse::<RunId>().map_err(|error| {
            fail(RunRestoreFailure::CorruptContext(
                CorruptContextError::saved_run_id(error),
            ))
        })?;
        let record = store
            .restore_record(source)
            .map_err(|error| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::snapshot_bundle_read(error),
                ))
            })?
            .ok_or_else(|| fail(RunRestoreFailure::MissingContext))?;
        if Role::from_name(&record.role) != Ok(role) {
            return Err(fail(RunRestoreFailure::UnsupportedConfig(
                "fork_seed: chat role differs from the source conversation".into(),
            )));
        }
        let source_descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json)
            .map_err(|error| fail(RunRestoreFailure::from_descriptor_decode(error)))?;
        if source_descriptor.discord_intake.is_some() {
            return Err(fail(RunRestoreFailure::UnsupportedConfig(
                crate::discord_intake::REFUSED.into(),
            )));
        }
        if source_descriptor.github_intake.is_some() {
            return Err(fail(RunRestoreFailure::UnsupportedConfig(
                crate::github_intake::REFUSED.into(),
            )));
        }
        // A history the SDK backend answered in is not handed to another backend (ADR 0048, K12), and
        // the SDK takes no existing history. What counts is whether an SDK response is inside the
        // forked part, not which backends the run was pinned to.
        if crate::compose::backend::sdk_profile_in_saved_history(
            &seed.source_run_id,
            &source_descriptor.route_pins,
            seed.context_len,
        )?
        .is_some()
        {
            // A fixed sentence: nothing configured or read from a record is shown.
            return Err(RuntimeError::Model {
                reason: format!(
                    "the conversation of run {} was answered by the Claude Agent SDK backend; its history cannot be forked into a new run. Continue the original run or start a new conversation",
                    seed.source_run_id
                ),
            });
        }
        let mut restored = RestoredState::for_fork_seed(&record, seed.context_len)?;
        let bundle = store
            .restore_bundle(source)
            .map_err(|error| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::snapshot_bundle_read(error),
                ))
            })?
            .ok_or_else(|| fail(RunRestoreFailure::MissingContext))?;
        let receipts = restored.take_lifecycle_receipts();
        if bundle.record.messages_json == record.messages_json
            && bundle.record.checkpoints_json == record.checkpoints_json
        {
            restored.provenance =
                crate::restore::provenance::ConversationProvenance::from_bundle(&bundle);
            restored.provenance.fork(&bundle, seed.context_len as usize);
        }
        restored.retain_lifecycle_receipts(receipts);
        Ok(restored)
    }
}

/// What the tests see of the confirmations handed to the provider: one entry per hand-over, by
/// run (run IDs are unique, so tests running side by side never see each other's).
#[cfg(test)]
pub(crate) mod stop_confirmation_observer {
    use std::sync::{Mutex, PoisonError};

    static SEEN: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

    pub(super) fn record(run: crate::RunId, refusal: u64) {
        SEEN.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((run.to_string(), refusal));
    }

    pub(crate) fn seen(run: crate::RunId) -> Vec<u64> {
        let run = run.to_string();
        SEEN.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(seen, _)| *seen == run)
            .map(|(_, refusal)| *refusal)
            .collect()
    }
}
