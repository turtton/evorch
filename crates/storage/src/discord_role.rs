//! The durable ledger of Discord member-role changes (ADR 0049 §4).
//!
//! Giving a person the one role the owner chose, or taking it away, is reserved before the request
//! and its result recorded after, so a restart, a second caller or a second parent of the same guild
//! cannot add one. The ledger is neither the reply ledger nor the deletion ledger: its budget (one
//! attempt per bot and guild per window, whatever the direction and the parent), its stop and its
//! exclusion of one member and role are its own. What is stored is opaque: IDs and states.

use crate::StorageError;
use crate::discord_notice::valid_id;

/// Role changes one bot may attempt in one guild within [`DISCORD_ROLE_WINDOW_MS`], giving and
/// taking away together, every parent channel and thread and every project that uses the bot.
pub const DISCORD_ROLE_LIMIT: u32 = 1;
/// The window of that budget. An attempt older than this no longer counts.
pub const DISCORD_ROLE_WINDOW_MS: i64 = 60 * 1000;
/// Most parent channels one attempt holds back notices of its member in.
pub const DISCORD_ROLE_MAX_CHANNELS: usize = 64;

/// Why role changes of a bot in a guild are stopped until the owner lifts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordRolePause {
    /// A request may or may not have changed the member, or its result could not be confirmed, or
    /// the core stopped between the attempt's reservation and its result.
    OutcomeUnknown,
    /// Discord does not accept the bot's credential (`401`).
    Unauthorized,
    /// The bot may not change roles there (`403`).
    Forbidden,
    /// The guild or the bot is no longer the one the binding names.
    Identity,
}

impl DiscordRolePause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OutcomeUnknown => "outcome_unknown",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::Identity => "identity",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "outcome_unknown" => Some(Self::OutcomeUnknown),
            "unauthorized" => Some(Self::Unauthorized),
            "forbidden" => Some(Self::Forbidden),
            "identity" => Some(Self::Identity),
            _ => None,
        }
    }
}

/// One attempt to be reserved before its request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordRoleReservation {
    pub bot_user_id: String,
    /// The guild: with the bot, the scope of the budget and of the stop.
    pub guild_id: String,
    pub member_id: String,
    /// The one role the owner chose for the connection the call came through.
    pub role_id: String,
    /// The state asked for: `true` gives the role, `false` takes it away.
    pub assigned: bool,
    /// The registered parent channel the call came through, for the record.
    pub channel_id: String,
    pub generation: u64,
    pub policy: u64,
    /// The call of the agent that asked, stamped by the runtime.
    pub call_id: String,
    /// The core making the attempt, so a later core can tell a crashed one from its own.
    pub core_epoch: String,
    /// The parent channels of connections that have a rule for the role (the owner's own, or the
    /// chosen one): while the attempt is reserved or of unknown outcome, their notices written by
    /// the member are held back, and what they have pending of the member is retired.
    pub quiet_channels: Vec<String>,
}

impl DiscordRoleReservation {
    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        let bad = |what: &str| StorageError::Serialization(format!("discord role: {what}"));
        if !valid_id(&self.bot_user_id)
            || !valid_id(&self.guild_id)
            || !valid_id(&self.member_id)
            || !valid_id(&self.role_id)
            || !valid_id(&self.channel_id)
            || self.quiet_channels.iter().any(|channel| !valid_id(channel))
        {
            return Err(bad("an ID is not a snowflake"));
        }
        if self.quiet_channels.len() > DISCORD_ROLE_MAX_CHANNELS {
            return Err(bad("too many channels"));
        }
        if self.generation == 0 || self.policy == 0 {
            return Err(bad("requires a generation and a policy"));
        }
        if self.call_id.is_empty() || self.call_id.len() > 128 || self.core_epoch.is_empty() {
            return Err(bad("requires a call and a core"));
        }
        Ok(())
    }
}

/// What reserving an attempt came to. Only `Reserved` allows the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordRoleReserve {
    Reserved {
        attempt_id: i64,
    },
    /// Role changes of this bot in this guild are stopped until the owner lifts it.
    Paused(DiscordRolePause),
    /// The budget of the window is spent.
    BudgetExhausted,
    /// The member and role have a request that is under way or of unknown outcome, or this very call
    /// already made an attempt for them (a redelivery).
    Busy,
}

/// What became of a reserved attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordRoleResult {
    /// Discord changed the member and the member was read again to say so.
    Applied,
    /// Discord certainly did not change the member. The attempt still counts against the budget.
    NotApplied,
    /// Not changed, and the cause stops the bot's role changes in the guild.
    NotAppliedPaused(DiscordRolePause),
    /// Discord may have changed the member, or it could not be confirmed. Nothing is sent again
    /// until the owner lifts the stop.
    Unknown,
}

/// A stored attempt, for inspection by the owner-facing side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordRoleAttempt {
    pub attempt_id: i64,
    pub member_id: String,
    pub role_id: String,
    pub assigned: bool,
    pub state: DiscordRoleAttemptState,
    pub reserved_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordRoleAttemptState {
    Reserved,
    Applied,
    NotApplied,
    Unknown,
    Reconciled,
}

impl DiscordRoleAttemptState {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "reserved" => Some(Self::Reserved),
            "applied" => Some(Self::Applied),
            "not_applied" => Some(Self::NotApplied),
            "unknown" => Some(Self::Unknown),
            "reconciled" => Some(Self::Reconciled),
            _ => None,
        }
    }
}

/// What a tick's successful member lookups showed: the roles the people hold (`(user, role IDs)`,
/// only of lookups that Discord answered with a member, never of a judgement made without one).
/// Committed in the transaction of the page, thread or finding that was judged with them: an open
/// quiet period of a role a person no longer holds ends at `now_ms`, so that what they write later is
/// noticed again. A person whose change is under way, or that was reserved or settled at or after
/// `since_ms` (when the tick began), is left alone, since what the look saw may be older than it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiscordRoleObservation {
    pub members: Vec<(String, Vec<String>)>,
    pub since_ms: i64,
    pub now_ms: i64,
}
