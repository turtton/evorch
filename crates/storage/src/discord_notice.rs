//! Durable Discord new-message notices (ADR 0047 §2, §6).
//!
//! What is stored is only what a notice may carry: opaque IDs, the owner-configured
//! standing and whether the bot was mentioned directly. The one thing a notice remembers of its
//! message beyond its ID is the author's opaque user ID (never a name), so that a role change for
//! that person can hold back what they wrote (ADR 0049 §4); it is not part of what is delivered.
//! No message text, attachment or channel name reaches this module, so none can be persisted,
//! logged or delivered from it.

use sha2::{Digest, Sha256};

use crate::StorageError;

/// Pending notices kept per source (one guild channel). Past this the notice is dropped and
/// the sync of that source is recorded as incomplete: the owner is told, and what was dropped
/// stays readable through `discord_read`. One source never takes the room of another.
pub const DISCORD_MAX_PENDING: usize = 100;
/// Notices adopted into the conversation by one delivery.
pub const DISCORD_CLAIM_MAX: usize = 20;
/// Notice batches adopted without the owner acting in between, counted for the whole intake
/// whatever source a notice came from. The owner's real input or an explicit resume resets it;
/// a new Discord message never does, so unattended outside input cannot keep the intake
/// conversation spending forever.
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
    /// Who wrote the message, as an opaque user ID.
    pub author: Option<String>,
    pub standing: DiscordNoticeStanding,
    pub direct_mention: bool,
}

/// Where a page leaves the sweep. Pages run newest to oldest under a fixed upper bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordPageProgress {
    /// The first activation of a connection: its newest message (none for an empty
    /// channel) becomes the baseline. Nothing before it is a new message.
    Baseline {
        latest: Option<String>,
        /// Storage rows at or below this generation lost the host's record of what they stood
        /// for (the ledger was made again): a position still held under one of them is gone,
        /// and the sync of the new connection is recorded as incomplete. Zero for a ledger
        /// that lost nothing.
        recovered_floor: u64,
    },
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
    /// A message of this page was left out because its author could not be judged: the source
    /// is marked incomplete in the same transaction as the position moves past it.
    pub undecided: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiscordPageOutcome {
    pub inserted: usize,
    /// Not recorded because a role change for its author is under way (ADR 0049 §4). It is no gap
    /// in the sync: the message stays readable.
    pub held_back: usize,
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
    /// Where the connection began (the baseline), committed with the baseline. `None` for a
    /// source that has no baseline, and for a row of an earlier layout, whose position is gone.
    pub floor: Option<DiscordFloor>,
    /// The Discord time (milliseconds) before which a thread of the parent channel cannot be a
    /// new one, taken when thread discovery began under this connection. `None` until then.
    pub thread_floor_ms: Option<i64>,
}

/// The newest message when a connection began: nothing at or before it is shown by
/// `discord_read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordFloor {
    /// The channel was empty: every message is newer.
    Empty,
    At(String),
}

/// What the delivery side needs to know about one intake thread, over all of its sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscordDeliveryState {
    /// Notices pending under the connection and policy their source is at now.
    pub pending: u64,
    /// Batches adopted since the owner acted, shared by every source of the intake.
    pub unattended_batches: u32,
    /// Any source of the intake is known to be incomplete.
    pub sync_incomplete: bool,
    /// How many sources hold a row.
    pub sources: u32,
}

/// The highest generation and policy version storage holds a trace of: what a ledger that is
/// made again must keep above.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiscordHighWater {
    pub generation: u64,
    pub policy: u64,
}

/// A source as the host judges it now: the connection and the policy a notice must be under to
/// be adopted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordSourceEpoch {
    pub channel_id: String,
    pub generation: u64,
    pub policy: u64,
}

/// What one look at the pending notices of an intake came to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiscordPendingBatch {
    pub notices: Vec<DiscordNotice>,
    /// Rows that could not be read. They were retired and the sync of the intake was marked
    /// incomplete, so what they stood for is not taken for delivered.
    pub quarantined: usize,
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
    pub kind: DiscordNoticeKind,
    /// The thread a message notice is of, or that a discovery notice announces.
    pub thread_id: Option<String>,
    pub title: Option<String>,
    pub creator_role: Option<String>,
    pub source_ref: Option<String>,
    pub thread_ref: Option<String>,
}

/// The notices one live intake root is about to adopt. Every notice stands under the
/// connection and policy its own source was checked at just now, so the claim carries none of
/// its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordNoticeClaim {
    pub run_id: String,
    pub destination_thread_id: String,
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
        if self
            .notices
            .iter()
            .any(|n| !valid_id(&n.message_id) || n.author.as_deref().is_some_and(|a| !valid_id(a)))
        {
            return Err(bad("a message ID is not a snowflake"));
        }
        match &self.progress {
            DiscordPageProgress::Baseline { latest, .. } => {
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

/// What a notice is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordNoticeKind {
    /// A new message: of the parent channel, or of a subscribed thread.
    Message,
    /// A public thread of the parent channel that was created since discovery began.
    ThreadDiscovered,
}

impl DiscordNoticeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::ThreadDiscovered => "thread_discovered",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "message" => Some(Self::Message),
            "thread_discovered" => Some(Self::ThreadDiscovered),
            _ => None,
        }
    }
}

/// What a discovery notice says of a thread: only the title, the one role name of its creator
/// and the opaque references the host issued. No body, no count, no author.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordThreadNotice {
    pub title: String,
    pub creator_role: Option<String>,
    pub source_ref: String,
    pub thread_ref: String,
}

/// The outcome of judging one new thread: announced with its notice, or recorded as judged and
/// not announced (an ignored, blocked or bot origin), so it is not judged again under the same
/// policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordThreadFinding {
    pub thread_id: String,
    pub notice: Option<DiscordThreadNotice>,
    /// Who made the thread, as an opaque user ID, and who wrote the message it was started from
    /// (none when it was not started from one). Neither is delivered: they let a role change for
    /// either person keep the announcement back (ADR 0049 §4).
    pub creator: Option<String>,
    pub starter: Option<String>,
    /// When the thread was created, in Unix milliseconds, as far as Discord says so: the time its own
    /// timestamp gives, or its ID for a thread started on its own (whose ID is its creation). `None`
    /// when it cannot be told (a thread started from an older message whose creation is not given): such
    /// a thread is quiet if either person ever had a quiet period. It is not the time of the thread's
    /// ID, which a thread started from a message shares with that message.
    pub created_ms: Option<i64>,
}

/// New threads of one source, committed with their notices in one transaction. A thread is
/// recorded only here, so a crash leaves both its row and its notice or neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordThreadsCommit {
    pub channel_id: String,
    pub destination_thread_id: String,
    pub generation: u64,
    pub policy: u64,
    pub findings: Vec<DiscordThreadFinding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiscordThreadsOutcome {
    pub announced: usize,
    pub recorded_quiet: usize,
    /// Left unrecorded because the source holds as many pending notices as it may; judged
    /// again later.
    pub deferred: usize,
}

/// A message notice of a subscribed thread: only its ID, the standing the owner configured and
/// whether the bot was mentioned directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordThreadMessageNotice {
    pub message_id: String,
    /// Who wrote the message, as an opaque user ID.
    pub author: Option<String>,
    pub standing: DiscordNoticeStanding,
    pub direct_mention: bool,
}

/// One page of a subscribed thread: the notices it yields and where the thread's cursor moves,
/// in one transaction. It is refused when the thread was unsubscribed (or subscribed again)
/// since the page was read, so nothing is delivered after an unsubscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordThreadPage {
    pub channel_id: String,
    pub destination_thread_id: String,
    pub generation: u64,
    pub policy: u64,
    pub thread_id: String,
    pub subscription: u64,
    pub thread_ref: String,
    pub notices: Vec<DiscordThreadMessageNotice>,
    /// The newest message of the page: the cursor moves up to it.
    pub cursor: String,
    /// A message of this page was left out because its author could not be judged.
    pub undecided: bool,
    /// Who the thread comes from (its creator, and the author of the message it started from): a
    /// post of anybody is quiet while either was kept quiet at the time of the post. Kept on the thread's
    /// row for what is pending of it.
    pub creator: Option<String>,
    pub starter: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiscordThreadPageOutcome {
    pub inserted: usize,
    /// As [`DiscordPageOutcome::held_back`].
    pub held_back: usize,
    pub dropped: usize,
}

/// What the host stores of one thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordThreadRow {
    pub thread_id: String,
    pub policy: u64,
    pub state: DiscordThreadState,
    pub subscribed: bool,
    pub subscription: u64,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordThreadState {
    Announced,
    Quiet,
    Known,
    Gone,
}

impl DiscordThreadState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Announced => "announced",
            Self::Quiet => "quiet",
            Self::Known => "known",
            Self::Gone => "gone",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "announced" => Some(Self::Announced),
            "quiet" => Some(Self::Quiet),
            "known" => Some(Self::Known),
            "gone" => Some(Self::Gone),
            _ => None,
        }
    }
}

/// A request to subscribe to a thread or to end the subscription. It is a wish stored by
/// evorch and never an operation on Discord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordSubscriptionChange {
    pub channel_id: String,
    pub destination_thread_id: String,
    pub generation: u64,
    pub policy: u64,
    pub thread_id: String,
    pub subscribed: bool,
    /// The newest message the thread has now: a new subscription starts from it. Ignored when
    /// the thread is already subscribed.
    pub start: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscordSubscription {
    pub subscribed: bool,
    pub subscription: u64,
    /// The wish was not what was stored.
    pub changed: bool,
}

/// Most threads of one source that may be subscribed at a time.
pub const DISCORD_MAX_SUBSCRIBED_THREADS: usize = 25;

/// The opaque reference of a discovery notice: it names the notice, not the thread.
pub fn discord_thread_notification_id(
    channel_id: &str,
    generation: u64,
    thread_id: &str,
) -> String {
    let mut digest = Sha256::new();
    for part in [
        "evorch.discord.thread-notice.v1",
        channel_id,
        &generation.to_string(),
        thread_id,
    ] {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    let bytes = digest.finalize();
    let hex: String = bytes[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("discord:{hex}")
}

/// The `message_id` column of a discovery notice. It cannot equal a message ID, so a thread
/// started from a message never collides with the notice of that message.
pub(crate) fn thread_notice_key(thread_id: &str) -> String {
    format!("thread:{thread_id}")
}

/// What a re-judgement of a thread found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordThreadSettlement {
    /// Still allowed to be shown under the policy it was judged under.
    Visible,
    /// Hidden now: a block, a bot origin, or no way left to know where it comes from.
    Hidden,
    /// Only ignored now: readable, but nothing of it is announced or counted. What was pending
    /// for it goes; its subscription, if any, stays.
    Quiet,
    /// Discord no longer has it, or no longer lets the bot read it.
    Gone,
}
