use super::StorageHandle;
use crate::{
    StorageError,
    github_notice::*,
    repo::github_notices as repo,
    thread_index::{SnapshotReceipt, SnapshotWrite},
};

#[cfg(any(test, feature = "test-support"))]
fn lost_acks() -> std::sync::MutexGuard<'static, Vec<String>> {
    static LOST: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    LOST.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(any(test, feature = "test-support"))]
fn take_lost_ack(run_id: &str) -> bool {
    let mut lost = lost_acks();
    let found = lost.iter().position(|run| run == run_id);
    found.map(|index| lost.remove(index)).is_some()
}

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

    /// Commits the run snapshot, the receipts, the adopted notices and inbox items and, with
    /// notices, the round token together. `None` when all of it was adopted before.
    ///
    /// # Errors
    /// Returns [`StorageError::LaneDeliveryConflict`] when the claim is no longer current.
    pub fn adopt_github_batch(
        &self,
        claim: GithubNoticeClaim,
        snapshot: SnapshotWrite,
        now_ns: i64,
    ) -> Result<Option<SnapshotReceipt>, StorageError> {
        #[cfg(any(test, feature = "test-support"))]
        let run_id = claim.run_id.clone();
        let adopted = self.lane_job(true, move |c| repo::accept(c, &claim, snapshot, now_ns));
        #[cfg(any(test, feature = "test-support"))]
        if adopted.is_ok() && take_lost_ack(&run_id) {
            return Err(StorageError::OutOfRange("lost github adoption ack"));
        }
        adopted
    }

    /// The next adoption of `run_id` commits and then loses its acknowledgement.
    #[cfg(any(test, feature = "test-support"))]
    pub fn lose_next_github_adoption_ack_for_test(&self, run_id: &str) {
        lost_acks().push(run_id.to_owned());
    }

    pub fn github_round_plan(&self, binding_key: String) -> Result<GithubRoundPlan, StorageError> {
        self.lane_job(false, move |c| repo::round_plan(c, &binding_key))
    }

    pub fn adopted_github_notice_ids(&self, ids: Vec<String>) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| repo::adopted_ids(c, &ids))
    }

    pub fn adopted_github_inbox_ids(&self, ids: Vec<String>) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| repo::delivered_inbox_ids(c, &ids))
    }

    pub fn pending_github_destinations(&self, after: String) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| repo::pending_destinations(c, &after))
    }

    /// Whether any notice or inbox item waits for the intake thread.
    pub fn github_delivery_pending(&self, thread: String) -> Result<bool, StorageError> {
        self.lane_job(false, move |c| repo::delivery_pending(c, &thread))
    }
}
