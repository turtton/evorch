use super::StorageHandle;
use crate::{
    StorageError,
    github_candidate::*,
    repo::github_candidates as repo,
    thread_index::{SnapshotReceipt, SnapshotWrite},
};

impl StorageHandle {
    /// Decides whether an item may wait for its binding's lead and stores it. An item that has a
    /// live candidate of the current route keeps it.
    ///
    /// # Errors
    /// Returns an error if the proposal is not one, SQLite access fails or the writer is closed;
    /// nothing is committed then.
    pub fn github_propose(
        &self,
        proposal: GithubProposal,
    ) -> Result<GithubProposeTx, StorageError> {
        self.lane_job(true, move |c| repo::propose(c, &proposal))
    }

    /// The next candidate of a binding and lead that may be shown, with its room of unattended
    /// presentations taken before the lead is woken.
    pub fn reserve_github_candidate(
        &self,
        claim: GithubCandidateClaim,
    ) -> Result<GithubCandidateReservation, StorageError> {
        self.lane_job(true, move |c| repo::reserve(c, &claim))
    }

    /// The first adoption of a reserved candidate: the run snapshot, the receipts and the
    /// delivered state commit together. `None` when this run had adopted it before.
    ///
    /// # Errors
    /// Returns [`StorageError::LaneDeliveryConflict`] when the reservation is no longer current.
    pub fn accept_github_candidate(
        &self,
        accept: GithubCandidateAccept,
        snapshot: SnapshotWrite,
        now_ns: i64,
    ) -> Result<Option<SnapshotReceipt>, StorageError> {
        self.lane_job(true, move |c| repo::accept(c, &accept, snapshot, now_ns))
    }

    /// Records what the lead run that took a candidate answers and queues it for the intake.
    ///
    /// # Errors
    /// Returns an error if an instruction is empty or holds a secret, SQLite access fails or
    /// the writer is closed; nothing is committed then.
    pub fn record_github_reply(
        &self,
        record: GithubReplyRecord,
    ) -> Result<GithubReplyRecorded, StorageError> {
        self.lane_job(true, move |c| repo::record_reply(c, &record))
    }

    /// Lets a reserved candidate wait again. With `hold` it waits for the owner and its room stays
    /// spent. `true` when this core had it reserved.
    pub fn release_github_candidate(
        &self,
        candidate_id: String,
        core_epoch: String,
        hold: bool,
    ) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| {
            repo::release(c, &candidate_id, &core_epoch, hold)
        })
    }

    /// Holds the reservations another core left behind; their room stays spent. Returns how many.
    pub fn settle_orphaned_github_candidates(
        &self,
        core_epoch: String,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| repo::settle_orphans(c, &core_epoch))
    }

    /// The owner acted on a lead: the unattended count of its bindings starts again. `false` when
    /// no route names the thread.
    pub fn note_github_lead_intervention(&self, lead_thread: String) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| repo::note_intervention(c, &lead_thread))
    }

    /// # Errors
    /// Returns an error if the row of the candidate does not decode.
    pub fn github_candidate(
        &self,
        candidate_id: String,
    ) -> Result<Option<GithubCandidateRow>, StorageError> {
        self.lane_job(false, move |c| repo::candidate(c, &candidate_id))
    }

    /// The oldest unheld candidate of one binding waiting for `lead_thread`.
    pub fn github_candidate_next_queued(
        &self,
        binding_key: String,
        lead_thread: String,
    ) -> Result<Option<GithubQueuedCandidate>, StorageError> {
        self.lane_job(false, move |c| {
            repo::next_queued(c, &binding_key, &lead_thread)
        })
    }

    /// The `(binding_key, lead_thread)` pairs with a waiting candidate, after `after`.
    pub fn github_candidate_leads_waiting(
        &self,
        after: Option<(String, String)>,
        limit: usize,
    ) -> Result<Vec<(String, String)>, StorageError> {
        self.lane_job(false, move |c| {
            let (binding, lead) = after.unwrap_or_default();
            repo::leads_waiting(c, (&binding, &lead), limit)
        })
    }

    /// # Errors
    /// Returns an error if the budget row of the binding does not decode.
    pub fn github_candidate_budget(
        &self,
        binding_key: String,
    ) -> Result<GithubCandidateBudget, StorageError> {
        self.lane_job(false, move |c| repo::budget(c, &binding_key))
    }

    /// Whether the run ever took a candidate.
    ///
    /// # Errors
    /// Returns an error if the query fails; that is never "not received".
    pub fn github_candidate_received_by(
        &self,
        run_id: String,
    ) -> Result<GithubCandidateReceived, StorageError> {
        self.lane_job(false, move |c| repo::received_by(c, &run_id))
    }

    /// What the lead run may read of a candidate now.
    pub fn github_lead_read_target(
        &self,
        candidate_id: String,
        lead_run_id: String,
        lead_thread: String,
    ) -> Result<Option<GithubLeadReadTarget>, StorageError> {
        self.lane_job(false, move |c| {
            repo::lead_read_target(c, &candidate_id, &lead_run_id, &lead_thread)
        })
    }

    /// Whether the adoption of this candidate by this run committed, whatever its route or state
    /// is now. It grants nothing.
    pub fn github_candidate_adopted(
        &self,
        candidate_id: String,
        lead_run_id: String,
        generation: u64,
        route_revision: u64,
    ) -> Result<bool, StorageError> {
        self.lane_job(false, move |c| {
            repo::adopted(c, &candidate_id, &lead_run_id, generation, route_revision)
        })
    }
}
