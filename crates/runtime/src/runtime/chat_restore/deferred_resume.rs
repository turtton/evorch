use super::*;
use crate::runtime::cancellation::{PendingChatResume, SpawnIntent, current_execution};

/// A host observation of one execution and its immutable incarnation. The watch
/// cursor is sealed: a later Stop/Cancel (even the same value) invalidates it.
#[derive(Clone)]
pub struct ChatResumeObservation {
    run: RunId,
    // Pending observations live on the execution; do not create a self-cycle.
    execution: Option<Weak<ExecutionControl>>,
    interrupt: Option<watch::Receiver<RunInterrupt>>,
    graceful_stop: bool,
    cancelled: bool,
    cancellation_generation: Option<Arc<()>>,
    /// The number of the refusal of an unconfirmed stop the run held when the host observed it
    /// (see `providers::provider::claude_agent_sdk::current_refusal`). Fixed here, with the
    /// observation, so that a refusal that comes after it is never the one a user confirmed.
    refusal: Option<u64>,
    /// The host marked this resume as the user's explicit confirmation of the refusal it shows.
    confirms_stop: bool,
}
impl ChatResumeObservation {
    /// Whether graceful Stop was recorded when this observation was captured.
    pub fn graceful_stop_requested(&self) -> bool {
        self.graceful_stop
    }
    /// Marks this observation as an explicit Continue (ContinueChat), which the user made to confirm the
    /// stop of the refusal observed with it. A wake, a lane's resume, an activation and a plain
    /// message are never marked.
    #[must_use]
    pub fn confirming_stop(mut self) -> Self {
        self.confirms_stop = true;
        self
    }
    /// Whether the host marked this observation as a confirmation of an unconfirmed stop.
    pub fn confirms_stop(&self) -> bool {
        self.confirms_stop
    }
    /// The refusal number observed with this observation, if any.
    pub fn observed_refusal(&self) -> Option<u64> {
        self.refusal
    }
    fn is_current(
        &self,
        current: Option<&Arc<ExecutionControl>>,
        intent: Option<&SpawnIntent>,
    ) -> bool {
        let same = match (&self.execution, current) {
            (None, None) => true,
            (Some(observed), Some(current)) => observed
                .upgrade()
                .is_some_and(|observed| Arc::ptr_eq(&observed, current)),
            _ => false,
        };
        let same_generation = match (&self.cancellation_generation, intent) {
            (None, None) => true,
            (Some(observed), Some(current)) => {
                Arc::ptr_eq(observed, &current.cancellation_generation)
            }
            _ => false,
        };
        same && same_generation
            && self
                .interrupt
                .as_ref()
                .is_none_or(|rx| !rx.has_changed().unwrap_or(true))
            && (self.cancelled
                || (!intent.is_some_and(|i| i.cancelled) && current.is_none_or(|e| !e.cancelled())))
    }
}

enum ResumeFenceSource {
    Observed,
    Deferred,
}

pub(in crate::runtime) struct ResumeFence {
    source: ResumeFenceSource,
    observation: ChatResumeObservation,
    valid: Arc<AtomicBool>,
}
impl ResumeFence {
    pub(super) fn observed(observation: ChatResumeObservation) -> Self {
        Self {
            source: ResumeFenceSource::Observed,
            observation,
            valid: Arc::new(AtomicBool::new(true)),
        }
    }
    pub(super) fn is_deferred(&self) -> bool {
        matches!(self.source, ResumeFenceSource::Deferred)
    }

    /// The user's Continue with an empty composer, deferred or not.
    pub(super) fn confirms_stop(&self) -> bool {
        self.observation.confirms_stop
    }

    /// The user's own Continue with an empty composer, not a resume that was deferred.
    pub(super) fn confirms_explicitly(&self) -> bool {
        self.observation.confirms_stop && !self.is_deferred()
    }

    /// The refusal number this resume confirms: the one observed with it, and only if the host
    /// marked it as an explicit confirmation. Deferred resumes carry both the same way.
    pub(super) fn confirmed_refusal(&self) -> Option<u64> {
        self.observation
            .confirms_stop
            .then_some(self.observation.refusal)
            .flatten()
    }

    pub(in crate::runtime) fn is_current(
        &self,
        execution: Option<&Arc<ExecutionControl>>,
        intent: Option<&SpawnIntent>,
    ) -> bool {
        self.valid.load(Ordering::Acquire) && self.observation.is_current(execution, intent)
    }
}

impl AgentRuntime {
    /// Capture the host's decision boundary; not permission to restore. A fresh
    /// observation after terminal Cancel can authorize a new explicit action.
    pub fn observe_chat_resume(&self, run: RunId) -> ChatResumeObservation {
        // Before any runtime lock: a leaf table of the provider that nothing is held under.
        let refusal = providers::provider::claude_agent_sdk::current_refusal(&run.to_string());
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
        let execution = current_execution(run, &intents, &admissions, &runs);
        let interrupt = execution.as_ref().map(|e| e.cancel_tx.subscribe());
        let graceful_stop = interrupt
            .as_ref()
            .is_some_and(|rx| matches!(*rx.borrow(), RunInterrupt::Stop));
        let cancelled = execution.as_ref().is_some_and(|e| e.cancelled());
        ChatResumeObservation {
            run,
            execution: execution.map(|execution| Arc::downgrade(&execution)),
            interrupt,
            graceful_stop,
            cancelled,
            cancellation_generation: intents
                .get(&run)
                .map(|i| Arc::clone(&i.cancellation_generation)),
            refusal,
            confirms_stop: false,
        }
    }

    pub(super) fn defer_chat_resume(
        &self,
        run: RunId,
        authority: &RunConfig,
        observation: &ChatResumeObservation,
    ) -> Result<bool, RuntimeError> {
        let stop_gate = self.stop_restore_gate(run);
        let _stop_guard = stop_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Same I -> A -> R order as cancellation/registration. Acceptance and its
        // durable evidence refer to exactly the execution observed by the host.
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
        let current = current_execution(run, &intents, &admissions, &runs);
        if observation.run != run || !observation.is_current(current.as_ref(), intents.get(&run)) {
            return Err(RuntimeError::RunTerminated {
                run_id: run.to_string(),
            });
        }
        let Some(entry) = runs.get(&run) else {
            return Ok(false);
        };
        if !matches!(
            *entry.phase_rx.borrow(),
            AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
        ) {
            return Ok(false);
        }
        if entry.execution.cancelled()
            || matches!(*entry.execution.cancel_tx.borrow(), RunInterrupt::Cancel)
        {
            return Err(RuntimeError::RunTerminated {
                run_id: run.to_string(),
            });
        }
        if !matches!(*entry.execution.cancel_tx.borrow(), RunInterrupt::Stop) {
            return Ok(false);
        }
        self.shared
            .quiesce
            .update(
                run,
                &entry.execution.publication().incarnation(),
                self.shared.run_store.get(),
                |intent| intent.resume_requested = true,
            )
            .map_err(|reason| RuntimeError::Model {
                reason: format!("durable intent: {reason}"),
            })?;
        let mut pending = entry
            .execution
            .pending_resume
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending = pending.get_or_insert_with(|| PendingChatResume {
            authority: None,
            observation: observation.clone(),
            valid: Arc::new(AtomicBool::new(true)),
        });
        pending.authority = Some(authority.clone());
        pending.observation = observation.clone();
        Ok(true)
    }

    /// Accepted before the restart gate closed; unlike a rejected manual command,
    /// this continuation must survive cancellation of the restart attempt.
    pub(crate) fn accepted_chat_resumes(&self) -> std::collections::BTreeMap<RunId, String> {
        lock_runs(&self.shared.runs)
            .iter()
            .filter(|(_, entry)| entry.execution.has_accepted_resume())
            .map(|(run, entry)| (*run, entry.execution.publication().incarnation()))
            .collect()
    }

    /// Called only after shutdown closed the manual launch gate.
    pub(crate) fn discard_accepted_chat_resumes(&self) -> Result<(), RuntimeError> {
        for run in self.accepted_chat_resumes().into_keys() {
            // Reuse the terminal lease, observation invalidation and durable
            // resume_requested reset of an explicit Stop, including settled runs.
            self.stop(run, crate::StopScope::SelfOnly)?;
        }
        Ok(())
    }

    /// The caller holds manual_launch_gate, after the durable resume grant.
    pub(crate) fn replay_accepted_chat_resumes(&self) {
        for run in self.accepted_chat_resumes().into_keys() {
            self.resume_deferred_chat_with_gate(run);
        }
    }

    pub(in crate::runtime) fn resume_deferred_chat(&self, run: RunId) {
        let _manual = self
            .shared
            .quiesce
            .manual_launch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.resume_deferred_chat_with_gate(run);
    }

    fn resume_deferred_chat_with_gate(&self, run: RunId) {
        if self.require_manual_resume_open().is_err() {
            return;
        }
        let deferred = {
            let intents = self
                .shared
                .spawn_intents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let runs = lock_runs(&self.shared.runs);
            let Some(entry) = runs.get(&run) else {
                return;
            };
            if !matches!(
                *entry.phase_rx.borrow(),
                AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
            ) {
                return;
            }
            let mut pending = entry
                .execution
                .pending_resume
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.as_mut().and_then(|pending| {
                if !pending.valid.load(Ordering::Acquire)
                    || !pending
                        .observation
                        .is_current(Some(&entry.execution), intents.get(&run))
                {
                    return None;
                }
                pending.authority.take().map(|authority| {
                    (
                        authority,
                        ResumeFence {
                            source: ResumeFenceSource::Deferred,
                            observation: pending.observation.clone(),
                            valid: pending.valid.clone(),
                        },
                    )
                })
            })
        };
        // Never wait for restore/StopGate while R is held. The sealed observation
        // bridges this handoff; all validation/admission/commit runs under StopGate.
        let Some((authority, fence)) = deferred else {
            return;
        };
        if let Err(error) = self.resume_chat_fenced(run, authority, Some(fence)) {
            self.deferred_resume_diagnostic(run, &error.to_string());
        }
    }

    pub(in crate::runtime) fn deferred_resume_diagnostic(&self, run: RunId, detail: &str) {
        self.shared
            .bus
            .emit(event_bus::Event::new(event_bus::DiagnosticEvent {
                source: "runtime".into(),
                severity: event_bus::DiagnosticSeverity::Error,
                code: event_bus::event::diagnostic_codes::CHAT_RESUME_FAILED.into(),
                detail: detail.into(),
                run_id: Some(run.to_string()),
                thread_id: self.goal_thread(run),
                call_id: None,
            }));
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ChatContinuation, user_origin, wake_of};
    use super::*;
    use crate::ModelPreferenceUpdate::Keep;
    use crate::sdk_entry::Wake;
    use std::path::{Path, PathBuf};

    fn observation(confirms_stop: bool) -> ChatResumeObservation {
        ChatResumeObservation {
            run: RunId::new(1),
            execution: None,
            interrupt: None,
            graceful_stop: false,
            cancelled: false,
            cancellation_generation: None,
            refusal: None,
            confirms_stop,
        }
    }

    // Given: every kind of continuation, with no resume fence, an unmarked observation, the
    //        user's explicit Continue, and the same Continue deferred until a graceful Stop ended
    // When: the restore classifies who woke the run
    // Then: only a message and the explicit, not deferred Continue are the user's wake
    #[test]
    fn only_a_message_or_the_users_own_continue_is_a_human_wake() {
        let observed = |confirms| ResumeFence::observed(observation(confirms));
        let deferred = |confirms| ResumeFence {
            source: ResumeFenceSource::Deferred,
            observation: observation(confirms),
            valid: Arc::new(AtomicBool::new(true)),
        };
        let fences = [
            None,
            Some(observed(false)),
            Some(observed(true)),
            Some(deferred(false)),
            Some(deferred(true)),
        ];
        let followup = ChatContinuation::Followup("go on".into(), Keep);
        let retained = ChatContinuation::Retained {
            incarnation: "incarnation".into(),
            archive_revision: 1,
            input: Some(("go on".into(), Keep)),
        };
        let classify = |continuation: &ChatContinuation| {
            fences
                .iter()
                .map(|fence| wake_of(continuation, fence.as_ref()) == Wake::Human)
                .collect::<Vec<_>>()
        };

        assert_eq!(classify(&followup), [true; 5]);
        assert_eq!(
            classify(&ChatContinuation::Resume),
            [false, false, true, false, false]
        );
        assert_eq!(classify(&ChatContinuation::Wake), [false; 5]);
        assert_eq!(classify(&retained), [false; 5]);
    }

    // Given: every kind of continuation with each resume fence
    // When: the restore asks whether the run's user started it, for the recovery allowance
    // Then: a message, a retained wait's wake with or without input and a Continue, deferred or
    //       not, are the user's; a runtime wake and a resume with no mark are not
    #[test]
    fn the_allowance_counts_every_way_its_user_starts_a_run() {
        let observed = |confirms| ResumeFence::observed(observation(confirms));
        let deferred = |confirms| ResumeFence {
            source: ResumeFenceSource::Deferred,
            observation: observation(confirms),
            valid: Arc::new(AtomicBool::new(true)),
        };
        let fences = [
            None,
            Some(observed(false)),
            Some(observed(true)),
            Some(deferred(false)),
            Some(deferred(true)),
        ];
        let retained = |input| ChatContinuation::Retained {
            incarnation: "incarnation".into(),
            archive_revision: 1,
            input,
        };
        let classify = |continuation: &ChatContinuation| {
            fences
                .iter()
                .map(|fence| user_origin(continuation, fence.as_ref()))
                .collect::<Vec<_>>()
        };

        for by_user in [
            ChatContinuation::Followup("go on".into(), Keep),
            retained(Some(("go on".into(), Keep))),
            retained(None),
        ] {
            assert_eq!(classify(&by_user), [true; 5]);
        }
        assert_eq!(
            classify(&ChatContinuation::Resume),
            [false, false, true, false, true]
        );
        assert_eq!(classify(&ChatContinuation::Wake), [false; 5]);
    }

    fn production_sources(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if name != "tests" {
                    production_sources(&path, out);
                }
            } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
                out.push(path);
            }
        }
    }

    // Given: the production sources of every crate
    // When: they are searched for the mark that makes a Continue the user's explicit one
    // Then: only the host's Continue command sets it, so no other path can pass as the user
    #[test]
    fn only_the_hosts_continue_command_marks_a_resume_as_the_users() {
        let crates =
            Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("the crates directory")
                .to_path_buf();
        let mut files = Vec::new();
        for member in std::fs::read_dir(&crates).unwrap().flatten() {
            let source = member.path().join("src");
            if source.is_dir() {
                production_sources(&source, &mut files);
            }
        }
        let mark = concat!(".confirming_", "stop()");
        let mut callers: Vec<_> = files
            .iter()
            .filter(|path| std::fs::read_to_string(path).unwrap().contains(mark))
            .map(|path| path.strip_prefix(&crates).unwrap().to_path_buf())
            .collect();
        callers.sort();

        assert_eq!(
            callers,
            [PathBuf::from("workbench-host/src/commands/chat.rs")]
        );
    }
}
