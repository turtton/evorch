//! What the core knows about the Discord connection of a project: a read-only status for the
//! sidebar and the Project settings card (ADR 0047, issue #1413).
//!
//! * The status of a project is what the core's own observation says about the binding whose
//!   canonical root is the project's root and nothing else. A binding whose root cannot be
//!   matched to a registered project is shown for no project.
//! * The connection, the replies and the sync are three separate facts that can hold at once
//!   (connected, replies stopped, sync incomplete), so they are separate fields, not one enum.
//! * Nothing here is a token, a credential digest, a message or an answer of Discord: every
//!   reason is a fixed kind, and times are only given when the core observed them.
//! * `revision` orders the updates of one core connection only. A client compares the
//!   revisions it received on the same connection and drops what it knows when it
//!   reconnects: a restarted core starts from a smaller number.
//! * This is a query and an event. It starts, stops and changes nothing.
use crate::{
    ids::ProjectId,
    limits::{MAX_NAME_BYTES, MAX_TITLE_BYTES},
    validation::{ValidationError, check_count, check_line},
};
use serde::{Deserialize, Serialize};

/// The answer to `get_project_discord_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectDiscordStatus {
    pub project: ProjectId,
    /// Orders the statuses of one core connection; see the module documentation.
    pub revision: u64,
    pub binding_status: DiscordBindingStatus,
}

impl ProjectDiscordStatus {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match &self.binding_status {
            DiscordBindingStatus::Binding(view) => view.validate(),
            DiscordBindingStatus::NotConfigured
            | DiscordBindingStatus::Unobserved { .. }
            | DiscordBindingStatus::Closed { .. } => Ok(()),
        }
    }
}

/// What the project has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum DiscordBindingStatus {
    /// The configuration was read strictly and holds no binding for this project.
    NotConfigured,
    /// The core could not look. This is never shown as "not configured" or as healthy.
    Unobserved {
        reason: DiscordObservationFailure,
    },
    Binding(Box<DiscordBindingView>),
    /// The project's binding is in the Phase 1 text and stays closed: nothing is connected or sent
    /// for it until the owner sets the project up again (ADR 0049 §1).
    Closed {
        reason: super::DiscordClosedReason,
    },
}

/// Why the core could not tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordObservationFailure {
    /// This core runs without its Discord connection (for example its epoch ledger cannot
    /// be read).
    DiscordUnavailable,
    /// The user configuration could not be read strictly.
    SettingsUnreadable,
    /// The workspace or the database could not be read.
    StateUnreadable,
}

/// The binding of a project: one intake thread and the parent channels it reads, each with its
/// own facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordBindingView {
    /// The name the binding has in the user configuration.
    pub binding: String,
    /// The intake thread the binding names.
    pub intake_thread: String,
    /// The conversation the binding hands work to, when it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_thread: Option<String>,
    /// One entry per registered parent channel, ordered by guild and channel.
    pub sources: Vec<DiscordSourceView>,
    /// What waits on a conversation or on the intake, and why: for the owner's screen only. The
    /// core leaves it empty until the screen that lists it exists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<DiscordWaitingView>,
    /// The posts the intake handed on or means to answer, newest first: for the owner's screen
    /// only. A post the intake does not answer is not listed. The core leaves it empty until the
    /// screen that lists it exists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub posts: Vec<DiscordPostView>,
}

impl DiscordBindingView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("binding", &self.binding, MAX_NAME_BYTES, false)?;
        check_line("intake_thread", &self.intake_thread, MAX_NAME_BYTES, false)?;
        check_count("sources", self.sources.len(), super::MAX_CHANNELS)?;
        check_count("waiting", self.waiting.len(), MAX_WAITING)?;
        check_count("posts", self.posts.len(), MAX_POSTS)?;
        self.waiting
            .iter()
            .try_for_each(DiscordWaitingView::validate)?;
        self.posts.iter().try_for_each(DiscordPostView::validate)?;
        self.sources
            .iter()
            .try_for_each(DiscordSourceView::validate)
    }
}

/// Most waiting entries a status lists.
pub const MAX_WAITING: usize = 16;
/// Most posts a status lists.
pub const MAX_POSTS: usize = 64;

/// Which way something waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordWaitDirection {
    /// A post waits to reach the conversation the binding hands work to.
    ToConversation,
    /// An outcome waits to reach the intake.
    ToIntake,
}

/// Why it waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordWaitReason {
    /// It goes on once the owner writes in the conversation or resumes it.
    WaitingForYou,
    ConversationStopped,
    ConversationArchived,
    /// The conversation's history cannot be confirmed to be the owner's own.
    HistoryUnverified,
    IntakeStopped,
}

/// One thing that waits: how many, towards which conversation, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordWaitingView {
    pub direction: DiscordWaitDirection,
    /// The conversation (or the intake) it waits for, as the owner's screen names it.
    pub conversation: String,
    pub count: u32,
    pub reason: DiscordWaitReason,
}

impl DiscordWaitingView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("conversation", &self.conversation, MAX_NAME_BYTES, false)
    }
}

/// What the conversation reported of a post.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordPostOutcome {
    /// Not taken up yet, or not reported.
    Waiting,
    InProgress,
    Declined,
    Done,
}

/// What became of the reply to a post on Discord.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordPostReply {
    NeedsApproval,
    Sent,
    /// The outcome of sending is not known; it is not sent again.
    Unknown,
}

/// What starts the `post_id` of a post handed to the conversation the intake hands posts to **now**
/// ("chosen-" and then the candidate's opaque ID). A post handed to an earlier conversation, and one
/// the intake only answered, are numbered instead (`handed-N`, `answered-N`), so a screen that finds
/// no mark never takes the post for one of the current conversation: it cannot tell it from here.
pub const DISCORD_POST_ID_CHOSEN: &str = "chosen-";

/// The sentence of the intake's conversation that names what a conversation reported for a post:
/// `Reported by {conversation}: {In progress|Declined|Done}`. The core writes it into the history
/// of the intake and the owner's screen draws the row from it; one definition keeps both the same.
/// `None` for a state that is no report (`Waiting`).
#[must_use]
pub fn discord_report_notice(conversation: &str, reported: DiscordPostOutcome) -> Option<String> {
    Some(format!(
        "{DISCORD_REPORT_PREFIX}{conversation}{DISCORD_REPORT_SEPARATOR}{}",
        reported.report_word()?
    ))
}

/// The conversation and the state [`discord_report_notice`] wrote, when `text` is exactly such a
/// sentence: a name of one clean line, no longer than a title, then one of the three words.
#[must_use]
pub fn parse_discord_report_notice(text: &str) -> Option<(&str, DiscordPostOutcome)> {
    let rest = text.strip_prefix(DISCORD_REPORT_PREFIX)?;
    let (conversation, word) = rest.rsplit_once(DISCORD_REPORT_SEPARATOR)?;
    let reported = [
        DiscordPostOutcome::InProgress,
        DiscordPostOutcome::Declined,
        DiscordPostOutcome::Done,
    ]
    .into_iter()
    .find(|outcome| outcome.report_word() == Some(word))?;
    check_line("conversation", conversation, MAX_TITLE_BYTES, false).ok()?;
    Some((conversation, reported))
}

const DISCORD_REPORT_PREFIX: &str = "Reported by ";
const DISCORD_REPORT_SEPARATOR: &str = ": ";

impl DiscordPostOutcome {
    /// The word of the sentence and of the screen, `None` for what is no report.
    #[must_use]
    pub const fn report_word(self) -> Option<&'static str> {
        match self {
            Self::Waiting => None,
            Self::InProgress => Some("In progress"),
            Self::Declined => Some("Declined"),
            Self::Done => Some("Done"),
        }
    }
}

/// What the approval card of a reply to a handed-on post says of the post (the `handed_off` field of
/// the approval's input, which is not a wire type: the input is opaque JSON): the conversation
/// that got the post and what it reported. Written only when the core has checked that the reply is
/// for the post of that conversation; the field is absent otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordReplyHandOff {
    pub conversation: String,
    pub reported: DiscordPostOutcome,
}

impl DiscordReplyHandOff {
    /// A hand-off a screen may draw: one clean line, no longer than a title.
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("conversation", &self.conversation, MAX_TITLE_BYTES, false)
    }
}

/// One post of the owner's list. Only fixed kinds and display names: no text, no Discord ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordPostView {
    /// Names this row among the rows of one status, nothing else: the owner's screen keys the list
    /// by it. For a post handed to the conversation the intake hands to now it is
    /// [`DISCORD_POST_ID_CHOSEN`] and the candidate's opaque ID; for a post handed to an earlier one
    /// and for one the intake answered alone it is only a counter. It is not shown, and it is never
    /// a Discord ID.
    pub post_id: String,
    /// The author's display name, for "to <author>". Absent when it is not known, and never filled
    /// for an author the owner's rules hide (blocked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guild_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_name: Option<String>,
    /// What the conversation reported. Absent: the post was not handed on, it was only answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<DiscordPostOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<DiscordPostReply>,
}

impl DiscordPostView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("post_id", &self.post_id, MAX_NAME_BYTES, false)?;
        check_name("author_name", &self.author_name)?;
        check_name("guild_name", &self.guild_name)?;
        check_name("channel_name", &self.channel_name)?;
        check_name("thread_name", &self.thread_name)
    }
}

/// Longest display name the owner's screen is given, in bytes.
pub const MAX_DISPLAY_NAME_BYTES: usize = 512;

fn check_name(field: &'static str, name: &Option<String>) -> Result<(), ValidationError> {
    name.as_deref().map_or(Ok(()), |name| {
        check_line(field, name, MAX_DISPLAY_NAME_BYTES, false)
    })
}

/// One parent channel of a binding and its facts. The connection, the replies, the deletions, the
/// role changes and the sync are separate facts that can hold at once (connected, replies stopped,
/// sync incomplete), so they are separate fields, not one enum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordSourceView {
    pub guild_id: String,
    pub channel_id: String,
    pub connection: DiscordConnectionState,
    pub replies: DiscordReplyState,
    /// Deleting a message in this channel (and its threads): kept per bot and parent channel.
    pub deletes: DiscordWriteState,
    /// Giving and taking away the chosen role in this channel's guild: kept per bot and guild,
    /// so the sources of one guild show the same.
    pub roles: DiscordWriteState,
    /// The channel's sync of the current connection is known to be incomplete for the intake
    /// thread. It stands beside any connection or replies state.
    pub sync_incomplete: bool,
    /// What the owner's screen calls the guild and the channel: display names the core saw while
    /// connected, cleaned of control characters and cut. Never an authority, never shown to an
    /// agent. Absent when the core has not seen them (it then says so, it does not show an ID).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guild_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_name: Option<String>,
}

impl DiscordSourceView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("guild_id", &self.guild_id, MAX_NAME_BYTES, false)?;
        check_line("channel_id", &self.channel_id, MAX_NAME_BYTES, false)?;
        check_name("guild_name", &self.guild_name)?;
        check_name("channel_name", &self.channel_name)
    }
}

/// What deletions or role changes are doing: they stop, kept apart from the replies, until the
/// owner has looked at Discord and lifts the stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum DiscordWriteState {
    /// Nothing stops it; whether the agent may do it depends on the bot's permission.
    Ready,
    /// It is stopped until the owner lifts the stop.
    Paused { reason: DiscordReplyPause },
    /// The core could not read the stop state.
    Unknown,
}

/// The connection of the binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum DiscordConnectionState {
    /// The binding exists and is turned off.
    Disabled,
    /// The binding is on but the core does not match it to its intake thread.
    Unresolved { reason: DiscordUnresolvedReason },
    /// Nothing was observed for the current connection yet.
    Unknown,
    /// The core is checking the bot, the channel and the permissions.
    Connecting,
    /// The bot, the channel and the permissions were verified for the current connection.
    Connected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verified_at_ms: Option<i64>,
    },
    /// The core tries again by itself.
    Retrying {
        reason: DiscordProblem,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_attempt_at_ms: Option<i64>,
    },
    /// Something the user has to look at first; the core keeps trying meanwhile.
    Unavailable {
        reason: DiscordProblem,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_attempt_at_ms: Option<i64>,
    },
}

/// Why an enabled binding is not matched. `RootUnavailable` and `ProjectNotRegistered` are
/// not here: a binding without a registered project has no project to be shown for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordUnresolvedReason {
    /// The configuration of this binding has not been recorded by the core yet.
    EpochNotRecorded,
    /// Another binding names the same project.
    ProjectAlreadyBound,
    /// No such thread.
    ThreadNotFound,
    /// The thread belongs to another project.
    ThreadOfAnotherProject,
    /// The thread is not a plain root conversation of its own.
    ThreadNotDedicated,
    /// The thread already holds work that is not Discord intake.
    ThreadHasWorkHistory,
}

/// The fixed kinds of problems a connection can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordProblem {
    /// Discord could not be reached, answered with an error or did not answer in time.
    Network,
    /// Discord asked the core to slow down.
    RateLimited,
    /// The token in the OS keyring changed; the core connects again with the stored one.
    CredentialChanged,
    /// The token is not stored in the OS keyring.
    CredentialMissing,
    /// The OS keyring is locked.
    CredentialLocked,
    /// The OS keyring request was denied or cancelled.
    CredentialDenied,
    /// There is no usable OS keyring.
    CredentialUnavailable,
    /// The stored value cannot be a bot token.
    CredentialMalformed,
    /// The binding does not name an OS keyring entry.
    NotKeyringReference,
    /// Discord does not accept the token (401).
    TokenRejected,
    /// The bot may not do what the binding needs in the channel (403).
    PermissionDenied,
    /// The application does not have the MESSAGE_CONTENT intent.
    MessageContentIntentMissing,
    /// The bot cannot read the channel's history.
    HistoryPermissionMissing,
    /// The token belongs to another bot than the binding names.
    BotMismatch,
    /// The channel is not a text channel of the binding's guild.
    ChannelMismatch,
    /// The core's reply ledger cannot be used, so no connection is made.
    LedgerUnavailable,
}

impl DiscordProblem {
    /// Whether the user has to act before the problem goes away.
    pub const fn needs_user(self) -> bool {
        !matches!(
            self,
            Self::Network | Self::RateLimited | Self::CredentialChanged
        )
    }
}

/// What the channel's replies are doing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum DiscordReplyState {
    /// Every reply waits for the owner's approval.
    Approval,
    /// The binding replies by itself within its budget.
    Automatic,
    /// Replies are stopped until the owner turns the binding off and on again.
    Paused { reason: DiscordReplyPause },
    /// The core could not read the stop state.
    Unknown,
}

/// Why replies are stopped, kept per bot and channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordReplyPause {
    /// Discord rejected the token (401).
    Unauthorized,
    /// The bot may not send in the channel (403).
    Forbidden,
    /// The bot or the destination is not the one the binding names.
    Identity,
    /// A reply may have been sent and is never sent again, or the core could not record the
    /// result of one.
    OutcomeUnknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_is_bounded_and_rejects_unknown_fields() {
        let mut status = ProjectDiscordStatus {
            project: ProjectId::new("p1").unwrap(),
            revision: 7,
            binding_status: DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
                binding: "main".into(),
                intake_thread: "thread-1".into(),
                lead_thread: None,
                waiting: Vec::new(),
                posts: Vec::new(),
                sources: vec![DiscordSourceView {
                    guild_name: None,
                    channel_name: None,
                    guild_id: "111".into(),
                    channel_id: "222".into(),
                    connection: DiscordConnectionState::Connected {
                        verified_at_ms: None,
                    },
                    replies: DiscordReplyState::Approval,
                    deletes: DiscordWriteState::Ready,
                    roles: DiscordWriteState::Paused {
                        reason: DiscordReplyPause::OutcomeUnknown,
                    },
                    sync_incomplete: true,
                }],
            })),
        };
        assert!(status.validate().is_ok());
        let wire = serde_json::to_value(&status).unwrap();
        let mut extra = wire.clone();
        extra["extra"] = serde_json::Value::Bool(true);
        assert!(serde_json::from_value::<ProjectDiscordStatus>(extra).is_err());
        assert_eq!(
            serde_json::from_value::<ProjectDiscordStatus>(wire).unwrap(),
            status
        );
        if let DiscordBindingStatus::Binding(view) = &mut status.binding_status {
            view.binding = "x".repeat(MAX_NAME_BYTES + 1);
        }
        assert!(status.validate().is_err());
    }

    #[test]
    fn the_report_sentence_round_trips_and_no_near_shape_is_taken_for_it() {
        for reported in [
            DiscordPostOutcome::InProgress,
            DiscordPostOutcome::Declined,
            DiscordPostOutcome::Done,
        ] {
            let text = discord_report_notice("Release planning", reported).unwrap();
            assert_eq!(
                parse_discord_report_notice(&text),
                Some(("Release planning", reported))
            );
        }
        // A name with the separator in it is read from the end.
        let tricky = discord_report_notice("a: b", DiscordPostOutcome::Done).unwrap();
        assert_eq!(
            parse_discord_report_notice(&tricky),
            Some(("a: b", DiscordPostOutcome::Done))
        );
        assert_eq!(
            discord_report_notice("x", DiscordPostOutcome::Waiting),
            None
        );
        for near in [
            "Reported by : Done",
            "Reported by Release planning: Waiting",
            "Reported by Release planning: done",
            "Reported by Release planning:Done",
            "Reported by Release planning: Done ",
            "Reported by Release planning: Done\nmore",
            "Reported by Rel\nease: Done",
            "reported by Release planning: Done",
            "Reported to Release planning: Done",
            "Reported by Release planning",
        ] {
            assert_eq!(parse_discord_report_notice(near), None, "{near:?}");
        }
        let long = format!("Reported by {}: Done", "a".repeat(MAX_TITLE_BYTES + 1));
        assert_eq!(parse_discord_report_notice(&long), None);
    }

    #[test]
    fn a_hand_off_is_one_clean_line_and_rejects_unknown_fields() {
        let hand_off = DiscordReplyHandOff {
            conversation: "Release planning".into(),
            reported: DiscordPostOutcome::Done,
        };
        assert!(hand_off.validate().is_ok());
        let wire = serde_json::to_value(&hand_off).unwrap();
        assert_eq!(wire["reported"], "done");
        assert_eq!(
            serde_json::from_value::<DiscordReplyHandOff>(wire.clone()).unwrap(),
            hand_off
        );
        let mut extra = wire;
        extra["lead"] = "x".into();
        assert!(serde_json::from_value::<DiscordReplyHandOff>(extra).is_err());
        for bad in ["", "two\nlines"] {
            let bad = DiscordReplyHandOff {
                conversation: bad.into(),
                ..hand_off.clone()
            };
            assert!(bad.validate().is_err());
        }
    }

    #[test]
    fn only_the_problems_the_user_can_fix_ask_for_the_user() {
        assert!(!DiscordProblem::Network.needs_user());
        assert!(!DiscordProblem::RateLimited.needs_user());
        assert!(!DiscordProblem::CredentialChanged.needs_user());
        assert!(DiscordProblem::CredentialLocked.needs_user());
        assert!(DiscordProblem::TokenRejected.needs_user());
        assert!(DiscordProblem::HistoryPermissionMissing.needs_user());
    }

    #[test]
    fn the_waiting_and_the_posts_are_bounded_and_carry_only_clean_names() {
        let post = |author: &str| DiscordPostView {
            post_id: "post-1".into(),
            author_name: Some(author.into()),
            guild_name: None,
            channel_name: None,
            thread_name: None,
            outcome: Some(DiscordPostOutcome::Waiting),
            reply: None,
        };
        assert!(post("alice").validate().is_ok());
        let answered_only = DiscordPostView {
            outcome: None,
            reply: Some(DiscordPostReply::Sent),
            ..post("carol")
        };
        assert!(answered_only.validate().is_ok());
        assert!(
            serde_json::to_value(&answered_only)
                .unwrap()
                .get("outcome")
                .is_none(),
            "a post that was not handed on has no outcome"
        );
        assert!(post("ali\nce").validate().is_err());
        assert!(
            post(&"a".repeat(MAX_DISPLAY_NAME_BYTES + 1))
                .validate()
                .is_err()
        );
        let wire = serde_json::to_value(post("alice")).unwrap();
        assert!(wire.get("reply").is_none() && wire.get("guild_name").is_none());
        let mut extra = wire;
        extra["author_id"] = "1".into();
        assert!(serde_json::from_value::<DiscordPostView>(extra).is_err());
    }
}
