//! The comment ledger through the single writer. It holds opaque IDs, a digest and states: no
//! execution or archive authority, so no job takes a foreground admission. The permit also runs
//! under the host's observation lock, which must not wait for the retention gate.

use super::StorageHandle;
use crate::{StorageError, github_comment::*, repo::github_comments as repo};

impl StorageHandle {
    /// Decides in one transaction whether a comment may go out, and records it as `sending` if
    /// so. The repairs of damaged rows are committed with a refusal too.
    ///
    /// # Errors
    /// Returns an error if the request is not one, SQLite access fails or the writer is closed;
    /// nothing is committed then.
    pub fn permit_github_comment(&self, permit: CommentPermit) -> Result<PermitTx, StorageError> {
        self.activity_job(move |c| repo::permit(c, &permit))
    }

    /// Records what came of a `sending` attempt of this core.
    ///
    /// # Errors
    /// Returns [`StorageError::LaneDeliveryConflict`] when the attempt is not a `sending` one of
    /// this core.
    pub fn settle_github_comment(
        &self,
        attempt_id: String,
        core_epoch: String,
        result: CommentResult,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.activity_job(move |c| repo::settle(c, &attempt_id, &core_epoch, result, now_ms))
    }

    /// Settles an attempt for which `gh` was never run.
    ///
    /// # Errors
    /// As [`Self::settle_github_comment`].
    pub fn abandon_github_comment(
        &self,
        attempt_id: String,
        core_epoch: String,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.activity_job(move |c| {
            repo::settle(c, &attempt_id, &core_epoch, CommentResult::NotSent, now_ms)
        })
    }

    /// Makes the `sending` attempts other cores left behind `unknown`. Returns how many.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails or the writer is closed.
    pub fn settle_orphaned_github_comments(
        &self,
        core_epoch: String,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        self.activity_job(move |c| repo::settle_orphaned(c, &core_epoch, now_ms))
    }

    /// Every row of the ledger, oldest first.
    ///
    /// # Errors
    /// Returns an error if SQLite access fails or the writer is closed.
    pub fn github_comment_attempts(&self) -> Result<Vec<CommentAttempt>, StorageError> {
        self.activity_job(repo::attempts)
    }
}
