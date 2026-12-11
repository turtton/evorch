//! The durable ledger of Discord replies (ADR 0047 §3).
//!
//! A send is decided and recorded before the POST and its result recorded after, so a
//! restart, a second caller or a retry cannot add one. What is stored is opaque: IDs, a
//! digest of the confirmed payload and states. Neither the reply text nor the text of the
//! message answered ever reaches this module.

use crate::StorageError;
use crate::discord_notice::valid_id;

/// Automatic send attempts one bot may make in one channel within [`DISCORD_REPLY_WINDOW_MS`].
pub const DISCORD_AUTO_REPLY_LIMIT: u32 = 3;
/// The window of that budget. An attempt older than this no longer counts.
pub const DISCORD_REPLY_WINDOW_MS: i64 = 10 * 60 * 1000;

/// How a reply came to be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordReplyMode {
    /// The owner's binding allows replies in this channel without asking.
    Auto,
    /// The owner approved this one reply.
    Confirmed,
}

impl DiscordReplyMode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Confirmed => "confirmed",
        }
    }
}

/// Why replies of a bot in a channel are stopped until the owner re-enables them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordReplyPause {
    /// A POST may or may not have created a message, or the core stopped between the
    /// attempt's reservation and its result.
    OutcomeUnknown,
    /// Discord does not accept the bot's credential (`401`).
    Unauthorized,
    /// The bot may not send in the channel (`403`).
    Forbidden,
    /// The destination or the bot is no longer the one the binding names.
    Identity,
}

impl DiscordReplyPause {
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

/// One attempt to be reserved before its POST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordReplyReservation {
    pub bot_user_id: String,
    pub channel_id: String,
    pub generation: u64,
    pub policy: u64,
    pub target_message_id: String,
    /// The digest of the one confirmed payload that will be sent.
    pub digest: String,
    pub mode: DiscordReplyMode,
    /// The core making the attempt, so a later core can tell a crashed one from its own.
    pub core_epoch: String,
}

impl DiscordReplyReservation {
    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        let bad = |what: &str| StorageError::Serialization(format!("discord reply: {what}"));
        if !valid_id(&self.bot_user_id)
            || !valid_id(&self.channel_id)
            || !valid_id(&self.target_message_id)
        {
            return Err(bad("an ID is not a snowflake"));
        }
        if self.generation == 0 || self.policy == 0 {
            return Err(bad("requires a generation and a policy"));
        }
        if self.digest.is_empty() || self.digest.len() > 128 || self.core_epoch.is_empty() {
            return Err(bad("requires a digest and a core"));
        }
        Ok(())
    }
}

/// What reserving an attempt came to. Only `Reserved` allows the POST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordReplyReserve {
    Reserved {
        attempt_id: i64,
    },
    /// Replies of this bot in this channel are stopped until the owner re-enables them.
    Paused(DiscordReplyPause),
    /// The automatic budget of the window is spent.
    BudgetExhausted,
    /// The message has an attempt that is under way, sent or of unknown outcome.
    TargetTaken,
}

/// What became of a reserved attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordReplyResult {
    /// Discord created the message.
    Sent,
    /// Discord certainly did not create it. The target is free again; the attempt still
    /// counts against the budget.
    NotDelivered,
    /// Not delivered, and the cause stops replies of the bot in the channel.
    NotDeliveredPaused(DiscordReplyPause),
    /// Discord may have created it. The target is never posted to again and replies stop.
    Unknown,
}

/// A stored attempt, for inspection by the owner-facing side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordReplyAttempt {
    pub attempt_id: i64,
    pub target_message_id: String,
    pub mode: DiscordReplyMode,
    pub state: DiscordReplyAttemptState,
    pub reserved_at: i64,
    /// The connection generation and the policy version the attempt was made under.
    pub generation: u64,
    pub policy: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordReplyAttemptState {
    Reserved,
    Sent,
    NotDelivered,
    Unknown,
}

impl DiscordReplyAttemptState {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "reserved" => Some(Self::Reserved),
            "sent" => Some(Self::Sent),
            "not_delivered" => Some(Self::NotDelivered),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}
