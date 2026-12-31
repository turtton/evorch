//! The lane inputs that continue a lane root which finished on the Claude Agent SDK backend
//! (ADR 0048, case (5)): which notices wake it and whether their lead inputs are still current,
//! the proof that one was received, the receipt by its own loop, and when such a root waits for
//! another explicit input.
use super::*;
use crate::sdk_finished::{LANE_CLOSED, LANE_STALE};
use providers::provider::claude_agent_sdk::{AcceptedInput, pending_of};
use storage::lane_delivery::{LaneNotification, LaneQuestionForwarding};
use storage::lane_instructions::LaneInstructionRecord;
use storage::lanes::LaneRecord;

const LANE_RECEIPT_PREFIX: &str = "lane-notification:";

/// The diagnostic of a claim of a root that waits for an explicit input, which was refused and
/// not counted.
pub(super) const LANE_AWAITS_INPUT: &str = "Lane root not woken: it waits for an input of its lead (an instruction, or an answer to its own question by the lead or handed to the user by the lead); this delivery stays pending and was not counted as a recovery failure.";

/// What the unreceived notices of a claim say about waking their finished lane root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaneWakeTarget {
    /// Every lead input is proven current; this notice, the first of them, wakes the root.
    Eligible(String),
    /// The claim holds a lead input, or a notice not proven to be something else, and the
    /// wake is refused with this reason.
    Ineligible(&'static str),
    /// No lead input among them.
    NoCandidate,
}

/// The records of a lead input, none of which a later management change rewrites (a notice's
/// own management revision is restamped and proves nothing).
#[derive(Debug, Clone)]
pub(super) enum LeadInput {
    /// What was recorded when the instruction was accepted.
    Instruction {
        lead_thread_id: String,
        management_revision: u64,
    },
    /// The answer's origin and the answered question's revision, which the store rebuilds
    /// from a route that no change rewrites once the question is answered.
    LeadAnswer {
        thread_id: String,
        management_revision: Option<u64>,
    },
    /// The user's answer to a question the lead handed over, with the routing revision the
    /// answered question has now.
    Forwarded {
        forwarding: Option<LaneQuestionForwarding>,
        routing_revision: u64,
    },
}

impl LeadInput {
    fn instruction(record: &LaneInstructionRecord) -> Self {
        Self::Instruction {
            lead_thread_id: record.lead_thread_id.clone(),
            management_revision: record.accepted_management_revision,
        }
    }
}

/// What a notice is to the wake of a lane root.
#[derive(Debug)]
enum LaneInputEvidence {
    NotLeadInput,
    Lead(LeadInput),
    /// Its record cannot be read or decoded, is missing, or does not match the notice.
    Unproven,
}

/// Whether `input` came from `lane`'s current lead under its current management revision.
pub(super) fn lead_input_current(input: &LeadInput, lane: &LaneRecord) -> bool {
    let Some(lead) = lane
        .lead_thread_id
        .as_deref()
        .filter(|_| lane.policy.is_managed())
    else {
        return false;
    };
    let current = lane.management_revision;
    match input {
        LeadInput::Instruction {
            lead_thread_id,
            management_revision,
        } => lead_thread_id == lead && *management_revision == current,
        LeadInput::LeadAnswer {
            thread_id,
            management_revision,
        } => thread_id == lead && *management_revision == Some(current),
        LeadInput::Forwarded {
            forwarding,
            routing_revision,
        } => forwarding.as_ref().is_some_and(|forwarding| {
            forwarding.lead_thread_id == lead
                && forwarding.management_revision == current
                // Handing over and then answering each advance the routing revision once.
                && forwarding.routing_revision_before.checked_add(2) == Some(*routing_revision)
        }),
    }
}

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
    /// Judges the wake of the finished lane root `root` by the `unreceived` notices of one
    /// claim of its thread. A lead input is an instruction of a lead (a supplement or a brief
    /// revision), or an answer to the root's own question by a lead, or by the user after a
    /// lead explicitly handed the question to them.
    ///
    /// The batch is received whole, so one lead input that is not current, or one notice that
    /// cannot be proved, refuses all of it. The lane's oldest queued instruction must be
    /// current too, even outside this claim: instructions are delivered in order.
    pub(super) fn lane_wake_verdict(
        &self,
        root: RunId,
        unreceived: &[&LaneNotification],
    ) -> LaneWakeTarget {
        let Some(store) = self.shared.run_store.get() else {
            return LaneWakeTarget::NoCandidate;
        };
        let root = root.to_string();
        // Every notice of a claim has the same destination.
        let Some(thread) = unreceived
            .iter()
            .find(|notice| {
                matches!(
                    notice.kind,
                    LaneNotificationKind::Instruction { .. } | LaneNotificationKind::Answer { .. }
                )
            })
            .map(|notice| &notice.destination_thread_id)
        else {
            return LaneWakeTarget::NoCandidate;
        };
        let lane = match store.handle.lane_by_thread(thread) {
            Ok(Some(lane)) if lane.root_run_id.as_deref() == Some(&root) => lane,
            Ok(_) => return LaneWakeTarget::NoCandidate,
            Err(_) => return LaneWakeTarget::Ineligible(LANE_STALE),
        };
        let mut target = None;
        let mut refused = false;
        for notice in unreceived {
            match self.lane_input_evidence(notice, &lane, &root) {
                LaneInputEvidence::NotLeadInput => {}
                LaneInputEvidence::Lead(input) => {
                    refused |= !lead_input_current(&input, &lane);
                    target.get_or_insert_with(|| notice.notification_id.clone());
                }
                LaneInputEvidence::Unproven => refused = true,
            }
        }
        if target.is_none() && !refused {
            return LaneWakeTarget::NoCandidate;
        }
        if !lane.policy.is_managed() {
            return LaneWakeTarget::Ineligible(LANE_STALE);
        }
        match store.handle.current_lane_close(lane.lane_id.clone()) {
            Ok(None) => {}
            Ok(Some(_)) => return LaneWakeTarget::Ineligible(LANE_CLOSED),
            Err(_) => return LaneWakeTarget::Ineligible(LANE_STALE),
        }
        let queued_current = match store.handle.lane_oldest_queued_instruction(&lane.lane_id) {
            Ok(queued) => queued
                .is_none_or(|record| lead_input_current(&LeadInput::instruction(&record), &lane)),
            Err(_) => false,
        };
        if refused || !queued_current {
            return LaneWakeTarget::Ineligible(LANE_STALE);
        }
        target.map_or(LaneWakeTarget::NoCandidate, LaneWakeTarget::Eligible)
    }

    /// What `notice` is to the wake of `root`, the current root of `lane`.
    fn lane_input_evidence(
        &self,
        notice: &LaneNotification,
        lane: &LaneRecord,
        root: &str,
    ) -> LaneInputEvidence {
        let Some(store) = self.shared.run_store.get() else {
            return LaneInputEvidence::Unproven;
        };
        if notice.lane_id != lane.lane_id || notice.destination_thread_id != lane.thread_id {
            return LaneInputEvidence::NotLeadInput;
        }
        match &notice.kind {
            LaneNotificationKind::Instruction { instruction_seq } => {
                match store
                    .handle
                    .lane_instruction(&notice.lane_id, *instruction_seq)
                {
                    Ok(Some(record)) if record.notification_id == notice.notification_id => {
                        LaneInputEvidence::Lead(LeadInput::instruction(&record))
                    }
                    _ => LaneInputEvidence::Unproven,
                }
            }
            LaneNotificationKind::Answer { question_id, .. } => {
                let Ok(Some(question)) = self.user_question(question_id) else {
                    return LaneInputEvidence::Unproven;
                };
                // The store reads the row by one ID and rebuilds it from the route of the
                // other; they must be the question the notice names.
                if question.id != *question_id {
                    return LaneInputEvidence::Unproven;
                }
                if question.run_id != root {
                    return LaneInputEvidence::NotLeadInput;
                }
                if question.answer.is_none() {
                    return LaneInputEvidence::Unproven;
                }
                match question.answer_origin {
                    Some(event_bus::AnswerOrigin::LaneLead { thread_id, .. }) => {
                        LaneInputEvidence::Lead(LeadInput::LeadAnswer {
                            thread_id,
                            management_revision: question.management_revision,
                        })
                    }
                    Some(event_bus::AnswerOrigin::ParentAgent { .. }) => {
                        LaneInputEvidence::NotLeadInput
                    }
                    Some(event_bus::AnswerOrigin::Host { .. }) => {
                        // A notice of a user's answer exists only for a routed question, so
                        // a missing route does not show that nobody handed it over.
                        let Ok(Some(route)) =
                            store.handle.lane_question_routing(question_id.clone())
                        else {
                            return LaneInputEvidence::Unproven;
                        };
                        if route.question_id != *question_id {
                            return LaneInputEvidence::Unproven;
                        }
                        if !route.routed_by_lead {
                            return LaneInputEvidence::NotLeadInput;
                        }
                        if route.lane_id != notice.lane_id
                            || route.requester.thread_id != notice.destination_thread_id
                        {
                            return LaneInputEvidence::Unproven;
                        }
                        match store.handle.lane_question_forwarding(question_id.clone()) {
                            Ok(forwarding) => LaneInputEvidence::Lead(LeadInput::Forwarded {
                                forwarding,
                                routing_revision: question.routing_revision,
                            }),
                            Err(_) => LaneInputEvidence::Unproven,
                        }
                    }
                    _ => LaneInputEvidence::Unproven,
                }
            }
            _ => LaneInputEvidence::NotLeadInput,
        }
    }

    /// Whether `notice` is a lead input of the lane whose current root is `root`, current or
    /// not.
    #[cfg(test)]
    pub(crate) fn lane_wake_input_qualifies(&self, notice: &LaneNotification, root: RunId) -> bool {
        let Some(store) = self.shared.run_store.get() else {
            return false;
        };
        let root = root.to_string();
        match store.handle.lane_by_thread(&notice.destination_thread_id) {
            Ok(Some(lane)) if lane.root_run_id.as_deref() == Some(&root) => matches!(
                self.lane_input_evidence(notice, &lane, &root),
                LaneInputEvidence::Lead(_)
            ),
            _ => false,
        }
    }

    /// [`Self::lane_wake_verdict`] of the notices not yet received of the claim the current
    /// delivery wake of `run` carries. `NoCandidate` outside that run's own delivery wake, or
    /// when the claim or its receipts cannot be read.
    pub(crate) fn lane_wake_target_input(&self, run: &str) -> LaneWakeTarget {
        if current_lane_wake()
            .filter(|scope| scope.owner.root_run_id == run)
            .is_none()
        {
            return LaneWakeTarget::NoCandidate;
        }
        let (Ok(run), Some(store)) = (run.parse::<RunId>(), self.shared.run_store.get()) else {
            return LaneWakeTarget::NoCandidate;
        };
        let claim = self
            .shared
            .lanes
            .delivery
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run)
            .and_then(|pending| pending.claim.lane().cloned());
        let Some(claim) = claim else {
            return LaneWakeTarget::NoCandidate;
        };
        let Ok(received) = store.handle.lane_delivery_received_ids(claim.clone()) else {
            return LaneWakeTarget::NoCandidate;
        };
        let unreceived: Vec<_> = claim
            .notifications
            .iter()
            .filter(|notice| !received.contains(&notice.notification_id))
            .collect();
        self.lane_wake_verdict(run, &unreceived)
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
