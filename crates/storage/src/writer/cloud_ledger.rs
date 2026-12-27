//! The cloud lane records through the single writer (ADR 0056).

use super::StorageHandle;
use crate::StorageError;
use crate::cloud_ledger::{
    CloudRestore, Epoch, Incarnation, IncarnationRefusal, LedgerCorrupt, NewCloudStart,
    OutcomeRefusal, RestoreMark, RestoreTimeUnreadable, StartKey, StartOutcomeTag, StartRecord,
    StartRefusal, StartState, WaiverProvenance, WaiverRecord, WaiverRefusal, WaiverTarget,
};
use crate::repo::cloud_ledger;

impl StorageHandle {
    /// Opens the next restore epoch and returns every cloud ledger row as of that moment.
    /// Records of earlier epochs are not changed.
    ///
    /// # Errors
    /// An SQL failure or a closed writer. A row that does not decode is not an error.
    pub fn begin_cloud_restore(
        &self,
        at_ns: i64,
    ) -> Result<Result<CloudRestore, LedgerCorrupt>, StorageError> {
        self.lane_job(true, move |conn| cloud_ledger::begin_restore(conn, at_ns))
    }

    /// The first restore after `epoch`, or `None` when there was none since.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn first_cloud_restore_after(
        &self,
        epoch: Epoch,
    ) -> Result<Result<Option<RestoreMark>, RestoreTimeUnreadable>, StorageError> {
        self.lane_job(false, move |conn| {
            cloud_ledger::first_restore_after(conn, epoch)
        })
    }

    /// Records incarnation 1 of a bound lane; a retry with the same name returns it.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn record_first_cloud_incarnation(
        &self,
        thread_id: String,
        env_name: String,
        epoch: Epoch,
        at_ns: i64,
    ) -> Result<Result<Incarnation, IncarnationRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::record_first_incarnation(conn, &thread_id, &env_name, epoch, at_ns)
        })
    }

    /// Records a create, fork or wake. Send it only after this returned a record. Every call
    /// is a new operation.
    ///
    /// # Errors
    /// An SQL failure, a failure of the random source or a closed writer.
    pub fn record_cloud_start(
        &self,
        start: NewCloudStart,
    ) -> Result<Result<StartRecord, StartRefusal>, StorageError> {
        self.lane_job(true, move |conn| cloud_ledger::record_start(conn, &start))
    }

    /// Appends what became of a recorded start.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    pub fn record_cloud_start_outcome(
        &self,
        key: StartKey,
        outcome: StartOutcomeTag,
        at_ns: i64,
    ) -> Result<Result<StartState, OutcomeRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::record_outcome(conn, &key, outcome, at_ns)
        })
    }

    /// Records a human's waiver of a start whose outcome is unknown.
    ///
    /// # Errors
    /// An SQL failure, a `client_id` outside 1 to 256 characters, a failure of the random
    /// source or a closed writer.
    pub fn record_cloud_waiver(
        &self,
        target: WaiverTarget,
        by: WaiverProvenance,
        at_ns: i64,
    ) -> Result<Result<WaiverRecord, WaiverRefusal>, StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::record_waiver(conn, &target, &by, at_ns)
        })
    }

    /// Binds a lane thread to a cloud environment, which no product path does yet.
    ///
    /// # Errors
    /// An SQL failure or a closed writer.
    #[cfg(feature = "test-support")]
    pub fn bind_cloud_for_test(
        &self,
        thread_id: String,
        lane_id: String,
        provider: crate::cloud_ledger::ProviderTag,
        project_key: String,
        at_ns: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |conn| {
            cloud_ledger::bind_for_test(conn, &thread_id, &lane_id, provider, &project_key, at_ns)
        })
    }
}
