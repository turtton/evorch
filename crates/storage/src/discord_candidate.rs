//! The durable ledger of work candidates (ADR 0049 §7).
//!
//! A candidate is one human message of a Discord intake that the intake proposed to the lead the
//! owner chose. It is decided and recorded before anything is shown to the lead, so a restart, a
//! second caller or a retry cannot add one. What is stored is opaque: IDs, revisions and states.
//! Neither a message body, a summary, a display name nor a token ever reaches this module, and the
//! Discord IDs of the message it stands for are kept apart from the candidate itself.

use crate::StorageError;
use crate::discord_notice::valid_id;

/// Candidates waiting for their lead at once, per project: queued or reserved ones. More are not
/// stored; the proposal is answered `paused`.
pub const DISCORD_CANDIDATE_PENDING_LIMIT: usize = 5;
/// Candidates shown to leads of a project since the owner last acted on one. The owner's input to
/// the lead, or an explicit resume of it, is the only thing that starts the count again.
pub const DISCORD_CANDIDATE_UNATTENDED_LIMIT: u64 = 5;

const CANDIDATE_PREFIX: &str = "dcand-";
/// The prompt ID of the receipt a lead run gets for a candidate it took into its history.
pub const DISCORD_CANDIDATE_RECEIPT_PREFIX: &str = "discord-candidate:";
/// Prefix of the receipt prompt id of an outcome shown to its intake run.
pub const DISCORD_OUTCOME_RECEIPT_PREFIX: &str = "discord-outcome:";
const MAX_KEY_BYTES: usize = 4096;
const MAX_REF_BYTES: usize = 160;

/// Whether `text` is a candidate ID of the form the host makes: the candidate name space, then 32
/// lower-case hexadecimal digits.
pub fn valid_candidate_id(text: &str) -> bool {
    text.strip_prefix(CANDIDATE_PREFIX).is_some_and(|rest| {
        rest.len() == 32
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub(crate) fn valid_key(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_KEY_BYTES
}

fn bad(what: &str) -> StorageError {
    StorageError::Serialization(format!("discord candidate: {what}"))
}

/// The three words a lead may record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordCandidateOutcome {
    Accepted,
    Declined,
    Completed,
}

impl DiscordCandidateOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Declined => "declined",
            Self::Completed => "completed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "accepted" => Some(Self::Accepted),
            "declined" => Some(Self::Declined),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }

    pub const fn is_final(self) -> bool {
        !matches!(self, Self::Accepted)
    }
}

/// Where a candidate is on its way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordCandidateState {
    Queued,
    Reserved,
    Delivered,
    Retired,
}

impl DiscordCandidateState {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "queued" => Some(Self::Queued),
            "reserved" => Some(Self::Reserved),
            "delivered" => Some(Self::Delivered),
            "retired" => Some(Self::Retired),
            _ => None,
        }
    }
}

/// The intake a candidate is proposed from: its project and its evorch thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordCandidateIntake {
    pub project_key: String,
    pub intake_thread: String,
}

impl DiscordCandidateIntake {
    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        if valid_key(&self.project_key) && valid_key(&self.intake_thread) {
            Ok(())
        } else {
            Err(bad("requires a project and an intake thread"))
        }
    }
}

/// The lead the owner chose for an intake, and the revision of that choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordCandidateRoute {
    pub lead_thread: Option<String>,
    pub revision: u64,
}

/// The message a candidate stands for, as opaque IDs. Kept apart from the candidate and only for
/// the host's own look at the message again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordCandidatePost {
    pub guild_id: String,
    /// The registered parent channel.
    pub channel_id: String,
    /// The public thread of it the message is in, or `None` for a message of the parent.
    pub thread_id: Option<String>,
    pub message_id: String,
    pub author_id: String,
    pub generation: u64,
    pub policy: u64,
    /// The subscription of the thread that was current when the message was named; 0 for the parent.
    pub subscription: u64,
}

impl DiscordCandidatePost {
    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        let ids = [
            Some(&self.guild_id),
            Some(&self.channel_id),
            self.thread_id.as_ref(),
            Some(&self.message_id),
            Some(&self.author_id),
        ];
        if ids.into_iter().flatten().any(|id| !valid_id(id)) {
            return Err(bad("an ID is not a snowflake"));
        }
        if self.generation == 0 || self.policy == 0 {
            return Err(bad("requires a generation and a policy"));
        }
        Ok(())
    }
}

/// Where the message was shown to the intake that proposes it: the tool call, the position of its
/// result in the intake's history (the n-th message that is not System, and the block of it) and of
/// the message in that result, and the opaque reference the result carried. It tells the lead where
/// to read, and holds no text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordCandidateSource {
    pub call_id: String,
    pub result_ordinal: u64,
    pub result_block: u64,
    pub element: u64,
    pub match_ref: String,
}

impl DiscordCandidateSource {
    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        if valid_key(&self.call_id)
            && valid_key(&self.match_ref)
            && self.match_ref.len() <= MAX_REF_BYTES
        {
            Ok(())
        } else {
            Err(bad("requires a call and a reference"))
        }
    }
}

/// One candidate to be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordCandidateProposal {
    pub intake: DiscordCandidateIntake,
    /// A fresh ID the host drew. A message that already has a live candidate keeps that one's ID.
    pub candidate_id: String,
    /// The run of the intake that proposed it; its outcomes are shown to that run only.
    pub intake_run_id: String,
    pub post: DiscordCandidatePost,
    pub source: DiscordCandidateSource,
}

impl DiscordCandidateProposal {
    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        self.intake.validate()?;
        self.post.validate()?;
        self.source.validate()?;
        if !valid_candidate_id(&self.candidate_id) || !valid_key(&self.intake_run_id) {
            return Err(bad("requires a candidate ID and a run"));
        }
        Ok(())
    }
}

/// What storing a proposal came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordCandidateEnqueue {
    /// Waiting for the lead. The ID is the one of the message's live candidate, new or not.
    Queued { candidate_id: String },
    /// The room for waiting candidates is spent. Nothing was stored.
    Paused,
    /// No lead is chosen, the intake is gone, the person is held quiet or the ledger could not be
    /// read. Nothing was stored.
    Unavailable,
}

/// A lead's turn: which intake's project and which lead a candidate is wanted for, and the core
/// that wants it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordCandidateClaim {
    pub project_key: String,
    pub lead_thread: String,
    pub core_epoch: String,
}

impl DiscordCandidateClaim {
    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        if valid_key(&self.project_key)
            && valid_key(&self.lead_thread)
            && valid_key(&self.core_epoch)
        {
            Ok(())
        } else {
            Err(bad("requires a project, a lead and a core"))
        }
    }
}

/// A candidate whose room was taken: it may now be shown to its lead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordReservedCandidate {
    pub candidate_id: String,
    pub intake_thread: String,
    pub intake_run_id: String,
    pub route_revision: u64,
    /// The unattended epoch the room was taken in.
    pub epoch: u64,
}

/// What asking for the next candidate of a lead came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordCandidateReserve {
    Reserved(DiscordReservedCandidate),
    /// Nothing that may be shown now: nothing waits, or what waits is held until the owner acts.
    NothingQueued,
    /// Candidates wait but the unattended room is spent (or its count cannot be read): nothing is
    /// shown until the owner acts on a lead.
    UnattendedLimit,
}

/// [`DiscordCandidateReserve`] and what was left aside on the way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordCandidateReservation {
    pub result: DiscordCandidateReserve,
    /// Candidates retired because the author is held quiet, or the lead was changed.
    pub retired: usize,
    /// Rows that could not be read. They were retired, and the rest went on.
    pub quarantined: usize,
}

/// What committing the delivery of a candidate came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordCandidateDelivery {
    /// The lead run now holds the receipt.
    Committed,
    /// It already did: a replay after a lost acknowledgement adds nothing.
    AlreadyDelivered,
    /// The candidate is not reserved by this core for the lead the route names.
    Refused,
}

/// What a lead says of a candidate it took, with who says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordOutcomeRecord {
    pub candidate_id: String,
    pub project_key: String,
    /// The lead run the call came from, and its thread, as the runtime knows them.
    pub lead_run_id: String,
    pub lead_thread: String,
    /// The intake run the call named as the candidate's.
    pub intake_run_id: String,
    pub outcome: DiscordCandidateOutcome,
}

impl DiscordOutcomeRecord {
    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        if valid_key(&self.project_key)
            && valid_key(&self.lead_run_id)
            && valid_key(&self.lead_thread)
            && valid_key(&self.intake_run_id)
        {
            Ok(())
        } else {
            Err(bad("requires a project, a lead and an intake run"))
        }
    }
}

/// What recording an outcome came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordOutcomeRecorded {
    /// Committed, or already the state: a replay is the same answer.
    Recorded,
    /// The caller is not the lead run that took this candidate, the candidate does not exist or is
    /// not of the lead's route any more. One answer for all of these.
    Refused,
    /// The word cannot follow what was recorded: a step back, or another final word.
    Conflict,
}

/// A recorded outcome the intake has not taken yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordPendingOutcome {
    pub candidate_id: String,
    pub outcome: DiscordCandidateOutcome,
    pub intake_thread: String,
    pub intake_run_id: String,
    pub recorded_at: i64,
}

/// What looking at the undelivered outcomes of an intake came to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscordPendingOutcomes {
    /// In the order they were recorded.
    pub outcomes: Vec<DiscordPendingOutcome>,
    /// Rows that could not be read, and candidates whose author is held quiet: retired, never shown.
    pub retired: usize,
}

/// What committing the delivery of an outcome to its intake run came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscordOutcomeDelivery {
    Delivered,
    AlreadyDelivered,
    /// The candidate, the word or the run is not one that may be delivered.
    Refused,
}

/// A stored candidate, without the message it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordCandidateRow {
    pub candidate_id: String,
    pub project_key: String,
    pub intake_thread: String,
    pub intake_run_id: String,
    pub route_revision: u64,
    pub lead_thread: String,
    pub state: DiscordCandidateState,
    pub outcome: Option<DiscordCandidateOutcome>,
}

/// The unattended room of a project's leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscordCandidateBudget {
    pub epoch: u64,
    pub presented: u64,
}

/// The oldest candidate waiting for a lead that may be shown now (what is held for the owner and
/// what the unattended room cannot take are left out), without the message it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordQueuedCandidate {
    pub candidate_id: String,
    pub project_key: String,
    pub intake_thread: String,
    pub intake_run_id: String,
    pub route_revision: u64,
}

/// What a lead is told of a candidate it takes: where to read, and nothing of the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordCandidateAnnouncement {
    pub candidate_id: String,
    pub intake_thread: String,
    pub intake_run_id: String,
    pub source: DiscordCandidateSource,
}

/// One live candidate of an intake as the owner's screen lists it: where it is on its way, what
/// its lead recorded, and the message it stands for as opaque IDs (the host turns them into display
/// names and never shows them). A retired candidate has no row here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordCandidateOverview {
    pub candidate_id: String,
    pub lead_thread: String,
    pub state: DiscordCandidateState,
    pub outcome: Option<DiscordCandidateOutcome>,
    pub post: DiscordCandidatePost,
}

/// What waits for a lead or for the intake, counted without listing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiscordCandidateWaiting {
    /// Candidates that wait for their lead to take them.
    pub for_lead: u32,
    /// Recorded outcomes that wait for the intake to take them.
    pub for_intake: u32,
}
