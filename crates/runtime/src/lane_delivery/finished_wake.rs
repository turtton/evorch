//! The lane inputs that continue a lane root which finished on the Claude Agent SDK backend
//! (ADR 0048, case (5)): which notices wake it, the proof that one was received, the receipt by
//! its own loop, and when such a root waits for another explicit input.
use super::*;
use providers::provider::claude_agent_sdk::{AcceptedInput, pending_of};
use storage::lane_delivery::LaneNotification;
use storage::lane_instructions::LaneInstructionKind;

const LANE_RECEIPT_PREFIX: &str = "lane-notification:";

/// The diagnostic of a claim of a root that waits for an explicit input, which was refused and
/// not counted.
pub(super) const LANE_AWAITS_INPUT: &str = "Lane root not woken: it waits for an input of its lead (an instruction, or an answer to its own question by the lead or handed to the user by the lead); this delivery stays pending and was not counted as a recovery failure.";

/// Whether `receipt` shows that `run` received the lane notice `notification_id` of `thread`.
fn delivered_lane_receipt(
    receipt: &storage::HostInputReceipt,
    run: &str,
    thread: &str,
    notification_id: &str,
) -> bool {
    receipt.status == storage::HostInputStatus::Delivered
        && receipt.run_id == run
        && receipt.provenance
            == storage::HostInputProvenance::LaneNotification {
                notification_id: notification_id.to_owned(),
                destination_thread_id: thread.to_owned(),
            }
}

/// Whether a finished lane root waits for an explicit input: it ended Done or Error, holds a
/// pending continuation for a lane input it received (a reservation counts too) and still has
/// that input to present.
pub(super) fn explicit_wait_holds(
    terminal_phase: &str,
    presented: bool,
    held: Option<&AcceptedInput>,
    receipts: &[storage::HostInputReceipt],
    run: &str,
    thread: &str,
) -> bool {
    matches!(terminal_phase, "Done" | "Error")
        && presented
        && held
            .and_then(|input| input.prompt_id.strip_prefix(LANE_RECEIPT_PREFIX))
            .is_some_and(|id| {
                receipts
                    .iter()
                    .any(|receipt| delivered_lane_receipt(receipt, run, thread, id))
            })
}

impl AgentRuntime {
    /// Whether `notice`, delivered to the lane whose current root is `root`, is an input that
    /// wakes that root once it finished: an instruction of its lead (a supplement or a brief
    /// revision), or an answer to the root's own question by its lead, or by the user after the
    /// lead explicitly handed the question to them. Anything that cannot be proved is not.
    pub(crate) fn lane_wake_input_qualifies(&self, notice: &LaneNotification, root: RunId) -> bool {
        let Some(store) = self.shared.run_store.get() else {
            return false;
        };
        let root = root.to_string();
        let own_lane = matches!(
            store.handle.lane_by_thread(&notice.destination_thread_id),
            Ok(Some(lane))
                if lane.lane_id == notice.lane_id && lane.root_run_id.as_deref() == Some(&root)
        );
        if !own_lane {
            return false;
        }
        match &notice.kind {
            LaneNotificationKind::Instruction { instruction_seq } => matches!(
                store.handle.lane_instruction(&notice.lane_id, *instruction_seq),
                Ok(Some(record))
                    if record.notification_id == notice.notification_id
                        && matches!(
                            record.kind,
                            LaneInstructionKind::Supplement | LaneInstructionKind::BriefRevision
                        )
            ),
            LaneNotificationKind::Answer { question_id, .. } => {
                let Ok(Some(question)) = self.user_question(question_id) else {
                    return false;
                };
                if question.answer.is_none() || question.run_id != root {
                    return false;
                }
                match question.answer_origin {
                    Some(event_bus::AnswerOrigin::LaneLead { .. }) => true,
                    Some(event_bus::AnswerOrigin::Host { .. }) => matches!(
                        store.handle.lane_question_routing(question_id.clone()),
                        Ok(Some(route))
                            if route.routed_by_lead
                                && route.lane_id == notice.lane_id
                                && route.requester.thread_id == notice.destination_thread_id
                    ),
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// The first notice not yet received, of the claim the current delivery wake of `run`
    /// carries, that wakes it. `None` outside that run's own delivery wake.
    pub(crate) fn lane_wake_target_input(&self, run: &str) -> Option<String> {
        current_lane_wake().filter(|scope| scope.owner.root_run_id == run)?;
        let run: RunId = run.parse().ok()?;
        let claim = self
            .shared
            .lanes
            .delivery
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run)
            .and_then(|pending| pending.claim.lane().cloned())?;
        let received = self
            .shared
            .run_store
            .get()?
            .handle
            .lane_delivery_received_ids(claim.clone())
            .ok()?;
        claim
            .notifications
            .iter()
            .find(|notice| {
                !received.contains(&notice.notification_id)
                    && self.lane_wake_input_qualifies(notice, run)
            })
            .map(|notice| notice.notification_id.clone())
    }

    /// Whether the lane input `input` names was received by `run` on `thread`.
    pub(crate) fn lane_input_proven(
        &self,
        run: &str,
        thread: &str,
        input: &AcceptedInput,
    ) -> Result<bool, storage::StorageError> {
        let (Some(id), Some(store)) = (
            input.prompt_id.strip_prefix(LANE_RECEIPT_PREFIX),
            self.shared.run_store.get(),
        ) else {
            return Ok(false);
        };
        Ok(store
            .handle
            .host_input_receipts(std::slice::from_ref(&input.prompt_id))?
            .iter()
            .any(|receipt| delivered_lane_receipt(receipt, run, thread, id)))
    }

    /// [`explicit_wait_holds`] of the saved root of `thread`.
    pub(super) fn awaits_explicit_input(
        &self,
        record: &storage::RunContextRecord,
        descriptor: &crate::restore::RunRestoreDescriptor,
        thread: &str,
        root: RunId,
    ) -> bool {
        let run = root.to_string();
        let presented = !descriptor.spawn_credits.lane_presentations.is_empty();
        let Ok(Some(held)) = pending_of(&run) else {
            return false;
        };
        let Some(store) = self.shared.run_store.get() else {
            return false;
        };
        let Ok(receipts) = store
            .handle
            .host_input_receipts(std::slice::from_ref(&held.input.prompt_id))
        else {
            return false;
        };
        explicit_wait_holds(
            &record.terminal_phase,
            presented,
            Some(&held.input),
            &receipts,
            &run,
            thread,
        )
    }
}

impl crate::agent_loop::LoopState {
    /// The receipt of the lane input that woke this finished root, by its own loop and only
    /// before its summary. It takes the pending claim only when that is a lane claim, commits
    /// nothing unless the claim carries an input that wakes the root, and answers the claim
    /// whose batch it received. `None` when nothing was committed.
    pub(crate) fn receive_finished_lane_input(&mut self) -> Option<AcceptedInput> {
        let runtime = self.runtime()?;
        let pending = {
            let mut pending = runtime
                .shared
                .lanes
                .delivery
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending
                .get(&self.task.run_id)
                .filter(|held| held.claim.lane().is_some())?;
            pending.remove(&self.task.run_id)?
        };
        let claim = pending.claim.lane()?;
        let (result, input) = match self.accept_lane_batch(&runtime, claim, true) {
            Ok((count, input)) => (Ok(count), input),
            Err(reason) => (Err(reason), None),
        };
        if let Err(reason) = &result {
            runtime.lane_delivery_diagnostic(
                Some(self.task.run_id),
                "lane_delivery_nacked",
                &format!("{reason:?}"),
            );
        }
        let _ = pending.result.send(result);
        input
    }
}
