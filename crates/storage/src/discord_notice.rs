//! Durable Discord new-message notices (ADR 0047 §2, §6).
//!
//! What is stored is only what a notice may carry: opaque IDs, the owner-configured
//! standing and whether the bot was mentioned directly. No message text, author, attachment
//! or channel name reaches this module, so none can be persisted, logged or delivered
//! from it.

use sha2::{Digest, Sha256};

use crate::StorageError;

/// Pending notices kept per channel. Past this the notice is dropped and the sync is
/// recorded as incomplete: the owner is told, and what was dropped stays readable through
/// `discord_read`.
pub const DISCORD_MAX_PENDING: usize = 100;
/// Notices adopted into the conversation by one delivery.
pub const DISCORD_CLAIM_MAX: usize = 20;
/// Notice batches adopted without the owner acting in between. The owner's real input or
/// an explicit resume resets it; a new Discord message never does, so unattended
/// outside input cannot keep the intake conversation spending forever.
pub const DISCORD_MAX_UNATTENDED_BATCHES: u32 = 5;
/// Prefix of the receipt identity of an adopted notice.
pub const DISCORD_RECEIPT_PREFIX: &str = "discord-notice:";

/// The owner's standing for the author, as configured; never text from Discord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordNoticeStanding {
    General,
    Owner,
}

impl DiscordNoticeStanding {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Owner => "owner",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "general" => Some(Self::General),
            "owner" => Some(Self::Owner),
            _ => None,
        }
    }
}

/// One message worth a notice, without anything its author wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordNoticeInput {
    pub message_id: String,
    pub standing: DiscordNoticeStanding,
    pub direct_mention: bool,
}

/// Where a page leaves the sweep. Pages run newest to oldest under a fixed upper bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordPageProgress {
    /// The first activation of a connection: its newest message (none for an empty
    /// channel) becomes the baseline. Nothing before it is a new message.
    Baseline { latest: Option<String> },
    /// More pages remain: the next one asks for messages before `before`.
    Continue { upper: String, before: String },
    /// Every page down to the old cursor is committed: the cursor moves to `upper`.
    Complete { upper: String },
}

/// One committed unit: the notices of one page and where the sweep stands, in the same
/// transaction, so a crash leaves both or neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordPageCommit {
    pub channel_id: String,
    pub destination_thread_id: String,
    pub generation: u64,
    pub policy: u64,
    pub notices: Vec<DiscordNoticeInput>,
    pub progress: DiscordPageProgress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiscordPageOutcome {
    pub inserted: usize,
    /// Already known (a replayed page) or at or below the cursor.
    pub duplicates: usize,
    /// Over [`DISCORD_MAX_PENDING`]; the sync is now incomplete.
    pub dropped: usize,
    /// The connection changed since the last commit: pending notices of the old one were
    /// retired and the progress started over.
    pub restarted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordScanState {
    pub channel_id: String,
    pub destination_thread_id: String,
    pub generation: u64,
    pub policy: u64,
    pub initialized: bool,
    pub cursor: Option<String>,
    pub scan_upper: Option<String>,
    pub scan_before: Option<String>,
    pub sync_incomplete: bool,
    pub unattended_batches: u32,
}

/// What the delivery side needs to know about one intake thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscordDeliveryState {
    pub generation: u64,
    pub pending: u64,
    pub unattended_batches: u32,
    pub sync_incomplete: bool,
}

impl DiscordDeliveryState {
    /// Whether the unattended limit stops further adoption until the owner acts.
    pub fn paused(&self) -> bool {
        self.unattended_batches >= DISCORD_MAX_UNATTENDED_BATCHES
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordNotice {
    pub notification_id: String,
    pub channel_id: String,
    pub generation: u64,
    pub policy: u64,
    pub message_id: String,
    pub standing: DiscordNoticeStanding,
    pub direct_mention: bool,
    pub destination_thread_id: String,
}

/// The notices one live intake root is about to adopt, under the connection and policy
/// it was checked against just now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordNoticeClaim {
    pub run_id: String,
    pub destination_thread_id: String,
    pub generation: u64,
    pub policy: u64,
    pub notices: Vec<DiscordNotice>,
}

/// The opaque reference of a notice: it names the notice, not the message.
pub fn discord_notification_id(channel_id: &str, generation: u64, message_id: &str) -> String {
    let mut digest = Sha256::new();
    for part in [
        "evorch.discord.notice.v1",
        channel_id,
        &generation.to_string(),
        message_id,
    ] {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    let bytes = digest.finalize();
    let hex: String = bytes[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("discord:{hex}")
}

pub(crate) fn valid_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 20
        && !text.starts_with('0')
        && text.bytes().all(|b| b.is_ascii_digit())
}

/// Snowflakes compare as numbers: shorter is smaller, then text order.
pub(crate) fn id_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

impl DiscordPageCommit {
    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        let bad = |what: &str| StorageError::Serialization(format!("discord page: {what}"));
        if !valid_id(&self.channel_id)
            || self.destination_thread_id.is_empty()
            || self.destination_thread_id.len() > 128
            || self.generation == 0
            || self.policy == 0
        {
            return Err(bad(
                "requires a channel, a thread, a generation and a policy",
            ));
        }
        if self.notices.iter().any(|n| !valid_id(&n.message_id)) {
            return Err(bad("a message ID is not a snowflake"));
        }
        match &self.progress {
            DiscordPageProgress::Baseline { latest } => {
                if latest.as_deref().is_some_and(|id| !valid_id(id)) {
                    return Err(bad("baseline is not a snowflake"));
                }
                if !self.notices.is_empty() {
                    return Err(bad("a baseline carries no notices"));
                }
            }
            DiscordPageProgress::Continue { upper, before } => {
                if !valid_id(upper) || !valid_id(before) {
                    return Err(bad("sweep bounds are not snowflakes"));
                }
            }
            DiscordPageProgress::Complete { upper } => {
                if !valid_id(upper) {
                    return Err(bad("sweep bound is not a snowflake"));
                }
            }
        }
        Ok(())
    }
}
