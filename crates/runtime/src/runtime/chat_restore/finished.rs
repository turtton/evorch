//! The restore of a finished SDK run that its user (a root, or a lane root's lead) or its
//! parent (a child) continues: what is proved from the saved record, and what is recorded
//! durably, before the host writes anything for the input.

use super::*;
use crate::lane_delivery::LaneWakeTarget;
use crate::sdk_entry::{SPENT_LANE, UnattendedEntry};
use crate::sdk_finished::{
    self as finished, Basis, ContinueInput, FinishedPlan, LaneAccept, RedoPlan,
};
use providers::provider::claude_agent_sdk::{
    AcceptedInput, accept_input, confirm_stopped, grant_continue, pending_of, run_end_pending,
    staged_of,
};

/// The message of the user (or the fixed input of their Continue) whose continuation is
/// accepted, and its host ID.
pub(super) struct Accepted<'a> {
    pub(super) prompt_id: &'a str,
    pub(super) text: &'a str,
}

impl AgentRuntime {
    /// [`Self::finished_plan`] for a child continued by its parent's message `text`. A child has
    /// no Continue to confirm a stop with, so an old session whose stop cannot be confirmed now
    /// refuses the send with why, and nothing is recorded. This look permits nothing: the
    /// boundary's stage judges the old session again.
    pub(in crate::runtime) fn finished_child_plan(
        &self,
        basis: Basis,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        restored: &RestoredState,
        message_id: &str,
        text: &str,
    ) -> Result<FinishedPlan, RuntimeError> {
        let run = record.run_id.as_str();
        let refuse = |reason: String| RuntimeError::RunRestoreFailed {
            run_id: record.run_id.clone(),
            reason: RunRestoreFailure::UnsupportedConfig(reason),
        };
        // A spent non-human allowance refuses before anything of the message is recorded.
        if descriptor.sdk_unattended_boundary {
            return Err(refuse(crate::sdk_entry::unattended_refusal(
                run,
                UnattendedEntry::ParentSend,
            )));
        }
        if let Err(refusal) = confirm_stopped(run) {
            tracing::info!(
                run,
                cause = refusal.cause().word(),
                detail = refusal.detail_for_log(),
                "the old session's stop is not confirmed; the child is not continued"
            );
            return Err(refuse(finished::child_stop_unconfirmed(
                run,
                &refusal.to_string(),
            )));
        }
        // Looked at again right before the mark: a reclaim under way would remove it.
        if run_end_pending(run) {
            return Err(refuse(finished::RELEASING.into()));
        }
        let accepted = Accepted {
            prompt_id: message_id,
            text,
        };
        // Only a child whose SDK adopted an answer needs a host summary: one with no adopted
        // answer to its first request is restored ordinarily, never as that recovery.
        self.finished_plan(basis, false, record, descriptor, restored, Some(accepted))
    }

    /// Proves, from the saved record and before any notice or the input is added to it, what the
    /// continuation of the finished run needs, and records that the input was accepted: for a
    /// message of the user the input itself, for a lane wake a reservation the loop completes
    /// once it received the lane input. Judged before the host writes anything for the input: a
    /// refusal changes nothing.
    ///
    /// `restored` is the history as the restore made it (with the notices of calls whose outcome
    /// is unknown), and the input, if any, is not in it yet. `unanswered_first` is what the
    /// first-request gate judged of the saved record.
    pub(super) fn finished_plan(
        &self,
        basis: Basis,
        unanswered_first: bool,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        restored: &RestoredState,
        accepted: Option<Accepted<'_>>,
    ) -> Result<FinishedPlan, RuntimeError> {
        let run = record.run_id.as_str();
        let refuse = |reason: String| RuntimeError::RunRestoreFailed {
            run_id: record.run_id.clone(),
            reason: RunRestoreFailure::UnsupportedConfig(reason),
        };
        // A spent non-human allowance refuses a lane input before it is reserved or received.
        if basis == Basis::Lane && descriptor.sdk_unattended_boundary {
            crate::lane_delivery::note_lane_wake_refusal(run, SPENT_LANE);
            return Err(refuse(crate::sdk_entry::unattended_refusal(
                run,
                UnattendedEntry::Lane,
            )));
        }
        #[cfg(test)]
        crate::cloud_exec::recovery::test_hooks::FINISHED_PLAN_READ
            .with(|read| *read.borrow_mut() = Some(record.messages_json.clone()));
        let saved: Vec<providers::Message> = serde_json::from_str(&record.messages_json)
            .map_err(|_| refuse(finished::inconsistent("its saved history cannot be read")))?;
        if unanswered_first {
            // The history the summary is made from must agree with the record the gate judged.
            if !(crate::restore::holds_no_answer(&saved)
                && crate::restore::holds_no_answer(&restored.messages)
                && restored.checkpoints.is_empty())
            {
                return Err(refuse(finished::inconsistent(
                    "its history holds an answer or a checkpoint, though no answer to its first \
                     SDK request was adopted",
                )));
            }
        } else if !finished::first_answer_saved(&saved, &descriptor.route_pins) {
            return Err(refuse(finished::FIRST_ANSWER_UNSAVED.into()));
        }
        let phase = finished::phase_of(&record.terminal_phase)
            .ok_or_else(|| refuse(finished::inconsistent("it is not in a finished state")))?;
        if basis == Basis::Redo {
            return self
                .finished_redo(run, phase, unanswered_first, restored)
                .map_err(|detail| refuse(finished::inconsistent(&detail)));
        }
        let pending = pending_of(run).map_err(|detail| refuse(finished::inconsistent(&detail)))?;
        let completed = match &pending {
            // The proof of the first attempt: the saved history already holds its input, which
            // the record's own mark of a completed turn no longer matches.
            Some(held) => held.completed,
            None => finished::finished_completion(
                &saved,
                descriptor.completed_turn_end,
                &record.terminal_phase,
            ),
        };
        if let Some(completed) = completed
            && !finished::completion_holds(&restored.messages, completed)
        {
            return Err(refuse(finished::inconsistent(
                "the point its turn was proved complete at is not in its history",
            )));
        }
        // Nothing proves that a first request which got no adopted answer was not processed.
        // #2358: a saved mark names a batch whose results may have reached the old session.
        let unknown = unanswered_first
            || descriptor.sdk_batch_return_unknown.is_some()
            || match basis {
                Basis::Input | Basis::Continue | Basis::Lane => {
                    finished::last_request_unknown(run, completed)
                }
                Basis::Confirmed(_) => pending.as_ref().is_some_and(|held| held.unknown),
                Basis::Redo => true,
            };
        let mut lane = LaneAccept::None;
        let mut continue_input = None;
        // Where the current input starts in the history as it is before this restore adds any.
        let current_input = || {
            let carry = finished::carry_start(
                &restored.messages,
                restored
                    .checkpoints
                    .last()
                    .map(|checkpoint| checkpoint.range.1),
                completed,
            );
            finished::raw_from(&restored.messages, carry)
        };
        match basis {
            Basis::Input => {
                let accepted = accepted.ok_or_else(|| {
                    refuse(finished::inconsistent("no message of the user to accept"))
                })?;
                let input = AcceptedInput {
                    prompt_id: accepted.prompt_id.to_owned(),
                    position: crate::restore::conversation_len(&restored.messages),
                    text_digest: AcceptedInput::digest_of(accepted.text),
                };
                accept_input(run, input, unknown, completed)
                    .map_err(|detail| refuse(finished::inconsistent(&detail)))?;
            }
            Basis::Continue => {
                let accepted = accepted
                    .ok_or_else(|| refuse(finished::inconsistent("no Continue input to accept")))?;
                let mut held = None;
                if let Some(pending) = pending
                    && self
                        .continue_input_proven(restored, &pending.input, current_input())
                        .map_err(|_| refuse(finished::inconsistent(RECEIPTS_UNREADABLE)))?
                {
                    held = Some(pending.input);
                }
                continue_input = Some(if held.is_some() {
                    ContinueInput::Retake
                } else {
                    ContinueInput::Append
                });
                let input = held.unwrap_or_else(|| AcceptedInput {
                    prompt_id: accepted.prompt_id.to_owned(),
                    position: crate::restore::conversation_len(&restored.messages),
                    text_digest: AcceptedInput::digest_of(accepted.text),
                });
                accept_input(run, input, unknown, completed)
                    .map_err(|detail| refuse(finished::inconsistent(&detail)))?;
            }
            Basis::Confirmed(refusal) => {
                let unconfirmed = || refuse(finished::UNCONFIRMED_CONTINUE.into());
                let held = pending.ok_or_else(unconfirmed)?;
                let raw_from = current_input();
                let thread = descriptor
                    .thread_id
                    .clone()
                    .or_else(|| run.parse().ok().and_then(|run_id| self.goal_thread(run_id)))
                    .unwrap_or_default();
                let accepted = recorded_input(restored, &held.input)
                    || self
                        .continue_input_proven(restored, &held.input, raw_from)
                        .map_err(|_| refuse(finished::inconsistent(RECEIPTS_UNREADABLE)))?
                    || self
                        .lane_input_proven(run, &thread, &held.input)
                        .map_err(|_| unconfirmed())?;
                let granted = held.refusal == Some(refusal)
                    && accepted
                    && finished::input_in_place(&restored.messages, &held.input, raw_from)
                    && grant_continue(run, Some(refusal)) == Some(refusal);
                if !granted {
                    return Err(unconfirmed());
                }
            }
            Basis::Lane => {
                // A lead input continues only a run whose last request is proven settled;
                // refused before it is reserved.
                if finished::lane_settlement(
                    pending.as_ref(),
                    &saved,
                    descriptor.completed_turn_end,
                    &record.terminal_phase,
                )
                .is_none()
                {
                    crate::lane_delivery::note_lane_wake_refusal(run, finished::LANE_UNSETTLED);
                    return Err(refuse(finished::LANE_UNSETTLED.into()));
                }
                lane = LaneAccept::OnReceipt;
                // A pending mark of the run stays as it is (its input and its refusal number)
                // until the lane input is received. Without one, the empty digest marks a
                // reservation that no Continue accepts.
                if pending.is_none() {
                    // The claim is judged again here: it may have changed since the wake did.
                    let target = match self.lane_wake_target_input(run) {
                        LaneWakeTarget::Eligible(target) => target,
                        LaneWakeTarget::Ineligible(reason) => {
                            crate::lane_delivery::note_lane_wake_refusal(run, reason);
                            return Err(refuse(reason.into()));
                        }
                        LaneWakeTarget::NoCandidate => {
                            return Err(refuse(finished::inconsistent("no lane input to accept")));
                        }
                    };
                    let reserved = AcceptedInput {
                        prompt_id: format!("lane-notification:{target}"),
                        position: crate::restore::conversation_len(&restored.messages),
                        text_digest: String::new(),
                    };
                    accept_input(run, reserved, unknown, completed)
                        .map_err(|detail| refuse(finished::inconsistent(&detail)))?;
                }
            }
            Basis::Redo => unreachable!("a redo is planned above"),
        }
        Ok(FinishedPlan {
            phase,
            unknown,
            completed,
            lane,
            redo: None,
            continue_input,
            unanswered_first,
        })
    }

    /// Whether `input` is provably the Continue input this host generated, still where it was
    /// accepted. It has no receipt and no place in `host_inputs`; an ordinary message, whose
    /// client chose an ID and text of the same form, has both, written with it. Its block is
    /// not proven native; provenance that is unknown does not count against it.
    pub(super) fn continue_input_proven(
        &self,
        restored: &RestoredState,
        input: &AcceptedInput,
        raw_from: usize,
    ) -> Result<bool, storage::StorageError> {
        if !finished::is_continue_text(input) || recorded_input(restored, input) {
            return Ok(false);
        }
        let Some(store) = self.shared.run_store.get() else {
            return Ok(false);
        };
        if !store
            .handle
            .host_input_receipts(std::slice::from_ref(&input.prompt_id))?
            .is_empty()
            || !finished::input_in_place(&restored.messages, input, raw_from)
        {
            return Ok(false);
        }
        let native = restored
            .messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message.role != providers::Role::System)
            .nth(input.position)
            .and_then(|(raw_index, _)| {
                restored
                    .provenance
                    .is_native_input(&restored.messages, raw_index, 0)
            });
        Ok(native != Some(true))
    }

    /// What the redo of a started continuation needs, proved from the saved record. Nothing is
    /// written: the started mark changes only at the stage, inside the run's recovery gate.
    fn finished_redo(
        &self,
        run: &str,
        phase: providers::sdk_boundary::FinishedPhase,
        unanswered_first: bool,
        restored: &RestoredState,
    ) -> Result<FinishedPlan, String> {
        let staged = staged_of(run)?
            .filter(|staged| !staged.redone)
            .ok_or("the run holds no started continuation to redo")?;
        if let Some(completed) = staged.completed
            && !finished::completion_holds(&restored.messages, completed)
        {
            return Err("the point its turn was proved complete at is not in its history".into());
        }
        let aborted = finished::aborted_checkpoint(&restored.checkpoints, &staged.checkpoint)?;
        let before = &restored.checkpoints[..aborted.unwrap_or(restored.checkpoints.len())];
        let carry = finished::carry_start(
            &restored.messages,
            before.last().map(|checkpoint| checkpoint.range.1),
            staged.completed,
        );
        let raw_from = finished::raw_from(&restored.messages, carry);
        if aborted.is_some_and(|index| restored.checkpoints[index].range.1 != raw_from) {
            return Err("the checkpoint of the started boundary does not end at its input".into());
        }
        let accepted = recorded_input(restored, &staged.input)
            || self
                .continue_input_proven(restored, &staged.input, raw_from)
                .map_err(|_| RECEIPTS_UNREADABLE)?;
        if !accepted || !finished::input_in_place(&restored.messages, &staged.input, raw_from) {
            return Err(
                "the input of the started continuation is not where it was accepted".into(),
            );
        }
        Ok(FinishedPlan {
            phase,
            unknown: true,
            completed: staged.completed,
            lane: LaneAccept::None,
            redo: Some(RedoPlan {
                aborted,
                evidence: staged.evidence,
            }),
            continue_input: None,
            unanswered_first,
        })
    }
}

/// Why nothing can tell whether a held input is the host's own.
const RECEIPTS_UNREADABLE: &str = "its input receipts cannot be read";

/// The host holds the receipt of the input the user sent.
fn recorded_input(restored: &RestoredState, input: &AcceptedInput) -> bool {
    restored.host_inputs.contains(&input.prompt_id)
}
