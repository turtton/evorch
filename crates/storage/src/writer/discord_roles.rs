use super::StorageHandle;
use crate::{StorageError, discord_role::*, repo::discord_roles as repo};

impl StorageHandle {
    /// Decide whether a role change may be attempted and record the attempt before its request.
    /// Settles the attempts a crashed core left reserved first, and retires the pending notices of
    /// the member that the connections with a rule for the role hold.
    pub fn reserve_discord_role(
        &self,
        reservation: DiscordRoleReservation,
        now_ms: i64,
    ) -> Result<DiscordRoleReserve, StorageError> {
        self.lane_job(true, move |c| repo::reserve(c, &reservation, now_ms))
    }

    /// Record what became of a reserved attempt, and the stop it causes.
    pub fn settle_discord_role(
        &self,
        attempt_id: i64,
        result: DiscordRoleResult,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| repo::settle(c, attempt_id, result, now_ms))
    }

    /// Attempts left reserved by another core ended in the dark: they become unknown and stop
    /// their bot's role changes in their guild. Returns how many.
    pub fn settle_orphaned_discord_roles(
        &self,
        core_epoch: String,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| {
            repo::settle_orphans_tx(c, &core_epoch, now_ms)
        })
    }

    /// The owner's lifting of a stop after a recording failure: what this bot left reserved in
    /// this guild ended in the dark and becomes unknown. Returns how many.
    pub fn settle_open_discord_roles(
        &self,
        bot: String,
        guild: String,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| repo::settle_open_tx(c, &bot, &guild, now_ms))
    }

    /// People a look at Discord just showed with the roles they hold (`(user, role IDs)`): an open
    /// quiet period of a role one of them does not hold ends now, unless a change for them is still
    /// under way or was reserved or settled since the look began. Returns how many periods ended.
    pub fn observe_discord_members(
        &self,
        channel: String,
        observation: DiscordRoleObservation,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| {
            repo::observe_members(c, &channel, &observation)
        })
    }

    /// Stop the role changes of a bot in a guild until the owner lifts it.
    pub fn pause_discord_roles(
        &self,
        bot: String,
        guild: String,
        reason: DiscordRolePause,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.lane_job(true, move |c| {
            repo::pause_roles(c, &bot, &guild, reason, now_ms)
        })
    }

    /// The owner's explicit lifting. `true` when role changes were stopped. Attempts still reserved
    /// in the scope are closed as unknown first, and every unknown one as looked at.
    pub fn reenable_discord_roles(
        &self,
        bot: String,
        guild: String,
        now_ms: i64,
    ) -> Result<bool, StorageError> {
        self.lane_job(true, move |c| repo::reenable(c, &bot, &guild, now_ms))
    }

    /// The owner's configuration of `channel` no longer quiets the roles whose periods are open (it quiets
    /// only `quieting_roles`): those periods end now. Returns how many ended.
    pub fn end_discord_quiet_without_rule(
        &self,
        channel: String,
        quieting_roles: Vec<String>,
        now_ms: i64,
    ) -> Result<usize, StorageError> {
        self.lane_job(true, move |c| {
            repo::end_without_rule(c, &channel, &quieting_roles, now_ms)
        })
    }

    pub fn discord_role_pause(
        &self,
        bot: String,
        guild: String,
    ) -> Result<Option<DiscordRolePause>, StorageError> {
        self.lane_job(false, move |c| repo::pause_state(c, &bot, &guild))
    }

    /// The members whose notices the connection of `channel` holds back now.
    pub fn discord_role_quiet_members(&self, channel: String) -> Result<Vec<String>, StorageError> {
        self.lane_job(false, move |c| repo::quiet_members(c, &channel))
    }

    pub fn discord_role_attempts(
        &self,
        guild: String,
    ) -> Result<Vec<DiscordRoleAttempt>, StorageError> {
        self.lane_job(false, move |c| repo::attempts(c, &guild))
    }
}
