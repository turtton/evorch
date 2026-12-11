//! The source adapters share the runtime flight, pending slot and lifecycle.
use super::*;
use storage::{StorageError, StorageHandle, pull_request_auto_fix::PrDeliveryClaim};
#[derive(Clone)]
pub(crate) enum DeliveryClaim {
    Lane(LaneDeliveryClaim),
    PullRequest(PrDeliveryClaim),
    Reminder(storage::reminders::ReminderClaim),
    Federation(storage::federation_link::FederationDeliveryClaim),
}
macro_rules! field {
    ($self:ident, $field:ident) => {
        match $self {
            Self::Lane(c) => &c.$field,
            Self::PullRequest(c) => &c.$field,
            Self::Reminder(c) => &c.$field,
            Self::Federation(c) => &c.$field,
        }
    };
}
impl DeliveryClaim {
    pub(crate) fn notification_ids(&self) -> Vec<String> {
        match self {
            Self::Lane(c) => c
                .notifications
                .iter()
                .map(|n| n.notification_id.clone())
                .collect(),
            Self::PullRequest(c) => c
                .notifications
                .iter()
                .map(|n| n.notification_id.clone())
                .collect(),
            Self::Reminder(c) => c
                .notifications
                .iter()
                .map(|n| n.notification_id.clone())
                .collect(),
            Self::Federation(c) => c
                .notifications
                .iter()
                .map(|n| n.notification_id.clone())
                .collect(),
        }
    }

    pub fn lane(&self) -> Option<&LaneDeliveryClaim> {
        if let Self::Lane(c) = self {
            Some(c)
        } else {
            None
        }
    }
    pub fn reminder(&self) -> Option<&storage::reminders::ReminderClaim> {
        if let Self::Reminder(claim) = self {
            Some(claim)
        } else {
            None
        }
    }
    pub fn owner(&self) -> &LaneDeliveryOwner {
        field!(self, owner)
    }
    pub fn token(&self) -> &str {
        field!(self, token)
    }
    pub fn destination_epoch(&self) -> u64 {
        *field!(self, destination_epoch)
    }
    pub fn record_failure(
        &self,
        store: &StorageHandle,
        attempt: storage::lane_delivery::LaneRecoveryAttempt,
        now: i64,
        kind: storage::lane_delivery::LaneRecoveryFailureKind,
    ) -> Result<storage::lane_delivery::LaneRecoveryFailure, StorageError> {
        match self {
            Self::Lane(c) => store.record_lane_recovery_failure_of(c.clone(), attempt, now, kind),
            Self::PullRequest(c) => {
                store.record_pr_recovery_failure_of(c.clone(), attempt, now, kind)
            }
            Self::Reminder(_) | Self::Federation(_) => {
                store.record_lane_destination_recovery_failure_of(attempt, now, kind)
            }
        }
    }
    pub fn lease_until_ns(&self) -> i64 {
        *field!(self, lease_until_ns)
    }
    pub fn completed_root_wake(&self) -> bool {
        *field!(self, completed_root_wake)
    }
    pub fn len(&self) -> usize {
        match self {
            Self::Lane(c) => c.notifications.len(),
            Self::PullRequest(c) => c.notifications.len(),
            Self::Reminder(c) => c.notifications.len(),
            Self::Federation(c) => c.notifications.len(),
        }
    }
    pub fn received_ids(&self, store: &StorageHandle) -> Result<Vec<String>, StorageError> {
        match self {
            Self::Lane(c) => store.lane_delivery_received_ids(c.clone()),
            Self::PullRequest(c) => store.pr_delivery_receipt_ids(c.clone()),
            Self::Reminder(c) => store.reminder_received_ids(c.clone()),
            Self::Federation(c) => store.federation_received_ids(c.clone()),
        }
    }
    pub fn ack(&self, store: &StorageHandle, now: i64) -> Result<(), StorageError> {
        match self {
            Self::Lane(c) => store.ack_lane_delivery(c.clone(), now),
            Self::PullRequest(c) => store.ack_pr_delivery(c.clone(), now),
            Self::Reminder(c) => store.ack_reminder(c.clone(), now),
            Self::Federation(c) => store.ack_federation_delivery(c.clone(), now),
        }
    }
    pub fn nack(
        &self,
        store: &StorageHandle,
        reason: LaneDeliveryNack,
        now: i64,
    ) -> Result<(), StorageError> {
        match self {
            Self::Lane(c) => store.nack_lane_delivery(c.clone(), reason, now),
            Self::PullRequest(c) => store.nack_pr_delivery(c.clone(), reason, now),
            Self::Reminder(c) => store.nack_reminder(c.clone(), reason, now),
            Self::Federation(c) => store.nack_federation_delivery(c.clone(), reason, now),
        }
    }
    pub fn check_nudge(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
        flush: bool,
    ) -> Result<(), Refusal> {
        match self {
            Self::Lane(c) => runtime.check_nudge_target_classified(target, c, flush),
            Self::PullRequest(_) | Self::Reminder(_) | Self::Federation(_) => Ok(()),
        }
    }
}
