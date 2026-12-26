//! The restore of a finished SDK root run that its user (or a lane root's lead) continues: what
//! is proved from the saved record, and what is recorded durably, before the host writes anything
//! for the input.

use super::*;
use crate::sdk_finished::{self as finished, Basis, FinishedPlan, LaneAccept};
use providers::provider::claude_agent_sdk::{
    AcceptedInput, accept_input, grant_continue, pending_of,
};

/// The message (and its host ID) of the user whose continuation is accepted.
pub(super) struct Accepted<'a> {
    pub(super) prompt_id: &'a str,
    pub(super) text: &'a str,
}

impl AgentRuntime {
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
        let pending = pending_of(run).map_err(|detail| refuse(finished::inconsistent(&detail)))?;
        let completed = match &pending {
            // The proof of the first attempt: the saved history already holds its input, which
            // the record's own mark of a completed turn no longer matches.
            Some(held) => held.completed,
            None => finished::prove_completion(&saved, descriptor.completed_turn_end),
        };
        if let Some(completed) = completed
            && !finished::completion_holds(&restored.messages, completed)
        {
            return Err(refuse(finished::inconsistent(
                "the point its turn was proved complete at is not in its history",
            )));
        }
        // Nothing proves that a first request which got no adopted answer was not processed.
        let unknown = unanswered_first
            || match basis {
                Basis::Input | Basis::Lane => finished::last_request_unknown(run, completed),
                Basis::Confirmed(_) => pending.as_ref().is_some_and(|held| held.unknown),
            };
        let mut lane = LaneAccept::None;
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
            Basis::Confirmed(refusal) => {
                let unconfirmed = || refuse(finished::UNCONFIRMED_CONTINUE.into());
                let held = pending.ok_or_else(unconfirmed)?;
                let carry = finished::carry_start(
                    &restored.messages,
                    restored
                        .checkpoints
                        .last()
                        .map(|checkpoint| checkpoint.range.1),
                    completed,
                );
                let raw_from = finished::raw_from(&restored.messages, carry);
                let thread = descriptor
                    .thread_id
                    .clone()
                    .or_else(|| run.parse().ok().and_then(|run_id| self.goal_thread(run_id)))
                    .unwrap_or_default();
                let accepted = restored.host_inputs.contains(&held.input.prompt_id)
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
                lane = LaneAccept::OnReceipt;
                // A pending mark of the run stays as it is (its input and its refusal number)
                // until the lane input is received. Without one, the empty digest marks a
                // reservation that no Continue accepts.
                if pending.is_none() {
                    let target = self
                        .lane_wake_target_input(run)
                        .ok_or_else(|| refuse(finished::inconsistent("no lane input to accept")))?;
                    let reserved = AcceptedInput {
                        prompt_id: format!("lane-notification:{target}"),
                        position: crate::restore::conversation_len(&restored.messages),
                        text_digest: String::new(),
                    };
                    accept_input(run, reserved, unknown, completed)
                        .map_err(|detail| refuse(finished::inconsistent(&detail)))?;
                }
            }
        }
        Ok(FinishedPlan {
            phase,
            unknown,
            completed,
            lane,
            unanswered_first,
        })
    }
}
