use super::StorageHandle;
use crate::{
    StorageError,
    discord_notice::*,
    repo::discord_notices as repo,
    thread_index::{SnapshotReceipt, SnapshotWrite},
};

impl StorageHandle {
    /// The notices of one page and the sweep's progress, committed together.
    pub fn commit_discord_page(
        &self,
        commit: DiscordPageCommit,
    ) -> Result<DiscordPageOutcome, StorageError> {
        self.lane_job(true, move |c| repo::commit_page(c, &commit))
    }

    pub fn mark_discord_sync_incomplete(
        &self,
        channel: String,
        generation: u64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| {
            repo::mark_sync_incomplete(c, &channel, generation)
        })
    }

    pub fn adopt_discord_notices(
        &self,
        claim: DiscordNoticeClaim,
        snapshot: SnapshotWrite,
        now: i64,
    ) -> Result<Option<SnapshotReceipt>, StorageError> {
        self.lane_job(true, move |c| repo::accept(c, &claim, snapshot, now))
    }

    pub fn obsolete_stale_discord_notices(
        &self,
        thread: String,
        generation: u64,
        policy: u64,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| {
            repo::obsolete_stale(c, &thread, generation, policy)
        })
    }

    /// The owner acted: unattended adoption may run again. `true` when something changed.
    pub fn reset_discord_attention(&self, thread: String) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| repo::reset_attention(c, &thread))
    }

    pub fn discord_scan_state(
        &self,
        channel: String,
    ) -> Result<Option<DiscordScanState>, StorageError> {
        self.lane_job(false, move |c| repo::scan_state(c, &channel))
    }

    pub fn discord_delivery_state(
        &self,
        thread: String,
    ) -> Result<Option<DiscordDeliveryState>, StorageError> {
        self.lane_job(false, move |c| repo::delivery_state(c, &thread))
    }

    pub fn adopted_discord_notice_ids(
        &self,
        ids: Vec<String>,
    ) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| repo::adopted_ids(c, &ids))
    }

    pub fn pending_discord_destinations(&self, after: String) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| repo::pending_destinations(c, &after))
    }

    pub fn pending_discord_notices(
        &self,
        thread: String,
        generation: u64,
        policy: u64,
        limit: usize,
    ) -> Result<Vec<DiscordNotice>, StorageError> {
        self.lane_job(false, move |c| {
            repo::pending_notices(c, &thread, generation, policy, limit)
        })
    }
}
