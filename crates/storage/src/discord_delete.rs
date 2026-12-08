//! The durable ledger of Discord message deletions (ADR 0049 §4).
//!
//! A deletion is reserved before the DELETE and its result recorded after, so a restart, a
//! second caller or a second thread of the same parent cannot add one. The ledger is not the
//! reply ledger: its budget, its stop and its target exclusion are its own. What is stored is
//! opaque: IDs and states. Never the text of the message deleted.

use crate::StorageError;
use crate::discord_notice::valid_id;

/// Deletion attempts one bot may make in one parent channel, its threads included, within
/// [`DISCORD_DELETE_WINDOW_MS`].
pub const DISCORD_DELETE_LIMIT: u32 = 1;
/// The window of that budget. An attempt older than this no longer counts.
pub const DISCORD_DELETE_WINDOW_MS: i64 = 60 * 1000;

/// Why deletions of a bot in a parent channel are stopped until the owner lifts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordDeletePause {
    /// A DELETE may or may not have removed a message, or the core stopped between the
    /// attempt's reservation and its result.
    OutcomeUnknown,
    /// Discord does not accept the bot's credential (`401`).
    Unauthorized,
    /// The bot may not delete there (`403`).
    Forbidden,
    /// The destination or the bot is no longer the one the binding names.
    Identity,
}

impl DiscordDeletePause {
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

/// One attempt to be reserved before its DELETE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordDeleteReservation {
    pub bot_user_id: String,
    /// The registered parent channel: the scope of the budget and of the stop, whether the
    /// message is in the parent or in one of its threads.
    pub channel_id: String,
    /// The channel the message is in: the parent itself, or one of its threads.
    pub target_channel_id: String,
    pub generation: u64,
    pub policy: u64,
    pub target_message_id: String,
    /// The call of the agent that asked, stamped by the runtime.
    pub call_id: String,
    /// The core making the attempt, so a later core can tell a crashed one from its own.
    pub core_epoch: String,
}

impl DiscordDeleteReservation {
    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        let bad = |what: &str| StorageError::Serialization(format!("discord delete: {what}"));
        if !valid_id(&self.bot_user_id)
            || !valid_id(&self.channel_id)
            || !valid_id(&self.target_channel_id)
            || !valid_id(&self.target_message_id)
        {
            return Err(bad("an ID is not a snowflake"));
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

/// What reserving an attempt came to. Only `Reserved` allows the DELETE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordDeleteReserve {
    Reserved {
        attempt_id: i64,
    },
    /// Deletions of this bot in this parent are stopped until the owner lifts it.
    Paused(DiscordDeletePause),
    /// The budget of the window is spent.
    BudgetExhausted,
    /// The message has an attempt that is under way, done or of unknown outcome.
    TargetTaken,
}

/// What became of a reserved attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordDeleteResult {
    /// Discord deleted the message.
    Deleted,
    /// Discord certainly did not delete it. The attempt still counts against the budget.
    NotDeleted,
    /// Not deleted, and the cause stops deletions of the bot in the parent.
    NotDeletedPaused(DiscordDeletePause),
    /// Discord may have deleted it. Nothing is deleted again until the owner lifts the stop.
    Unknown,
}

/// A stored attempt, for inspection by the owner-facing side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordDeleteAttempt {
    pub attempt_id: i64,
    pub target_channel_id: String,
    pub target_message_id: String,
    pub state: DiscordDeleteAttemptState,
    pub reserved_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordDeleteAttemptState {
    Reserved,
    Deleted,
    NotDeleted,
    Unknown,
}

impl DiscordDeleteAttemptState {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "reserved" => Some(Self::Reserved),
            "deleted" => Some(Self::Deleted),
            "not_deleted" => Some(Self::NotDeleted),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}
