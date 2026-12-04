use super::StorageHandle;
use crate::{
    StorageError,
    lane_delivery::{LaneClaimRequest, LaneClaimResult, LaneDeliveryNack},
    reminders::*,
    repo::{lane_delivery as outbox, reminders as repo},
    thread_index::{SnapshotReceipt, SnapshotWrite},
};

impl StorageHandle {
    /// Observe before the host reads effective sidebar authority. The host must
    /// hold its sidebar lease through a synchronous create or acceptance.
    pub fn observe_reminder_archive(&self) -> Option<ReminderArchiveFence> {
        Some(ReminderArchiveFence {
            ledger: self.observe_thread_ledger()?,
            close: self.observe_close_cleanup()?,
            current_binding: None,
        })
    }

    pub fn create_reminder(
        &self,
        new: NewReminder,
        now: i64,
        archive: ReminderArchiveFence,
    ) -> Result<Reminder, StorageError> {
        self.lane_job(true, move |c| {
            if !archive.is_current() {
                return Err(StorageError::StaleMutation);
            }
            repo::create(c, &new, now)
        })
    }

    pub fn create_reminder_series(
        &self,
        new: NewReminderSeries,
        now: i64,
        archive: ReminderArchiveFence,
    ) -> Result<Reminder, StorageError> {
        self.lane_job(true, move |c| {
            if !archive.is_current() {
                return Err(StorageError::StaleMutation);
            }
            repo::create_series(c, &new, now)
        })
    }

    pub fn cancel_reminder(
        &self,
        project: String,
        thread: String,
        id: String,
        human: bool,
    ) -> Result<Reminder, StorageError> {
        self.lane_job(true, move |c| {
            repo::cancel(c, &project, &thread, &id, human)
        })
    }

    pub fn reminder(&self, thread: String, id: String) -> Result<Option<Reminder>, StorageError> {
        self.lane_job(false, move |c| repo::get(c, &thread, &id))
    }

    pub fn has_undelivered_reminder(&self, thread: String) -> Result<bool, StorageError> {
        self.lane_job(false, move |c| repo::has_undelivered(c, &thread))
    }

    pub fn promote_due_reminders_page(
        &self,
        now: i64,
        startup: bool,
    ) -> Result<usize, StorageError> {
        Ok(self.promote_due_reminders(now, startup)?.len())
    }

    pub fn promote_due_reminders(
        &self,
        now: i64,
        startup: bool,
    ) -> Result<Vec<ReminderChange>, StorageError> {
        self.lane_job(true, move |c| repo::promote_due_page(c, now, startup))
    }

    pub fn has_earlier_reminder_delivery_work(
        &self,
        thread: String,
        pr: bool,
    ) -> Result<bool, StorageError> {
        self.lane_job(false, move |c| repo::has_earlier_work(c, &thread, pr))
    }

    pub fn has_pending_reminder(&self, thread: String) -> Result<bool, StorageError> {
        self.lane_job(false, move |c| repo::has_pending(c, &thread))
    }

    pub fn note_reminder_delay(
        &self,
        thread: String,
        delay: ReminderDelay,
    ) -> Result<Vec<ReminderChange>, StorageError> {
        self.lane_job(true, move |c| repo::note_delay(c, &thread, delay))
    }

    pub fn claim_reminder(
        &self,
        request: LaneClaimRequest,
    ) -> Result<LaneClaimResult<ReminderNoticeRef>, StorageError> {
        self.lane_job(true, move |c| outbox::claim(c, request))
    }

    pub fn validate_reminder_claim(
        &self,
        claim: ReminderClaim,
        now: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(false, move |c| outbox::validate_claim(c, &claim, now))
    }

    pub fn reminder_received_ids(&self, claim: ReminderClaim) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| outbox::receipt_ids(c, &claim))
    }

    pub fn accept_reminder(
        &self,
        claim: ReminderClaim,
        snapshot: SnapshotWrite,
        now: i64,
        archive: ReminderArchiveFence,
    ) -> Result<Option<SnapshotReceipt>, StorageError> {
        // Reminder receipts do not change lane close or progress. Check the close
        // stamp as the writer starts, not via a job that would revoke it itself.
        self.lane_job(true, move |c| {
            if !archive.is_current() {
                return Err(StorageError::StaleMutation);
            }
            outbox::accept_delivery(c, &claim, snapshot, now, false)
        })
    }

    pub fn ack_reminder(&self, claim: ReminderClaim, now: i64) -> Result<(), StorageError> {
        self.lane_job(true, move |c| outbox::ack(c, &claim, now))
    }

    pub fn nack_reminder(
        &self,
        claim: ReminderClaim,
        reason: LaneDeliveryNack,
        now: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| outbox::nack(c, &claim, reason, now))
    }

    pub fn recovery_reminder(
        &self,
        thread: String,
        root: String,
    ) -> Result<Option<Reminder>, StorageError> {
        self.lane_job(false, move |c| repo::recovery_reminder(c, &thread, &root))
    }

    pub fn fail_reminder(
        &self,
        claim: ReminderClaim,
        revision: u64,
        failure: ReminderFailure,
        now: i64,
        archive: ReminderArchiveFence,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| {
            if !archive.is_current() {
                return Err(StorageError::StaleMutation);
            }
            repo::fail(c, &claim, revision, failure, now)
        })
    }
}
