use super::StorageHandle;
use crate::{StorageError, discord_reply::*, repo::discord_replies as repo};

impl StorageHandle {
    /// Decide whether a reply may be attempted and record the attempt before its POST.
    /// Settles the attempts a crashed core left reserved first.
    pub fn reserve_discord_reply(
        &self,
        reservation: DiscordReplyReservation,
        now_ms: i64,
    ) -> Result<DiscordReplyReserve, StorageError> {
        self.lane_job(true, move |c| repo::reserve(c, &reservation, now_ms))
    }

    /// Record what became of a reserved attempt, and the stop it causes.
    pub fn settle_discord_reply(
        &self,
        attempt_id: i64,
        result: DiscordReplyResult,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| repo::settle(c, attempt_id, result, now_ms))
    }

    /// Attempts left reserved by another core ended in the dark: they become unknown and
    /// stop their bot's replies. Returns how many.
    pub fn settle_orphaned_discord_replies(
        &self,
        core_epoch: String,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| {
            repo::settle_orphans_tx(c, &core_epoch, now_ms)
        })
    }

    /// The owner's re-enabling after a recording failure: what this bot left reserved in this
    /// channel ended in the dark and becomes unknown. Returns how many.
    pub fn settle_open_discord_replies(
        &self,
        bot: String,
        channel: String,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| {
            repo::settle_open_tx(c, &bot, &channel, now_ms)
        })
    }

    /// Stop the replies of a bot in a channel until the owner re-enables them.
    pub fn pause_discord_replies(
        &self,
        bot: String,
        channel: String,
        reason: DiscordReplyPause,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| {
            repo::pause_replies(c, &bot, &channel, reason, now_ms)
        })
    }

    /// The owner's explicit re-enabling. `true` when replies were stopped.
    pub fn reenable_discord_replies(
        &self,
        bot: String,
        channel: String,
    ) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| repo::reenable(c, &bot, &channel))
    }

    pub fn discord_reply_pause(
        &self,
        bot: String,
        channel: String,
    ) -> Result<Option<DiscordReplyPause>, StorageError> {
        self.lane_job(false, move |c| repo::pause_state(c, &bot, &channel))
    }

    pub fn discord_reply_attempts(
        &self,
        channel: String,
    ) -> Result<Vec<DiscordReplyAttempt>, StorageError> {
        self.lane_job(false, move |c| repo::attempts(c, &channel))
    }
}
