//! Batch-aware wait checkpointing. No external operation is replayed here.
#[cfg(test)]
mod legacy_fixtures_tests;
#[cfg(test)]
mod replay_exit_tests;
#[cfg(test)]
mod tests;
use super::LoopState;
use crate::quiesce::{
    DurableWait, DurableWaitMode, ObservedGeneration, SafePointOutcome, WaitContinuation, WaitKind,
    WaitPayload,
};
use providers::ContentBlock;
use std::collections::HashSet;

/// Whether the sealed waits of a restarted run are ones whose end the host summarizes (5a, 5b):
/// the `wait` tool's, on runs or on events, and a foreground `delegate` wave, which ends with the
/// results of the children it already holds. A reply wait (its tool is retired and ends in an
/// error result), a wait with no recorded payload and no wait at all are not.
fn summarizes_restart(waits: &[DurableWait]) -> bool {
    !waits.is_empty()
        && waits.iter().all(|wait| {
            matches!(
                wait.continuation
                    .payload
                    .as_ref()
                    .map(|payload| &payload.kind),
                Some(WaitKind::Runs | WaitKind::Events | WaitKind::Delegates { .. })
            )
        })
}

/// What the user can do about a restart summary that was refused because the old session's stop
/// is not confirmed (the provider tags that refusal). A root conversation can confirm the stop
/// with Continue (ContinueChat, pressed with an empty composer) once its processes are gone, but only in this core and only for the refusal
/// just shown; a refusal made while a record could not be read cannot be confirmed that way, and
/// says so itself. A child is continued from its parent.
fn stop_refusal_guidance(error: &str, root: bool) -> &'static str {
    use providers::provider::claude_agent_sdk::{STOP_UNCONFIRMED_TAG, STOP_UNREADABLE_TAG};
    if !root {
        return if error.contains(STOP_UNCONFIRMED_TAG) || error.contains(STOP_UNREADABLE_TAG) {
            " This run is a child: continue it from its parent conversation once the old session's processes have stopped."
        } else {
            ""
        };
    }
    if error.contains(STOP_UNREADABLE_TAG) {
        ""
    } else if error.contains(STOP_UNCONFIRMED_TAG) {
        " If they have, press Continue (with an empty composer) on this conversation to confirm it; the confirmation is used once, for this refusal. It is valid only inside this core: after a core restart the confirmation and this recovery point are lost, and a later Continue may be refused for the ordinary reason; the history stays in the host record."
    } else {
        ""
    }
}

impl LoopState {
    pub(crate) fn take_foreground_completion(
        &mut self,
        child: crate::RunId,
    ) -> Option<crate::runtime::ForegroundCompletion> {
        let index = self
            .foreground_completions
            .iter()
            .position(|(run, _)| *run == child)?;
        Some(self.foreground_completions.remove(index).1)
    }

    fn pending_waits(&self) -> Result<Vec<DurableWait>, String> {
        let runtime = self.runtime().ok_or("runtime disappeared")?;
        let results: HashSet<_> = self
            .context
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|b| match b {
                ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
                _ => None,
            })
            .collect();
        let mut waits = Vec::new();
        let mut position = 0;
        for block in self.context.messages.iter().flat_map(|m| &m.content) {
            let ContentBlock::ToolUse { id, name, input } = block else {
                continue;
            };
            let index = position;
            position += 1;
            if results.contains(id.as_str()) {
                continue;
            }
            // A restored wait already carries its original deadline and projection.
            if let Some(wait) = self.recovery_waits.iter().find(|w| &w.tool_call_id == id) {
                waits.push(wait.clone());
                continue;
            }
            let (targets, mode, legacy_result, consume_mailbox, kind) = match name.as_str() {
                "wait" => {
                    let (targets, mode, legacy) = crate::restore::waiting::wait_targets(input)?;
                    if targets.is_empty() {
                        let targets = runtime
                            .wait_runs(self.task.run_id, &[])?
                            .into_iter()
                            .map(|r| r.id)
                            .collect();
                        (targets, mode, legacy, true, WaitKind::Events)
                    } else {
                        (targets, mode, legacy, true, WaitKind::Runs)
                    }
                }
                "delegate"
                    if self
                        .delegate_wait_calls
                        .iter()
                        .any(|c| &c.tool_call_id == id) =>
                {
                    let calls = self.delegate_wait_calls.clone();
                    (
                        calls.iter().map(|c| c.child).collect(),
                        DurableWaitMode::All,
                        false,
                        false,
                        WaitKind::Delegates { calls },
                    )
                }
                _ => {
                    return Err(
                        "unfinished batch contains an unconfirmed or unexecuted non-wait tool"
                            .into(),
                    );
                }
            };
            let mut completions = Vec::new();
            for source in runtime.wait_runs(self.task.run_id, &targets)? {
                if source.parent {
                    continue;
                }
                if let Some(notice) = source.notice
                    && notice.observed()
                {
                    completions.push(ObservedGeneration {
                        id: source.id.to_string(),
                        generation: notice.generation,
                    });
                }
            }
            let question_generation = *runtime.shared.question_version.borrow();
            let mut questions: Vec<_> = self
                .reported_questions
                .iter()
                .map(|id| ObservedGeneration {
                    id: id.clone(),
                    generation: question_generation,
                })
                .collect();
            questions.sort_by(|a, b| a.id.cmp(&b.id));
            let mut answers: Vec<_> = self
                .delivered_answer_ids()
                .into_iter()
                .map(|id| ObservedGeneration {
                    id,
                    generation: question_generation,
                })
                .collect();
            answers.sort_by(|a, b| a.id.cmp(&b.id));
            waits.push(DurableWait {
                requester: self.task.run_id,
                targets,
                mode,
                tool_call_id: id.clone(),
                completions,
                questions,
                answers,
                continuation: WaitContinuation {
                    tool_name: name.clone(),
                    legacy_result,
                    consume_mailbox,
                    payload: Some(WaitPayload {
                        position: index,
                        input: input.clone(),
                        kind,
                    }),
                },
            });
        }
        crate::restore::waiting::validate_wait_messages(
            self.task.run_id,
            &self.context.messages,
            &waits,
        )?;
        Ok(waits)
    }

    /// Called only while an observation future is alive. A failed proof parks
    /// fail-closed; it never returns a successful safety acknowledgement.
    pub(crate) async fn quiesce_tools_waiting(&mut self) -> SafePointOutcome {
        let Some(runtime) = self.runtime() else {
            return SafePointOutcome::Continue;
        };
        // Retirement is not an ACK. An unprovable batch still has to leave its
        // observer without recording a result or waiting for an external event.
        if self.interrupted().is_none() && runtime.clean_retiring() {
            self.clean_retired = true;
            return SafePointOutcome::Exit;
        }
        if runtime.shared.quiesce.running() {
            return SafePointOutcome::Continue;
        }
        match self.pending_waits() {
            Ok(waits) => self.recovery_waits = waits,
            Err(_) => {
                // Keep the original observation future live. An unfinished batch
                // may resolve normally, but is not evidence for a restart ACK.
                runtime.shared.quiesce.block(
                    self.task.run_id,
                    &self.task.publication.incarnation(),
                    crate::quiesce::RestartBlockerKind::UnfinishedToolBatch,
                );
                return SafePointOutcome::Continue;
            }
        }
        self.park_at_safe_point(crate::checkpoint::CheckpointBoundary::ToolsWaiting)
            .await
    }

    pub(super) async fn resume_recovery_waits(&mut self) -> bool {
        // Only the `wait` tool's waits and a foreground `delegate` wave are summarized (5a, 5b).
        // A reply wait is left to the refusal that holds without a summary.
        let summarizable = summarizes_restart(&self.recovery_waits);
        let waited: Vec<String> = self
            .recovery_waits
            .iter()
            .map(|wait| wait.tool_call_id.clone())
            .collect();
        while let Some(wait) = self.recovery_waits.first().cloned() {
            let Some(runtime) = self.runtime() else {
                self.finish_error("runtime disappeared".into());
                return false;
            };
            self.reported_questions
                .extend(wait.questions.iter().map(|g| g.id.clone()));
            self.meta_call_id = Some(wait.tool_call_id.clone());
            // The same rule as for a live wait. A `delegate` wave before it has presented its
            // results by now, so the wait is judged when it is next.
            let refused = if wait.continuation.tool_name == "wait" {
                super::wait_refusal::failed_delivery_before(
                    &self.context.messages,
                    &wait.tool_call_id,
                )
            } else {
                None
            };
            let results = match refused {
                Some((call, failed)) => vec![(
                    wait.tool_call_id.clone(),
                    crate::meta::error(super::wait_refusal::refusal(&call, &failed)),
                )],
                None => Box::pin(crate::meta::resume_wait(self, &runtime, &wait)).await,
            };
            if self.clean_retired || results.iter().any(|(_, dispatch)| dispatch.ends_run_loop()) {
                return false;
            }
            self.meta_call_id = None;
            for (id, dispatch) in results {
                self.ledger_meta_completed(&wait.continuation.tool_name, &id, &dispatch);
                let result = dispatch.result;
                dispatch
                    .observations
                    .present_result(self, id.clone(), result);
                self.recovery_waits.retain(|w| w.tool_call_id != id);
                self.publish_message_count();
            }
            if let Some(kind) = self.interrupted() {
                self.finish_interrupted(kind);
                return false;
            }
        }
        // A finished run that its user continues has no tool wait: its history is replaced once,
        // by the host summary that starts the run's new session, before its first request.
        if self.sdk_finished.is_some() {
            return self.summarize_finished_run().await;
        }
        if !summarizable {
            return self.summarize_unreadable_restore().await;
        }
        // A compaction that committed over the batch this wait belongs to has its own boundary
        // open: B is sent from that checkpoint once the wait's result is in (the host draws the
        // column then). A second summary would be refused by the session that waits for B.
        if self.context.holds_boundary_over_batch_of(&waited) {
            return true;
        }
        self.summarize_sealed_restart().await
    }

    /// A run restarted idle (no tool wait) whose saved SDK record cannot be resumed in place
    /// because its transcript copy is truly missing, another SDK, Claude Code or Node wrote it, or
    /// the copy cannot be trusted (unreadable, a lost tail, other content or other opaque blocks;
    /// an extended copy stays refused), or because it stopped at a safe point after a tool batch
    /// that finished on the host and was never returned to the SDK session (5c-U): the history is
    /// replaced once by a host checkpoint and a new session takes the run over before its next
    /// request (ADR 0048 b2 3b). Nothing is sent here and no call is dispatched. Any other
    /// judgement is left to the request, exactly as without this step.
    ///
    /// A restored run that no restart activated and nothing else declared for (no restored
    /// catalog evidence, no compaction mark) takes the same summary for the finished batch its
    /// user's wake (or, for a child, its parent's send) proved unreturned, when the catalog is
    /// unchanged (and again, on the next such wake, after that summary was refused for the old
    /// session's stop), or when its saved session was started with another tool catalog and that
    /// is the only thing that differs (4).
    ///
    /// A summary that cannot be made leaves the history as it was and ends the run with the
    /// reason; the run is not continued on a record that cannot be resumed.
    async fn summarize_unreadable_restore(&mut self) -> bool {
        // A run re-entered after its sealed wait's summary was refused for its old session's stop:
        // its wait has ended and its results are on the host, so only the sealed summary is left.
        if self.sdk_boundary.held_sealed_restart().is_some() {
            return self.summarize_sealed_restart().await;
        }
        let (restart, what) = if let Some(restart) = self.sdk_boundary.completed_restart() {
            (restart, "completed tool batch")
        } else if let Some(restart) = self.sdk_boundary.lone_restart() {
            (vec![restart], "saved session")
        } else if self.resumed && self.sdk_boundary.is_empty() {
            // (4) A restored run that nothing declared for: its saved session may have been started
            // with another tool catalog. The history is replaced only if the provider says that is
            // the one thing that differs; a boundary that stopped the session, a question that
            // fails and any other judgement are left to the request, as without this step.
            if crate::compaction::sdk_stopped::stopping_reason(self).is_some() {
                return true;
            }
            let probe = providers::sdk_boundary::BoundaryFact::Unactivated {
                restart: providers::sdk_boundary::RestartFact {
                    new_build: self.runtime().and_then(|runtime| runtime.running_build()),
                    ..Default::default()
                },
                evidence: None,
            };
            // A finished batch its user's wake proved unreturned is asked about first; a record
            // that is not that case goes on to the catalog's question.
            let unreturned = match self.unactivated_batch.take() {
                Some(batch) => {
                    let facts = [probe.clone(), batch.clone()];
                    match crate::compaction::probe_unactivated_finding(self, &facts).await {
                        Ok(Some(_)) => Some(batch),
                        Ok(None) => None,
                        Err(error) => {
                            tracing::debug!(run = %self.task.run_id, %error, "no batch summary for the restored run");
                            None
                        }
                    }
                }
                None => None,
            };
            if let Some(batch) = unreturned {
                (
                    vec![self.unactivated_restore_fact(), batch],
                    "completed tool batch",
                )
            } else {
                match crate::compaction::probe_unactivated_finding(
                    self,
                    std::slice::from_ref(&probe),
                )
                .await
                {
                    Ok(Some(_)) => (
                        vec![self.unactivated_restore_fact()],
                        "session started with another tool catalog",
                    ),
                    Ok(None) => return true,
                    Err(error) => {
                        tracing::debug!(run = %self.task.run_id, %error, "no catalog summary for the restored run");
                        return true;
                    }
                }
            }
        } else if self.resumed && self.sdk_boundary.held_batch_only() {
            // The retry of a refused batch summary: the hold of this core carries the batch, and
            // the provider holds the retry to the record the refusal verified.
            if self.sdk_wake == crate::sdk_entry::Wake::Other
                || crate::compaction::sdk_stopped::stopping_reason(self).is_some()
            {
                return true;
            }
            let Some(batch) = self.sdk_boundary.take_held_batch() else {
                return true;
            };
            (
                vec![self.unactivated_restore_fact(), batch],
                "completed tool batch",
            )
        } else {
            return true;
        };
        // A boundary that stopped the session and was never committed is completed as that
        // boundary: a restart's summary would replace the history a second time.
        if let Some(reason) = crate::compaction::sdk_stopped::stopping_reason(self) {
            self.finish_error(reason);
            return false;
        }
        let error = loop {
            match crate::compaction::compact_restart_found(self, restart.clone()).await {
                Ok(_) => return true,
                Err(error) => {
                    if self.clean_retired {
                        return false;
                    }
                    if matches!(
                        error,
                        crate::compaction::CompactionError::Runtime(
                            crate::RuntimeError::ResidentWithdrawn
                        )
                    ) {
                        // The summary left the line for a resident place for a quiesce, before
                        // anything was prepared: acknowledge, and queue again if it is cancelled.
                        if !self
                            .quiesce_safe_point(
                                crate::checkpoint::CheckpointBoundary::BeforeModelRequest,
                            )
                            .await
                        {
                            return false;
                        }
                        continue;
                    }
                    break error;
                }
            }
        };
        if let Some(kind) = self.interrupted() {
            self.finish_interrupted(kind);
        } else if let crate::compaction::CompactionError::UnattendedSpent(reason) = error {
            self.finish_error(reason);
        } else {
            self.finish_error(format!(
                "{} cannot continue on the Claude Agent SDK backend after its restart: the summary that replaces its {what} was refused ({error}).{} Its history stays recorded on the host and no tool was run again.",
                self.task.run_id,
                stop_refusal_guidance(&error.to_string(), self.task.parent.is_none())
            ));
        }
        false
    }

    /// The host summary that continues a finished SDK run in a new session, before its first
    /// request (ADR 0048, host summary boundary of a finished run). It does not ask the general
    /// judgement of a stopped boundary: the run holds the pending record of its own accepted
    /// continuation, which that judgement refuses for everyone else, and only the provider's stage
    /// (which judges the old session's stop and turns the record into a started boundary) decides.
    /// Nothing is sent here and no call is dispatched.
    ///
    /// A summary that cannot be made leaves the history as it was and ends the run with the
    /// reason, the input staying in its history. For a lane root that a lane input woke, that
    /// input is received first.
    async fn summarize_finished_run(&mut self) -> bool {
        use crate::sdk_finished as finished;
        let Some(plan) = self.sdk_finished.take() else {
            return true;
        };
        let run = self.task.run_id.to_string();
        let lane = plan.lane == finished::LaneAccept::OnReceipt;
        if lane && !self.accept_finished_lane_input(plan).await {
            return false;
        }
        let held = match plan.redo {
            None => matches!(
                providers::provider::claude_agent_sdk::pending_of(&run),
                Ok(Some(_))
            ),
            Some(_) => matches!(
                providers::provider::claude_agent_sdk::staged_of(&run),
                Ok(Some(staged)) if !staged.redone
            ),
        };
        if !held {
            let reason = finished::inconsistent(
                "the record of its continuation is not the one this request goes on over",
            );
            self.refuse_finished_continuation(lane, &reason.clone(), reason);
            return false;
        }
        let checkpoint_end = self
            .context
            .latest_checkpoint()
            .map(|checkpoint| checkpoint.range.1);
        if !finished::delivers_input(&self.context.messages, checkpoint_end, &plan) {
            let reason = finished::no_input_follows(&run);
            self.refuse_finished_continuation(lane, &reason.clone(), reason);
            return false;
        }
        // A redo summarizes only the history the started boundary's record proves, and says so
        // before anything is summarized, launched or written.
        if let Some(redo) = plan.redo
            && let Err(why) = finished::verify_redo(&self.context, &run, redo)
        {
            self.finish_error(finished::refused_redo(&run, &why, false));
            return false;
        }
        let error = loop {
            match crate::compaction::compact_finished(self, plan).await {
                Ok(_) => return true,
                Err(error) => {
                    if self.clean_retired {
                        return false;
                    }
                    if matches!(
                        error,
                        crate::compaction::CompactionError::Runtime(
                            crate::RuntimeError::ResidentWithdrawn
                        )
                    ) {
                        if !self
                            .quiesce_safe_point(
                                crate::checkpoint::CheckpointBoundary::BeforeModelRequest,
                            )
                            .await
                        {
                            return false;
                        }
                        continue;
                    }
                    break error;
                }
            }
        };
        if let Some(kind) = self.interrupted() {
            self.finish_interrupted(kind);
            return false;
        }
        let (shown, reason) = match error {
            crate::compaction::CompactionError::Finished(reason)
            | crate::compaction::CompactionError::UnattendedSpent(reason) => {
                (reason.clone(), reason)
            }
            other if self.task.parent.is_some() => {
                let shown = other.to_string();
                let reason = finished::refused_child_summary(
                    &run,
                    &shown,
                    stop_refusal_guidance(&shown, false),
                );
                (shown, reason)
            }
            other => {
                let shown = other.to_string();
                let unconfirmed =
                    shown.contains(providers::provider::claude_agent_sdk::STOP_UNCONFIRMED_TAG);
                let reason = match plan.redo {
                    Some(_) => finished::refused_redo(&run, &shown, unconfirmed),
                    None => finished::refused_summary(
                        &run,
                        &shown,
                        stop_refusal_guidance(&shown, true),
                        unconfirmed,
                    ),
                };
                (shown, reason)
            }
        };
        self.refuse_finished_continuation(lane, &shown, reason);
        false
    }

    /// Ends a finished run whose continuation was refused because of `error`, with `reason`.
    /// For a lane input (`lane`), which has been received by now, the run and its lead are told
    /// that it was and what to do about it.
    fn refuse_finished_continuation(&mut self, lane: bool, error: &str, reason: String) {
        use crate::sdk_finished as finished;
        if !lane {
            self.finish_error(reason);
            return;
        }
        self.lane_failure = Some(finished::LaneContinuationFailure::classify(true, error));
        self.finish_error(finished::refused_lane_input(
            &self.task.run_id.to_string(),
            error,
            stop_refusal_guidance(error, true),
        ));
    }

    /// Receives the lane input that woke this finished lane root, completes the run's pending
    /// mark with it and proves the receipt. Nothing has been sent when it fails.
    async fn accept_finished_lane_input(
        &mut self,
        plan: crate::sdk_finished::FinishedPlan,
    ) -> bool {
        use crate::sdk_finished as finished;
        let run = self.task.run_id.to_string();
        #[cfg(feature = "recovery-test-support")]
        if let Some(runtime) = self.runtime() {
            runtime
                .finished_lane_probe(
                    self.task.run_id,
                    crate::lane_delivery::FinishedLaneBoundary::FinishedLaneRestored,
                )
                .await;
        }
        let Some(input) = self.receive_finished_lane_input() else {
            self.lane_failure = Some(finished::LaneContinuationFailure::NotReceived);
            self.finish_error(finished::lane_input_not_received(&run));
            return false;
        };
        if let Err(detail) = self.complete_lane_mark(&input, plan) {
            let reason = finished::inconsistent(&detail);
            self.refuse_finished_continuation(true, &reason.clone(), reason);
            return false;
        }
        #[cfg(feature = "recovery-test-support")]
        if let Some(runtime) = self.runtime() {
            runtime
                .finished_lane_probe(
                    self.task.run_id,
                    crate::lane_delivery::FinishedLaneBoundary::FinishedLaneReceived,
                )
                .await;
        }
        true
    }

    /// Records the received lane `input` as the accepted input of the run's continuation, and
    /// checks that its receipt and its place in the history are what the mark says.
    fn complete_lane_mark(
        &self,
        input: &providers::provider::claude_agent_sdk::AcceptedInput,
        plan: crate::sdk_finished::FinishedPlan,
    ) -> Result<(), String> {
        use crate::sdk_finished as finished;
        let run = self.task.run_id.to_string();
        providers::provider::claude_agent_sdk::accept_input(
            &run,
            input.clone(),
            plan.unknown,
            plan.completed,
        )?;
        let (Some(runtime), Some(thread)) = (self.runtime(), self.thread_id.as_deref()) else {
            return Err("the run has no thread to prove its lane input on".to_owned());
        };
        let carry = finished::carry_start(
            &self.context.messages,
            self.context
                .latest_checkpoint()
                .map(|checkpoint| checkpoint.range.1),
            plan.completed,
        );
        let raw_from = finished::raw_from(&self.context.messages, carry);
        let received = runtime
            .lane_input_proven(&run, thread, input)
            .map_err(|error| format!("its lane receipt cannot be read: {error}"))?;
        if !received || !finished::input_in_place(&self.context.messages, input, raw_from) {
            return Err("its received lane input cannot be proved".to_owned());
        }
        Ok(())
    }

    /// A run restarted out of a sealed tool wait whose session was the SDK's: the wait has ended
    /// and every original result is recorded, once, above. The session that held the wait is
    /// gone, so the history is replaced by one host checkpoint and a new session takes the run
    /// over before the request that follows (ADR 0048 b2 5a). Nothing is sent here, and no call
    /// of the batch is dispatched again.
    ///
    /// A summary that cannot be made leaves the history as it was and ends the run with the
    /// reason; the run is not continued on a session that cannot hold the wait's results.
    async fn summarize_sealed_restart(&mut self) -> bool {
        let Some(restart) = self.sdk_boundary.sealed_restart() else {
            return true;
        };
        if let Some(reason) = crate::compaction::sdk_stopped::stopping_reason(self) {
            self.finish_error(reason);
            return false;
        }
        let error = loop {
            match crate::compaction::compact_sealed_restart(self, restart.clone()).await {
                Ok(_) => return true,
                Err(error) => {
                    if self.clean_retired {
                        return false;
                    }
                    if matches!(
                        error,
                        crate::compaction::CompactionError::Runtime(
                            crate::RuntimeError::ResidentWithdrawn
                        )
                    ) {
                        if !self
                            .quiesce_safe_point(
                                crate::checkpoint::CheckpointBoundary::BeforeModelRequest,
                            )
                            .await
                        {
                            return false;
                        }
                        continue;
                    }
                    break error;
                }
            }
        };
        if let Some(kind) = self.interrupted() {
            self.finish_interrupted(kind);
        } else if let crate::compaction::CompactionError::UnattendedSpent(reason) = error {
            self.finish_error(reason);
        } else {
            self.finish_error(format!(
                "{} cannot continue on the Claude Agent SDK backend after its restart: the summary of its sealed tool wait was refused ({error}).{} Its tool results stay recorded on the host and no tool was run again.",
                self.task.run_id,
                stop_refusal_guidance(&error.to_string(), self.task.parent.is_none())
            ));
        }
        false
    }
}
