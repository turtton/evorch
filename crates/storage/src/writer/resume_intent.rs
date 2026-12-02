use super::{Command, IntentReplyTx, StorageHandle};
use crate::{
    StorageError,
    resume_intent::IntentCommitError,
    thread_index::{SnapshotApiError, SnapshotReceipt},
};
use std::sync::mpsc;

pub(super) enum SnapshotIntentExpectation {
    Ordinary(Option<String>),
    Incarnation(String),
    Revision(String, u64),
}

impl StorageHandle {
    /// A FULL durable update of an already registered incarnation. `terminal`
    /// selects retirement or an unregistered stop, with their existing CAS.
    pub fn save_live_resume_intent(
        &self,
        record: crate::resume_intent::ResumeIntentRecord,
        terminal: Option<bool>,
    ) -> Result<crate::resume_intent::LiveResumeIntentWrite, StorageError> {
        self.resume_intent_request(|reply| Command::SaveLiveResumeIntent(record, terminal, reply))
    }

    /// ACK means the single writer committed the intent to WAL with
    /// `synchronous=FULL`, after flushing earlier buffered usage. It does not
    /// checkpoint the database.
    pub fn save_resume_intent(
        &self,
        record: crate::resume_intent::ResumeIntentRecord,
        expected_incarnation: Option<String>,
    ) -> Result<(), StorageError> {
        self.resume_intent_request(|reply| {
            Command::SaveResumeIntent(record, expected_incarnation, reply)
        })
    }

    /// Retire only this completed incarnation. An already-replaced incarnation
    /// is a typed no-op, never permission to modify its successor's replay state.
    /// `Saved` means a FULL synchronous WAL commit.
    pub fn retire_resume_intent(
        &self,
        record: crate::resume_intent::ResumeIntentRecord,
    ) -> Result<crate::resume_intent::ResumeIntentWriteOutcome, StorageError> {
        self.resume_intent_request(|reply| Command::RetireResumeIntent(record, reply))
    }

    /// Call only while the runtime's A/R fence proves this execution is not
    /// registered and prevents registration. A replaced row is left unchanged;
    /// missing/tombstoned rows and persistence failures are not successful stops.
    /// `Saved` means a FULL synchronous WAL commit.
    pub fn stop_unregistered_resume_intent(
        &self,
        record: crate::resume_intent::ResumeIntentRecord,
    ) -> Result<crate::resume_intent::ResumeIntentWriteOutcome, StorageError> {
        self.resume_intent_request(|reply| Command::StopUnregisteredResumeIntent(record, reply))
    }

    /// Consume a checkpoint and admit its new incarnation atomically. The writer
    /// returns the receipt after a FULL synchronous WAL commit of both records.
    /// Failure to flush preceding usage is reported before either write starts.
    pub fn save_snapshot_bundle_with_resume_intent(
        &self,
        write: &crate::thread_index::SnapshotWrite,
        record: crate::resume_intent::ResumeIntentRecord,
        expected_incarnation: Option<String>,
    ) -> Result<SnapshotReceipt, IntentCommitError<SnapshotApiError>> {
        self.snapshot_intent_request(false, |reply| {
            Command::SaveSnapshotBundleWithResumeIntent(
                Box::new(write.clone()),
                record,
                SnapshotIntentExpectation::Ordinary(expected_incarnation),
                reply,
            )
        })
    }

    /// Consume a snapshot only while its registered predecessor owns the
    /// durable intent. An incarnation mismatch is returned as `StaleMutation`.
    pub fn save_snapshot_bundle_replacing_resume_intent(
        &self,
        write: &crate::thread_index::SnapshotWrite,
        record: crate::resume_intent::ResumeIntentRecord,
        expected_incarnation: String,
    ) -> Result<SnapshotReceipt, IntentCommitError<SnapshotApiError>> {
        self.snapshot_intent_request(false, |reply| {
            Command::SaveSnapshotBundleWithResumeIntent(
                Box::new(write.clone()),
                record,
                SnapshotIntentExpectation::Incarnation(expected_incarnation),
                reply,
            )
        })
    }

    /// Manual Continue after a recovery release must fence same-incarnation
    /// Stop/release revisions as well as snapshot consumption, in one FULL
    /// synchronous WAL commit.
    pub fn save_snapshot_bundle_with_fenced_resume_intent(
        &self,
        write: &crate::thread_index::SnapshotWrite,
        record: crate::resume_intent::ResumeIntentRecord,
        expected_incarnation: String,
        expected_revision: u64,
    ) -> Result<SnapshotReceipt, SnapshotApiError> {
        self.snapshot_intent_request(true, |reply| {
            Command::SaveSnapshotBundleWithResumeIntent(
                Box::new(write.clone()),
                record,
                SnapshotIntentExpectation::Revision(expected_incarnation, expected_revision),
                reply,
            )
        })
        .map_err(IntentCommitError::into_write_error)
    }

    /// Human recovery Continue preserves the ordinary evidence/input transaction
    /// while fencing the released revision and admitting its successor atomically.
    pub fn save_recovery_continue(
        &self,
        write: &crate::thread_index::SnapshotWrite,
        rows: &[crate::ReviewEvidenceRow],
        consumed_reference_id: Option<&str>,
        host_inputs: &crate::HostInputWrite,
        fence: crate::resume_intent::RecoveryContinueFence,
    ) -> Result<
        (
            crate::thread_index::SnapshotReceipt,
            Vec<crate::HostInputTransition>,
        ),
        crate::thread_index::SnapshotApiError,
    > {
        if fence.record.run_id != write.record.run_id
            || fence.record.incarnation.is_empty()
            || fence.record.incarnation == fence.expected_incarnation
        {
            return Err(
                StorageError::Serialization("recovery Continue identity mismatch".into()).into(),
            );
        }
        self.snapshot_request(|reply| {
            Command::SaveSnapshotBundleWithEvidence(
                Box::new(write.clone()),
                rows.to_vec(),
                Vec::new(),
                consumed_reference_id.map(String::from),
                host_inputs.clone(),
                Some(fence),
                None,
                reply,
            )
        })
    }

    fn resume_intent_request<T>(
        &self,
        command: impl FnOnce(IntentReplyTx<T>) -> Command,
    ) -> Result<T, StorageError> {
        Self::assert_requests_allowed();
        self.intent_request(true, command, |error| Some(error))
            .map_err(IntentCommitError::into_write_error)
    }

    fn snapshot_intent_request(
        &self,
        retain_if_unsent: bool,
        command: impl FnOnce(IntentReplyTx<SnapshotReceipt, SnapshotApiError>) -> Command,
    ) -> Result<SnapshotReceipt, IntentCommitError<SnapshotApiError>> {
        self.intent_request(retain_if_unsent, command, |error| match error {
            SnapshotApiError::Storage(error) => Some(error),
            _ => None,
        })
    }

    fn intent_request<T, E: From<StorageError>>(
        &self,
        retain_if_unsent: bool,
        command: impl FnOnce(IntentReplyTx<T, E>) -> Command,
        storage_error: impl FnOnce(&E) -> Option<&StorageError>,
    ) -> Result<T, IntentCommitError<E>> {
        let mut admission = self.request_admission();
        let (reply, result) = mpsc::channel();
        let command = command(reply);
        #[cfg(feature = "test-support")]
        let sent = match &command {
            Command::SaveResumeIntent(record, ..) => self
                .3
                .resume_intent_sent
                .lock()
                .unwrap()
                .clone()
                .map(|observer| (observer, record.run_id.clone())),
            _ => None,
        };
        let outcome = self
            .0
            .send(command)
            .map_err(|_| IntentCommitError::NotSent)
            .and_then(|()| {
                #[cfg(feature = "test-support")]
                if let Some((observer, run)) = sent {
                    observer(&run);
                }
                result
                    .recv()
                    .map_err(|_| IntentCommitError::Write(StorageError::WriterClosed.into()))
            })
            .and_then(|r| r);
        // Ordinary snapshot admission used to fail before the snapshot request
        // if its pre-flush could not be sent. Once sent, a lost reply does not
        // establish that the command had no effect.
        match &outcome {
            Err(IntentCommitError::NotSent) if retain_if_unsent => {
                Self::retain_persistence_failure(&mut admission, &StorageError::WriterClosed);
            }
            Err(IntentCommitError::Write(error)) => {
                if let Some(error) = storage_error(error) {
                    Self::retain_persistence_failure(&mut admission, error);
                }
            }
            _ => {}
        }
        outcome
    }
}
