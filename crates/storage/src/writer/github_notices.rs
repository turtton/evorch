use super::StorageHandle;
use crate::{
    StorageError,
    github_notice::*,
    repo::github_notices as repo,
    thread_index::{SnapshotReceipt, SnapshotWrite},
};

impl StorageHandle {
    /// Commits what one polling round found: the scan positions, the new notices and the next
    /// round token. Nothing is written when the binding or its thread moved on.
    ///
    /// # Errors
    /// Returns an error if a notice cannot be stored, SQLite access fails or the writer is
    /// closed; nothing is committed then, scan positions included.
    pub fn github_commit_round(&self, commit: RoundCommit) -> Result<GithubRoundTx, StorageError> {
        self.lane_job(true, move |c| repo::commit_round(c, &commit))
    }

    /// Takes the pending notices of a binding for a live intake run and uses one wake slot for
    /// them. The notices stay pending until [`Self::adopt_github_batch`].
    ///
    /// # Errors
    /// Returns an error if SQLite access fails or the writer is closed; nothing is committed
    /// then, so no slot is used.
    pub fn github_claim_notices(
        &self,
        request: ClaimRequest,
    ) -> Result<GithubClaimTx, StorageError> {
        self.lane_job(true, move |c| repo::claim(c, &request))
    }

    /// Commits the run snapshot, the receipts, the adopted notices and the round token
    /// together. `None` when every notice was adopted before.
    ///
    /// # Errors
    /// Returns [`StorageError::LaneDeliveryConflict`] when the claim is no longer current.
    pub fn adopt_github_batch(
        &self,
        claim: GithubNoticeClaim,
        snapshot: SnapshotWrite,
        now_ns: i64,
    ) -> Result<Option<SnapshotReceipt>, StorageError> {
        self.lane_job(true, move |c| repo::accept(c, &claim, snapshot, now_ns))
    }

    pub fn github_round_plan(&self, binding_key: String) -> Result<GithubRoundPlan, StorageError> {
        self.lane_job(false, move |c| repo::round_plan(c, &binding_key))
    }

    pub fn adopted_github_notice_ids(&self, ids: Vec<String>) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| repo::adopted_ids(c, &ids))
    }

    pub fn pending_github_destinations(&self, after: String) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| repo::pending_destinations(c, &after))
    }

    /// Whether any notice waits for the intake thread.
    pub fn github_delivery_pending(&self, thread: String) -> Result<bool, StorageError> {
        self.lane_job(false, move |c| repo::delivery_pending(c, &thread))
    }
}
