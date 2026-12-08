use super::StorageHandle;
use crate::{StorageError, discord_delete::*, repo::discord_deletes as repo};

impl StorageHandle {
    /// Decide whether a deletion may be attempted and record the attempt before its DELETE.
    /// Settles the attempts a crashed core left reserved first.
    pub fn reserve_discord_delete(
        &self,
        reservation: DiscordDeleteReservation,
        now_ms: i64,
    ) -> Result<DiscordDeleteReserve, StorageError> {
        self.lane_job(true, move |c| repo::reserve(c, &reservation, now_ms))
    }

    /// Record what became of a reserved attempt, and the stop it causes.
    pub fn settle_discord_delete(
        &self,
        attempt_id: i64,
        result: DiscordDeleteResult,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| repo::settle(c, attempt_id, result, now_ms))
    }

    /// Attempts left reserved by another core ended in the dark: they become unknown and stop
    /// their bot's deletions in their parent. Returns how many.
    pub fn settle_orphaned_discord_deletes(
        &self,
        core_epoch: String,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| {
            repo::settle_orphans_tx(c, &core_epoch, now_ms)
        })
    }

    /// The owner's lifting of a stop after a recording failure: what this bot left reserved in
    /// this parent ended in the dark and becomes unknown. Returns how many.
    pub fn settle_open_discord_deletes(
        &self,
        bot: String,
        channel: String,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| {
            repo::settle_open_tx(c, &bot, &channel, now_ms)
        })
    }

    /// Stop the deletions of a bot in a parent channel until the owner lifts it.
    pub fn pause_discord_deletes(
        &self,
        bot: String,
        channel: String,
        reason: DiscordDeletePause,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| {
            repo::pause_deletes(c, &bot, &channel, reason, now_ms)
        })
    }

    /// The owner's explicit lifting. `true` when deletions were stopped. Attempts still reserved in the
    /// scope are closed as unknown first, so their targets stay taken.
    pub fn reenable_discord_deletes(
        &self,
        bot: String,
        channel: String,
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| repo::reenable(c, &bot, &channel, now_ms))
    }

    pub fn discord_delete_pause(
        &self,
        bot: String,
        channel: String,
    ) -> Result<Option<DiscordDeletePause>, StorageError> {
        self.lane_job(false, move |c| repo::pause_state(c, &bot, &channel))
    }

    pub fn discord_delete_attempts(
        &self,
        channel: String,
    ) -> Result<Vec<DiscordDeleteAttempt>, StorageError> {
        self.lane_job(false, move |c| repo::attempts(c, &channel))
    }
}
