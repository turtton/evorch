//! Public single-writer API of the cluster side of core federation (ADR 0050).
use super::StorageHandle;
use crate::StorageError;
use crate::federation::*;

impl StorageHandle {
    pub fn federation_instance(&self) -> Result<String, StorageError> {
        self.lane_job(false, crate::repo::federation::instance_id)
    }

    pub fn federation_register_peer(
        &self,
        peer_id: String,
        at_ns: i64,
    ) -> Result<PeerRegistration, StorageError> {
        self.lane_job(true, move |c| {
            crate::repo::federation::register_peer(c, &peer_id, at_ns)
        })
    }

    pub fn federation_fetch_journal(
        &self,
        peer_id: String,
        expected_instance: String,
        after_seq: u64,
        max_rows: u32,
        max_bytes: u32,
    ) -> Result<JournalPage, StorageError> {
        self.lane_job(false, move |c| {
            crate::repo::federation::fetch_journal(
                c,
                &peer_id,
                &expected_instance,
                after_seq,
                max_rows,
                max_bytes,
            )
        })
    }

    pub fn federation_lane_states(
        &self,
        peer_id: String,
        expected_instance: String,
        remote_lane_ids: Vec<String>,
        max_bytes: u32,
    ) -> Result<LaneStatesPage, StorageError> {
        self.lane_job(false, move |c| {
            crate::repo::federation::lane_states(
                c,
                &peer_id,
                &expected_instance,
                &remote_lane_ids,
                max_bytes,
            )
        })
    }

    pub fn federation_lead_questions(
        &self,
        peer_id: String,
        expected_instance: String,
        cursor: Option<crate::lane_delivery::LaneQuestionCursor>,
    ) -> Result<crate::lane_delivery::LaneQuestionPage, StorageError> {
        self.lane_job(false, move |c| {
            crate::repo::federation::lead_questions(c, &peer_id, &expected_instance, cursor)
        })
    }

    /// The lane, its relationship and the receipt commit together; the runtime starts the root.
    pub fn federation_open_lane(
        &self,
        open: FederatedOpen,
    ) -> Result<FederatedOpened, StorageError> {
        self.thread_ledger_job(move |c| crate::repo::federation::open_lane(c, &open))
    }

    pub fn federation_send_instruction(
        &self,
        request: FederatedInstruction,
    ) -> Result<OpOutcome, StorageError> {
        self.close_archive_job(move |c| crate::repo::federation::send_instruction(c, &request))
    }

    pub fn federation_close_lane(
        &self,
        request: FederatedClose,
    ) -> Result<(OpOutcome, FederatedEffects), StorageError> {
        self.close_archive_job(move |c| crate::repo::federation::close_lane(c, &request))
    }

    pub fn federation_answer_group(
        &self,
        request: FederatedAnswer,
    ) -> Result<(OpOutcome, FederatedEffects), StorageError> {
        self.lane_job(true, move |c| {
            crate::repo::federation::answer_group(c, &request)
        })
    }
}

impl StorageHandle {
    pub fn federation_require_peer(
        &self,
        peer_id: String,
        expected_instance: String,
    ) -> Result<(), StorageError> {
        self.lane_job(false, move |c| {
            crate::repo::federation::require_peer(c, &peer_id, &expected_instance)
        })
    }
}

impl StorageHandle {
    /// A start that failed but may succeed later (a provider that is unreachable now): the peer
    /// is told once per reason, and the lane stays unblocked so the next recovery scan retries it.
    pub fn federation_note_start_failure(
        &self,
        lane_id: &str,
        reason: &str,
        at_ns: i64,
    ) -> Result<(), StorageError> {
        let (lane_id, reason) = (lane_id.to_owned(), reason.to_owned());
        self.lane_job(true, move |c| {
            crate::repo::federation::note_start_failure(c, &lane_id, &reason, at_ns)
        })
    }
}
