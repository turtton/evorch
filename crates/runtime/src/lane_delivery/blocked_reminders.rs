//! A bound on the wakes of a reminder that its root's finished SDK session refuses
//! (`sdk_finished::BLOCKED`): no retry clears that refusal, only a change of the root does.
//!
//! The count is this process's own and is not persisted, so a core restart allows the full
//! count again. It is deliberately not the destination's restore-recovery episode: a lead's
//! input to the same destination is judged by that one and may still wake the root.
use super::*;
use sha2::{Digest, Sha256};
use storage::lane_delivery::LANE_RESTORE_FAILURE_LIMIT;

#[derive(Default)]
pub(super) struct BlockedReminderWakes(Mutex<HashMap<String, Refused>>);

struct Refused {
    snapshot: [u8; 32],
    times: u32,
}

/// One reminder's wake of one saved snapshot of its root.
pub(super) struct ReminderWakeOf {
    reminder_id: String,
    root: RunId,
    snapshot: [u8; 32],
}

impl BlockedReminderWakes {
    /// Whether this snapshot was refused as often as the limit allows.
    pub(super) fn exhausted(&self, wake: &ReminderWakeOf) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&wake.reminder_id)
            .is_some_and(|refused| {
                refused.snapshot == wake.snapshot && refused.times >= LANE_RESTORE_FAILURE_LIMIT
            })
    }

    /// Counts one refusal; true when it is the one that reaches the limit. A changed
    /// snapshot starts over.
    fn refused(&self, wake: &ReminderWakeOf) -> bool {
        let mut counts = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let refused = counts.entry(wake.reminder_id.clone()).or_insert(Refused {
            snapshot: wake.snapshot,
            times: 0,
        });
        if refused.snapshot != wake.snapshot {
            *refused = Refused {
                snapshot: wake.snapshot,
                times: 0,
            };
        }
        refused.times += 1;
        refused.times == LANE_RESTORE_FAILURE_LIMIT
    }
}

impl AgentRuntime {
    /// The wake `claim` is about to ask for, identified before it so that a refusal is
    /// counted against the snapshot that was refused.
    pub(super) fn reminder_wake_of(
        &self,
        claim: &storage::reminders::ReminderClaim,
        root: RunId,
    ) -> Result<ReminderWakeOf, LaneDeliveryNack> {
        let reminder_id = claim
            .notifications
            .first()
            .ok_or(LaneDeliveryNack::BindingConflict)?
            .reminder_id
            .clone();
        let record = self
            .delivery_store()
            .map_err(|_| LaneDeliveryNack::StorageFailed)?
            .restore_record(root)
            .map_err(|_| LaneDeliveryNack::StorageFailed)?
            .ok_or(LaneDeliveryNack::UnknownThread)?;
        // What a restore-recovery episode identifies its snapshot by: no timestamps.
        let saved = serde_json::to_vec(&(
            &record.config_json,
            &record.messages_json,
            &record.checkpoints_json,
            &record.host_inputs_json,
            record.restorable,
        ))
        .map_err(|_| LaneDeliveryNack::StorageFailed)?;
        Ok(ReminderWakeOf {
            reminder_id,
            root,
            snapshot: Sha256::digest(saved).into(),
        })
    }

    /// Counts the BLOCKED refusal of `wake` and says once when its wakes stop.
    pub(super) fn note_blocked_reminder_wake(&self, thread: &str, wake: &ReminderWakeOf) {
        if !self.shared.lanes.delivery.blocked_reminders.refused(wake) {
            return;
        }
        let ReminderWakeOf {
            reminder_id, root, ..
        } = wake;
        self.shared
            .bus
            .emit(event_bus::Event::new(event_bus::DiagnosticEvent {
                source: "lane_delivery".into(),
                severity: event_bus::DiagnosticSeverity::Warning,
                code: event_bus::event::diagnostic_codes::LANE_RESTORE_RETRY_SUPPRESSED.into(),
                detail: format!(
                    "action=suppress_reminder_restore\nidentity={reminder_id}\nreminder_id={reminder_id}\ndestination_thread_id={thread}\nsaved_root_run_id={root}\nattempts={LANE_RESTORE_FAILURE_LIMIT}\nlimit={LANE_RESTORE_FAILURE_LIMIT}\nThe reminder stays pending and is delivered once the root is continued."
                ),
                run_id: Some(root.to_string()),
                thread_id: None,
                call_id: None,
            }));
    }
}
