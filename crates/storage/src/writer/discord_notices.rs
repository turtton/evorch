use super::StorageHandle;
use crate::{
    StorageError,
    discord_notice::*,
    discord_role::DiscordRoleObservation,
    repo::{discord_notices as repo, discord_threads as threads},
    thread_index::{SnapshotReceipt, SnapshotWrite},
};

impl StorageHandle {
    /// The notices of one page and the sweep's progress, committed together.
    pub fn commit_discord_page(
        &self,
        commit: DiscordPageCommit,
    ) -> Result<DiscordPageOutcome, StorageError> {
        self.commit_discord_page_observing(commit, DiscordRoleObservation::default())
    }

    /// [`Self::commit_discord_page`] together with what the member lookups made for the page
    /// showed, in the same transaction.
    pub fn commit_discord_page_observing(
        &self,
        commit: DiscordPageCommit,
        observation: DiscordRoleObservation,
    ) -> Result<DiscordPageOutcome, StorageError> {
        self.lane_job(true, move |c| repo::commit_page(c, &commit, &observation))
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

    /// Every source of the intake thread is no longer known to be complete.
    pub fn mark_discord_thread_sync_incomplete(
        &self,
        thread: String,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| repo::mark_thread_sync_incomplete(c, &thread))
    }

    pub fn adopt_discord_notices(
        &self,
        claim: DiscordNoticeClaim,
        snapshot: SnapshotWrite,
        now: i64,
    ) -> Result<Option<SnapshotReceipt>, StorageError> {
        self.lane_job(true, move |c| repo::accept(c, &claim, snapshot, now))
    }

    /// [`Self::adopt_discord_notices`] for a batch that also carries the outcomes the lead
    /// recorded for candidates this intake run proposed (the notices may be none). One snapshot,
    /// one count against the intake's unattended room, and the receipts of both kinds together.
    pub fn adopt_discord_batch(
        &self,
        claim: DiscordNoticeClaim,
        outcomes: Vec<crate::discord_candidate::DiscordPendingOutcome>,
        snapshot: SnapshotWrite,
        now: i64,
    ) -> Result<Option<SnapshotReceipt>, StorageError> {
        self.lane_job(true, move |c| {
            repo::accept_with_outcomes(c, &claim, &outcomes, snapshot, now)
        })
    }

    /// Retire what a change the host confirmed left behind: the sources of its saved ledger are
    /// `confirmed`, `issued_through` the highest generation it had issued (see
    /// `repo::retire_sources`). Idempotent; a list drawn before a source moved on retires nothing
    /// of it.
    pub fn retire_discord_sources(
        &self,
        confirmed: Vec<DiscordSourceEpoch>,
        issued_through: u64,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| {
            repo::retire_sources(c, &confirmed, issued_through)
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

    /// Up to `limit` pending notices of the intake, taking turns between its sources.
    pub fn pending_discord_notices(
        &self,
        thread: String,
        current: Vec<DiscordSourceEpoch>,
        limit: usize,
    ) -> Result<DiscordPendingBatch, StorageError> {
        self.lane_job(true, move |c| {
            repo::pending_notices(c, &thread, &current, limit)
        })
    }

    /// What a ledger made again must keep above.
    pub fn discord_high_water(&self) -> Result<DiscordHighWater, StorageError> {
        self.lane_job(false, repo::high_water)
    }

    /// Thread discovery begins for a source under its current connection: the time before which
    /// no thread is a new one is stored once. `true` when this call stored it.
    pub fn begin_discord_thread_discovery(
        &self,
        channel: String,
        destination: String,
        generation: u64,
        policy: u64,
        floor_ms: i64,
    ) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| {
            threads::begin_discovery(c, &channel, &destination, generation, policy, floor_ms)
        })
    }

    /// New threads of a source and their discovery notices, committed together.
    pub fn commit_discord_threads(
        &self,
        commit: DiscordThreadsCommit,
    ) -> Result<DiscordThreadsOutcome, StorageError> {
        self.commit_discord_threads_observing(commit, DiscordRoleObservation::default())
    }

    /// [`Self::commit_discord_threads`] together with what the scan's member lookups showed.
    pub fn commit_discord_threads_observing(
        &self,
        commit: DiscordThreadsCommit,
        observation: DiscordRoleObservation,
    ) -> Result<DiscordThreadsOutcome, StorageError> {
        self.lane_job(true, move |c| {
            threads::commit_findings(c, &commit, &observation)
        })
    }

    /// One page of a subscribed thread and its cursor, committed together.
    pub fn commit_discord_thread_page(
        &self,
        page: DiscordThreadPage,
    ) -> Result<DiscordThreadPageOutcome, StorageError> {
        self.commit_discord_thread_page_observing(page, DiscordRoleObservation::default())
    }

    /// [`Self::commit_discord_thread_page`] together with what the lookups made for it showed.
    pub fn commit_discord_thread_page_observing(
        &self,
        page: DiscordThreadPage,
        observation: DiscordRoleObservation,
    ) -> Result<DiscordThreadPageOutcome, StorageError> {
        self.lane_job(true, move |c| {
            threads::commit_thread_page(c, &page, &observation)
        })
    }

    /// Store the wish to follow a thread, or to stop following it (idempotent).
    pub fn set_discord_thread_subscription(
        &self,
        change: DiscordSubscriptionChange,
    ) -> Result<DiscordSubscription, StorageError> {
        self.lane_job(true, move |c| threads::set_subscription(c, &change))
    }

    /// Record that a thread was judged again and is hidden or gone: it stops being delivered. With
    /// `subscription`, only while the thread is still at that subscription: a look at Discord that
    /// began under an earlier wish says nothing about a later one.
    pub fn settle_discord_thread(
        &self,
        channel: String,
        generation: u64,
        policy: u64,
        thread: String,
        settlement: DiscordThreadSettlement,
        subscription: Option<u64>,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| {
            threads::settle_thread(
                c,
                &channel,
                generation,
                policy,
                &thread,
                settlement,
                subscription,
            )
        })
    }

    pub fn discord_known_threads(
        &self,
        channel: String,
        generation: u64,
        policy: u64,
    ) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| {
            threads::known_threads(c, &channel, generation, policy)
        })
    }

    pub fn discord_subscribed_threads(
        &self,
        channel: String,
        generation: u64,
    ) -> Result<Vec<DiscordThreadRow>, StorageError> {
        self.lane_job(false, move |c| {
            threads::subscribed_threads(c, &channel, generation)
        })
    }

    pub fn discord_thread_row(
        &self,
        channel: String,
        generation: u64,
        thread: String,
    ) -> Result<Option<DiscordThreadRow>, StorageError> {
        self.lane_job(false, move |c| {
            threads::thread_row(c, &channel, generation, &thread)
        })
    }
}
