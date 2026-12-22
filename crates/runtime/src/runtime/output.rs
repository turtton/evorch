#[cfg(test)]
mod attachment_tests;
#[cfg(test)]
#[path = "output/final_review_tests.rs"]
mod final_review_tests;
pub(super) mod idle;
#[path = "output/idle/adoption.rs"]
mod input_adoption;

use serde::Serialize;

use super::saved_children::SavedChildObservation;
use super::{
    AgentRunPhase, AgentRuntime, RunId, RunRegistry, admission::Admission, lock_runs, unknown_run,
};
use crate::RuntimeError;
use crate::output_attachments::{self, OutputKind, Snapshot, Source};

#[derive(Serialize)]
pub(crate) struct RunOutput {
    #[serde(skip)]
    pub(crate) completion_notice: Option<std::sync::Arc<crate::mailbox::CompletionNotice>>,
    run_id: String,
    phase: Option<AgentRunPhase>,
    status: OutputStatus,
    output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_generation: Option<u64>,
    reason: Option<String>,
    /// For a finished direct child: whether a message continues it with its
    /// saved context, which is preferable to delegating the same work again.
    #[serde(skip_serializing_if = "Option::is_none")]
    continuable: Option<bool>,
    /// Why a finished direct child cannot be continued.
    #[serde(skip_serializing_if = "Option::is_none")]
    continuation_blocked: Option<String>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum OutputStatus {
    StillRunning,
    Waiting,
    TurnCompleted,
    Completed,
    Cancelled,
    Stopped,
    Failed,
    SavedNotRestored,
}

/// The completed output of a run as the host reads it
/// ([`AgentRuntime::host_completed_output`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCompletedOutput {
    /// The run is `Done`: its final result, when it has one.
    Finished(Option<String>),
    /// The run waits after a completed interactive turn: that turn's output.
    TurnCompleted(Option<String>),
    /// The run has no completed output now: it still runs, waits for something
    /// other than the user, or ended without finishing.
    NotCompleted(AgentRunPhase),
}

/// A live interactive turn is distinct from a terminal run incarnation.
pub(super) struct IdleTurn {
    output: Option<String>,
    pub(super) attachable: bool,
    pub(in crate::runtime) notice: std::sync::Arc<crate::mailbox::CompletionNotice>,
}

pub(crate) struct CompletedTurn {
    pub(crate) output: Option<String>,
    pub(crate) observed: bool,
}

impl AgentRuntime {
    /// Supply the registry output independently of the assistant-reference
    /// writer so tests can exercise the completion boundary's own checks.
    #[cfg(any(test, feature = "recovery-test-support"))]
    #[doc(hidden)]
    pub fn seed_terminal_output_for_test(&self, run_id: RunId, output: String) {
        let mut runs = lock_runs(&self.shared.runs);
        let run = runs.get_mut(&run_id).expect("registered terminal fixture");
        assert!(matches!(
            *run.phase_rx.borrow(),
            AgentRunPhase::Running | AgentRunPhase::Done
        ));
        run.result_rx = tokio::sync::watch::channel(Some(output)).1;
    }

    /// The reason the registry holds for `run`'s current wait, whatever its phase is.
    #[cfg(test)]
    pub(crate) fn waiting_observation_for_test(
        &self,
        run: RunId,
    ) -> Option<crate::WaitingObservation> {
        lock_runs(&self.shared.runs).get(&run)?.waiting
    }

    pub(crate) fn observe_queued_message(&self, queued: &crate::mailbox::QueuedMessage) {
        use crate::mailbox::completion::MessageOrigin;
        match &queued.origin {
            MessageOrigin::Explicit => {}
            MessageOrigin::CompletionNotice(notice) => self.observe_completion(notice),
            MessageOrigin::QuestionNotice(notice) => self.observe_questions([notice.id.clone()]),
        }
    }

    /// Publish a nonterminal phase and its optional idle output atomically.
    /// Only successful interactive turn boundaries supply a completed turn;
    /// question waits, nested waits and escalation waits must not synthesize one.
    pub(crate) fn publish_live_phase(
        &self,
        run: RunId,
        event: event_bus::LifecycleEvent,
        completed_turn: Option<CompletedTurn>,
        phase_tx: &tokio::sync::watch::Sender<AgentRunPhase>,
        release_adopted: impl FnOnce(),
    ) {
        let event_bus::LifecycleEvent::AgentRunStateChanged { to, waiting, .. } = &event else {
            return;
        };
        let observed = waiting
            .as_ref()
            .and_then(crate::run::WaitingObservation::from_cause);
        let mut runs = lock_runs(&self.shared.runs);
        // Releasing this turn's adopted inputs and publishing its replacement
        // boundary are one registry operation. New sends use this same lock.
        phase_tx.send_replace(*to);
        release_adopted();
        if let Some(entry) = runs.get_mut(&run) {
            // Every live transition replaces the observation with the new phase's own cause,
            // so a later wait or a resumed run never shows an earlier wait's reason.
            entry.waiting = (*to == AgentRunPhase::Waiting)
                .then_some(observed)
                .flatten();
            let input = entry.user_inbox.status();
            let attachable = input.pending == 0
                && !input.next_turn_requested
                && entry.inbox_tx.capacity() == entry.inbox_tx.max_capacity()
                && !entry.mailbox.has_interrupting_message()
                // Read after the queues: a dequeue must first hold adoption.
                && !entry.user_inbox.adopting();
            entry.idle_turn = completed_turn.map(|turn| {
                let notice = crate::mailbox::CompletionNotice::new(
                    entry.parent,
                    run,
                    self.shared
                        .next_completion_generation
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                );
                if turn.observed {
                    notice.observe();
                }
                IdleTurn {
                    output: turn.output,
                    attachable,
                    notice,
                }
            });
            if entry.idle_turn.is_some() {
                self.shared
                    .turn_version
                    .send_modify(|version| *version += 1);
            }
        }
        let became_running = *to == AgentRunPhase::Running;
        self.shared
            .turn_version
            .send_modify(|v| *v = v.wrapping_add(1));
        self.shared.bus.emit(event_bus::Event::new(event));
        drop(runs);
        if became_running {
            self.schedule_question_recovery(run);
        }
    }

    /// Only output actually returned by a model-facing tool acknowledges a receipt.
    /// The snapshot's receipt, not today's registry entry, fixes the generation.
    pub(crate) fn observe_completion(&self, notice: &crate::mailbox::CompletionNotice) {
        let Some(recipient) = notice.recipient else {
            return;
        };
        let runs = lock_runs(&self.shared.runs);
        tracing::trace!(%recipient, child = %notice.child, generation = notice.generation, "child output observed");
        notice.observe();
        if let Some(entry) = runs.get(&recipient) {
            entry.mailbox.discard_observed_completions();
        }
        let mut held = self
            .shared
            .held_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(queue) = held.get_mut(&recipient) {
            queue.retain(|message| !message.observed());
        }
    }

    /// Live phase and terminal reason of a registered run, with no relation check.
    /// Only for runs whose conversation the caller is already authorized to read
    /// (ADR 0041 thread tools); `run_output` keeps its parent/child rule.
    pub(crate) fn live_run_status(&self, run: RunId) -> Option<(AgentRunPhase, Option<String>)> {
        let runs = lock_runs(&self.shared.runs);
        let entry = runs.get(&run)?;
        Some((*entry.phase_rx.borrow(), entry.terminal_reason.clone()))
    }

    /// What the registry holds as `run`'s completed output, for the host that
    /// started the run (an evaluation replay). Phase and body are read together
    /// under the registry lock, so a wait on a question, a tool or an approval is
    /// never mistaken for a completed turn. Nothing is acknowledged, no state
    /// changes and no body is processed under the lock beyond one copy.
    pub fn host_completed_output(&self, run: RunId) -> Option<HostCompletedOutput> {
        let runs = lock_runs(&self.shared.runs);
        let entry = runs.get(&run)?;
        Some(with_output(entry, |phase, status, output| match status {
            OutputStatus::Completed => HostCompletedOutput::Finished(output.map(str::to_owned)),
            OutputStatus::TurnCompleted => {
                HostCompletedOutput::TurnCompleted(output.map(str::to_owned))
            }
            _ => HostCompletedOutput::NotCompleted(phase),
        }))
    }

    pub(crate) fn run_output(
        &self,
        caller: RunId,
        target: RunId,
    ) -> Result<RunOutput, RuntimeError> {
        let admissions = self
            .shared
            .admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runs = lock_runs(&self.shared.runs);
        let caller_entry = runs.get(&caller).ok_or_else(|| unknown_run(caller))?;
        let Some(entry) = runs.get(&target) else {
            if let Some(admission) = admissions.get(&target).map(Admission::snapshot) {
                if caller == target || admission.parent != Some(caller) {
                    return Err(unknown_run(target));
                }
                let (phase, status, reason) = match admission.result {
                    None => (AgentRunPhase::Pending, OutputStatus::StillRunning, None),
                    Some(Err(RuntimeError::RunTerminated { .. })) => (
                        AgentRunPhase::Error,
                        OutputStatus::Cancelled,
                        Some("cancelled".into()),
                    ),
                    Some(Err(error)) => (
                        AgentRunPhase::Error,
                        OutputStatus::Failed,
                        Some(error.to_string()),
                    ),
                    Some(Ok(())) => return Err(unknown_run(target)),
                };
                return Ok(RunOutput {
                    completion_notice: None,
                    run_id: target.to_string(),
                    phase: Some(phase),
                    status,
                    output: None,
                    output_ref: None,
                    output_bytes: None,
                    turn_generation: None,
                    reason,
                    continuable: None,
                    continuation_blocked: None,
                });
            }
            let saved = runs
                .saved_child(self, caller, target)
                .ok_or_else(|| unknown_run(target))?;
            let phase = saved.phase;
            let status = saved.status();
            let output = saved.body.clone();
            let mut reason = saved.reason.clone();
            let flagged_refusal = saved
                .replay_revoked
                .then(|| storage::resume_intent::REPLAY_SECRET_REASON.to_owned())
                .or_else(|| {
                    saved
                        .cancelled
                        .then(|| event_bus::CANCELLED_REASON.to_owned())
                })
                .or_else(|| {
                    reason
                        .as_ref()
                        .filter(|reason| reason.as_str() == "snapshot_consumed")
                        .cloned()
                });
            drop(runs);
            drop(admissions);
            let availability = flagged_refusal.map_or_else(
                || self.saved_child_continuation_availability(caller, target),
                Err,
            );
            if phase.is_none()
                && availability.is_ok()
                && let Some(reason) = reason.as_mut()
            {
                reason.push_str("。親の send でこの run を再開できます。");
            }
            let metadata = output
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .map(|text| {
                    (
                        output_attachments::output_ref(target, OutputKind::Completed, text),
                        text.len(),
                    )
                });
            return Ok(RunOutput {
                completion_notice: None,
                run_id: target.to_string(),
                phase,
                status,
                output,
                reason,
                output_ref: metadata.as_ref().map(|m| m.0.clone()),
                output_bytes: metadata.map(|m| m.1),
                turn_generation: None,
                continuable: Some(availability.is_ok()),
                continuation_blocked: availability.err(),
            });
        };
        if caller == target || (caller_entry.parent != Some(target) && entry.parent != Some(caller))
        {
            return Err(RuntimeError::MessageDenied {
                sender: caller,
                recipient: target,
                detail: "run_output requires distinct directly related parent/child runs".into(),
            });
        }
        // Terminal publication holds this same lock, so phase, reason and output agree.
        let (phase, status, output) = with_output(entry, |phase, status, output| {
            (phase, status, output.map(str::to_owned))
        });
        let reason = matches!(phase, AgentRunPhase::Stopped | AgentRunPhase::Error)
            .then(|| entry.terminal_reason.clone())
            .flatten();
        let kind = (entry.parent == Some(caller))
            .then(|| attachment_kind(entry, status))
            .flatten();
        let finished_child = entry.parent == Some(caller)
            && matches!(
                phase,
                AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
            );
        let turn_generation = entry
            .idle_turn
            .as_ref()
            .filter(|_| phase == AgentRunPhase::Waiting)
            .map(|turn| turn.notice.generation);
        let completion_notice = if finished_child {
            Some(entry.completion_notice.clone())
        } else if entry.parent == Some(caller) && phase == AgentRunPhase::Waiting {
            entry.idle_turn.as_ref().map(|turn| turn.notice.clone())
        } else {
            None
        };
        // Saved state is read without holding the runs lock.
        drop(runs);
        drop(admissions);
        let metadata = kind
            .zip(output.as_deref())
            .filter(|(_, output)| !output.trim().is_empty())
            .map(|(kind, output)| {
                (
                    output_attachments::output_ref(target, kind, output),
                    output.len(),
                )
            });
        let availability = finished_child.then(|| self.continuation_availability(caller, target));
        Ok(RunOutput {
            completion_notice,
            run_id: target.to_string(),
            phase: Some(phase),
            status,
            output,
            output_ref: metadata.as_ref().map(|m| m.0.clone()),
            output_bytes: metadata.map(|m| m.1),
            turn_generation,
            reason,
            continuable: availability.as_ref().map(Result::is_ok),
            continuation_blocked: availability.and_then(Result::err),
        })
    }
}

/// Borrow the canonical output under the registry lock. Consumers decide whether
/// to copy; the attachment path checks raw byte limits before any body allocation.
fn with_output<T>(
    entry: &super::RunEntry,
    f: impl FnOnce(AgentRunPhase, OutputStatus, Option<&str>) -> T,
) -> T {
    let phase = *entry.phase_rx.borrow();
    match phase {
        AgentRunPhase::Done => f(
            phase,
            OutputStatus::Completed,
            entry.result_rx.borrow().as_deref(),
        ),
        AgentRunPhase::Waiting => match &entry.idle_turn {
            Some(turn) => f(phase, OutputStatus::TurnCompleted, turn.output.as_deref()),
            None => f(phase, OutputStatus::Waiting, None),
        },
        AgentRunPhase::Stopped => f(phase, OutputStatus::Stopped, None),
        AgentRunPhase::Error => f(
            phase,
            if entry.terminal_reason.as_deref() == Some("cancelled") {
                OutputStatus::Cancelled
            } else {
                OutputStatus::Failed
            },
            None,
        ),
        AgentRunPhase::Pending | AgentRunPhase::Running => {
            f(phase, OutputStatus::StillRunning, None)
        }
    }
}

/// The state of a delegated child's plan leaf, from what its parent can observe of the run:
/// the same phase and status the parent reads through `run_output`, and the parent's
/// `needs_user_input` (a blocking question of the unfinished child is unanswered) as blocked.
pub(crate) fn plan_status(
    entry: &super::RunEntry,
    needs_user_input: bool,
) -> event_bus::PlanTaskStatus {
    use event_bus::PlanTaskStatus;
    with_output(entry, |phase, status, _| match status {
        OutputStatus::StillRunning | OutputStatus::Waiting | OutputStatus::TurnCompleted
            if needs_user_input =>
        {
            PlanTaskStatus::Blocked
        }
        OutputStatus::StillRunning if phase == AgentRunPhase::Pending => PlanTaskStatus::Pending,
        OutputStatus::StillRunning | OutputStatus::Waiting => PlanTaskStatus::InProgress,
        OutputStatus::TurnCompleted | OutputStatus::Completed => PlanTaskStatus::Completed,
        OutputStatus::Cancelled | OutputStatus::Stopped => PlanTaskStatus::Interrupted,
        OutputStatus::Failed | OutputStatus::SavedNotRestored => PlanTaskStatus::Blocked,
    })
}

/// Whether the child ended without finishing its work: the states `plan_status` shows as
/// `interrupted`, and a failure, which it shows as `blocked` like a question the user has to
/// answer. The plan reminder reads this next to `plan_status` so that the two cannot drift.
pub(crate) fn plan_ended(entry: &super::RunEntry) -> bool {
    with_output(entry, |_, status, _| {
        matches!(
            status,
            OutputStatus::Cancelled | OutputStatus::Stopped | OutputStatus::Failed
        )
    })
}

fn attachment_kind(entry: &super::RunEntry, status: OutputStatus) -> Option<OutputKind> {
    match status {
        OutputStatus::Completed => Some(OutputKind::Completed),
        // New input invalidates the old turn before Running is published. Retain
        // run_output's existing output/ACK semantics, but offer no stale reference.
        OutputStatus::TurnCompleted
            if entry.idle_turn.as_ref().is_some_and(|turn| turn.attachable) =>
        {
            Some(OutputKind::TurnCompleted)
        }
        _ => None,
    }
}

enum DirectOutputSource<'a> {
    Entry(&'a super::RunEntry),
    PendingAdmission,
    Saved(&'a SavedChildObservation),
}

impl SavedChildObservation {
    fn status(&self) -> OutputStatus {
        match self.phase {
            None => OutputStatus::SavedNotRestored,
            Some(AgentRunPhase::Done) => OutputStatus::Completed,
            Some(AgentRunPhase::Stopped) => OutputStatus::Stopped,
            Some(_) if self.cancelled => OutputStatus::Cancelled,
            Some(_) => OutputStatus::Failed,
        }
    }
}

impl DirectOutputSource<'_> {
    fn with_attachment<T>(
        &self,
        f: impl FnOnce(OutputStatus, Option<OutputKind>, Option<&str>) -> T,
    ) -> T {
        match self {
            Self::Entry(entry) => with_output(entry, |_, status, body| {
                f(status, attachment_kind(entry, status), body)
            }),
            Self::PendingAdmission => f(OutputStatus::StillRunning, None, None),
            Self::Saved(child) => {
                let status = child.status();
                f(
                    status,
                    matches!(status, OutputStatus::Completed).then_some(OutputKind::Completed),
                    child.body.as_deref(),
                )
            }
        }
    }
}

fn direct_output_source<'a>(
    runtime: &AgentRuntime,
    runs: &'a RunRegistry,
    admissions: &'a std::collections::HashMap<RunId, Admission>,
    caller: RunId,
    target: RunId,
) -> Option<DirectOutputSource<'a>> {
    if caller == target || !runs.contains_key(&caller) {
        return None;
    }
    if let Some(entry) = runs.get(&target) {
        return (entry.parent == Some(caller)).then_some(DirectOutputSource::Entry(entry));
    }
    if let Some(admission) = admissions.get(&target) {
        let current = admission.snapshot();
        return (current.parent == Some(caller) && current.result.is_none())
            .then_some(DirectOutputSource::PendingAdmission);
    }
    runs.saved_child(runtime, caller, target)
        .map(DirectOutputSource::Saved)
}

impl AgentRuntime {
    /// Use the attachment relation and readiness boundary, without borrowing the output body beyond the lock.
    pub(crate) fn final_review_basis(
        &self,
        caller: RunId,
        worker: RunId,
        caller_config: &crate::RunConfig,
    ) -> Result<crate::ReviewBasis, String> {
        let category = {
            let admissions = self
                .shared
                .admissions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let runs = lock_runs(&self.shared.runs);
            let source = direct_output_source(self, &runs, &admissions, caller, worker).ok_or(
                "review_source_denied: review_of requires a registered direct Worker child",
            )?;
            let (category, eligible) = match &source {
                DirectOutputSource::Entry(entry) => (
                    &entry.config.category,
                    is_implementation_worker(
                        entry.role,
                        entry.config.purpose,
                        entry.config.conversation,
                        entry.config.category.as_deref(),
                    ),
                ),
                DirectOutputSource::Saved(child) => (
                    &child.category,
                    child.implementation_worker
                        && is_implementation_worker(
                            child.role,
                            crate::RunPurpose::General,
                            false,
                            child.category.as_deref(),
                        ),
                ),
                DirectOutputSource::PendingAdmission => {
                    return Err("review_source_not_ready: Worker admission is pending".into());
                }
            };
            if !eligible {
                return Err(
                    "review_source_not_worker: review_of requires an implementation Worker".into(),
                );
            }
            source.with_attachment(|status, kind, output| {
                if matches!(
                    status,
                    OutputStatus::Stopped | OutputStatus::Cancelled | OutputStatus::Failed
                ) {
                    return Err("review_source_unsuccessful: Worker did not complete successfully");
                }
                if kind.is_none() {
                    return Err("review_source_not_ready: Worker has no current completed turn");
                }
                if output.is_none_or(|body| body.trim().is_empty()) {
                    return Err("review_source_output_missing: Worker has no nonblank output");
                }
                Ok(category.clone())
            })?
        };
        let candidates = self
            .shared
            .model_for(caller_config)
            .review_models(category.as_deref())
            .map_err(|e| e.to_string())?;
        if let Some(overlap) = &candidates.overlap {
            self.shared
                .bus
                .emit(event_bus::Event::new(event_bus::DiagnosticEvent {
                    source: "agent_runtime".into(),
                    severity: event_bus::DiagnosticSeverity::Warning,
                    code: event_bus::event::diagnostic_codes::REVIEW_ROUTE_OVERLAP.into(),
                    detail: format!(
                        "Final-review route `{}` ({}, from agents.{}) is also in the effective \
                     chain of Worker {worker}; the configured review candidates are used as \
                     written, so the review may not be independent.",
                        overlap.route,
                        overlap.category.as_deref().unwrap_or("base"),
                        overlap.address,
                    ),
                    run_id: Some(caller.to_string()),
                    thread_id: None,
                    call_id: None,
                }));
        }
        Ok(crate::ReviewBasis {
            worker,
            models: candidates.models,
        })
    }

    /// The registered final Reviewers of this run's parent, with the completed output the
    /// verdict line is read from. Only this process's `RunRegistry.entries` are consulted, under
    /// the registry locks and with bounded copies: no saved child, pending admission, restored
    /// endpoint, await or I/O. `None` when the relation, provenance or a size limit fails.
    pub(crate) fn final_review_candidates(
        &self,
        caller: RunId,
    ) -> Option<crate::escalation_review::final_reviews::FinalReviewCandidates> {
        use crate::escalation_review::final_reviews::{
            CANDIDATE_LIMIT, FinalReviewCandidates, FinalReviewSource, OUTPUT_LIMIT, TOTAL_LIMIT,
        };
        // Registration's lock order is admissions -> runs, never the reverse.
        let _admissions = self
            .shared
            .admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runs = lock_runs(&self.shared.runs);
        let caller_entry = runs.get(&caller)?;
        if caller_entry.role != agents::Role::Worker {
            return None;
        }
        let parent = caller_entry.parent?;
        if !runs.contains_key(&parent) {
            return None;
        }
        let thread = caller_entry.review_thread.clone()?;
        let mut sources = Vec::new();
        for (id, entry) in runs.iter() {
            if entry.parent != Some(parent)
                || entry.review_thread.as_deref() != Some(thread.as_str())
                || entry.role != agents::Role::Reviewer
                || entry.config.category.is_some()
            {
                continue;
            }
            let Some(basis) = &entry.config.review_basis else {
                continue;
            };
            let Some(worker) = runs.get(&basis.worker) else {
                continue;
            };
            if worker.parent != Some(parent)
                || worker.review_thread.as_deref() != Some(thread.as_str())
                || !is_implementation_worker(
                    worker.role,
                    worker.config.purpose,
                    worker.config.conversation,
                    worker.config.category.as_deref(),
                )
            {
                continue;
            }
            // From here the registered Reviewer is a candidate: an unknown completion or a
            // missing provenance leaves the target unknown, so no approval is taken from the rest.
            if !entry.review_source_current || !worker.review_source_current {
                return None;
            }
            if sources.len() == CANDIDATE_LIMIT {
                return None;
            }
            // Only the bounded length is read under the lock; a blank or unreadable output
            // fails the verdict-line parse after the lock is released.
            let (kind, generation, bytes) = with_output(entry, |_, status, output| {
                let kind = attachment_kind(entry, status)?;
                let output = output?;
                let generation = match status {
                    OutputStatus::Completed => entry.completion_notice.generation,
                    OutputStatus::TurnCompleted => entry
                        .idle_turn
                        .as_ref()
                        .map(|turn| turn.notice.generation)?,
                    _ => return None,
                };
                Some((kind, generation, output.len()))
            })?;
            if bytes > OUTPUT_LIMIT {
                return None;
            }
            let total: usize = sources
                .iter()
                .map(|source: &FinalReviewSource| source.output.len())
                .sum::<usize>()
                + bytes;
            if total > TOTAL_LIMIT {
                return None;
            }
            let output = with_output(entry, |_, _, output| output.map(str::to_owned))?;
            sources.push(FinalReviewSource {
                reviewer: *id,
                worker: basis.worker,
                basis: basis.clone(),
                kind,
                generation,
                output,
            });
        }
        Some(FinalReviewCandidates {
            parent,
            thread,
            sources,
        })
    }

    /// The comparison value of the final-review set that would be presented now for the same
    /// target. `None` when the candidates cannot be read or the selection no longer yields the
    /// same set.
    pub(crate) fn final_review_watch(
        &self,
        caller: RunId,
        expected: &crate::escalation_review::FinalReviewsWatch,
    ) -> Option<crate::escalation_review::FinalReviewsWatch> {
        let candidates = self.final_review_candidates(caller)?;
        if candidates.parent != expected.parent || candidates.thread != expected.thread {
            return None;
        }
        crate::escalation_review::final_reviews::select(
            candidates.parent,
            &candidates.thread,
            &expected.target,
            candidates.sources,
        )
        .map(|set| set.watch)
    }

    /// No storage/continuation enrichment, restoration, wake, ACK or progress.
    pub(crate) fn output_attachment_snapshots(
        &self,
        caller: RunId,
        sources: &[Source],
    ) -> Result<Vec<Snapshot>, String> {
        // Registration's lock order is admissions -> runs, never the reverse.
        let admissions = self
            .shared
            .admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runs = lock_runs(&self.shared.runs);
        // Check every relation before inspecting phase or content; denied sources
        // (including nonexistent, self, parent and non-live children) look alike.
        let authorized = sources
            .iter()
            .enumerate()
            .map(|(index, source)| {
                direct_output_source(self, &runs, &admissions, caller, source.run).ok_or_else(
                    || output_attachments::source_error("attachment_source_denied", index),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut total = 0;
        let mut kinds = Vec::with_capacity(sources.len());
        // First pass validates all sizes before copying ANY bodies.
        for (index, source) in authorized.iter().enumerate() {
            let (kind, bytes) = source.with_attachment(|status, kind, output| {
                if matches!(
                    status,
                    OutputStatus::Stopped | OutputStatus::Cancelled | OutputStatus::Failed
                ) {
                    return Err(output_attachments::source_error(
                        "attachment_source_unsuccessful",
                        index,
                    ));
                }
                let kind = kind.ok_or_else(|| {
                    output_attachments::source_error("attachment_source_not_ready", index)
                })?;
                let output = output
                    .filter(|output| !output.trim().is_empty())
                    .ok_or_else(|| {
                        output_attachments::source_error("attachment_output_missing", index)
                    })?;
                if output.len() > output_attachments::MAX_OUTPUT_BYTES {
                    return Err(output_attachments::too_large(
                        Some(index),
                        "output",
                        output.len(),
                        output_attachments::MAX_OUTPUT_BYTES,
                    ));
                }
                Ok((kind, output.len()))
            })?;
            kinds.push(kind);
            total += bytes;
            if total > output_attachments::MAX_TOTAL_BYTES {
                return Err(output_attachments::too_large(
                    Some(index),
                    "total_output",
                    total,
                    output_attachments::MAX_TOTAL_BYTES,
                ));
            }
        }
        Ok(sources
            .iter()
            .zip(kinds)
            .zip(authorized)
            .map(|((source, kind), authorized)| {
                authorized.with_attachment(|_, _, output| Snapshot {
                    run: source.run,
                    kind,
                    output: output.expect("validated under same lock").into(),
                })
            })
            .collect())
    }
}

/// Live and saved review sources share the same trusted configuration predicate.
pub(crate) fn is_implementation_worker(
    role: agents::Role,
    purpose: crate::RunPurpose,
    conversation: bool,
    category: Option<&str>,
) -> bool {
    role == agents::Role::Worker
        && purpose == crate::RunPurpose::General
        && !conversation
        && category.is_none_or(config::agent_categories::is_public_worker_category)
}
