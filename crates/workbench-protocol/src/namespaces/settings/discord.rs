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
    limits::MAX_NAME_BYTES,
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
}

impl DiscordBindingView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("binding", &self.binding, MAX_NAME_BYTES, false)?;
        check_line("intake_thread", &self.intake_thread, MAX_NAME_BYTES, false)?;
        check_count("sources", self.sources.len(), super::MAX_CHANNELS)?;
        self.sources
            .iter()
            .try_for_each(DiscordSourceView::validate)
    }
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
}

impl DiscordSourceView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("guild_id", &self.guild_id, MAX_NAME_BYTES, false)?;
        check_line("channel_id", &self.channel_id, MAX_NAME_BYTES, false)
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
                sources: vec![DiscordSourceView {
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
    fn only_the_problems_the_user_can_fix_ask_for_the_user() {
        assert!(!DiscordProblem::Network.needs_user());
        assert!(!DiscordProblem::RateLimited.needs_user());
        assert!(!DiscordProblem::CredentialChanged.needs_user());
        assert!(DiscordProblem::CredentialLocked.needs_user());
        assert!(DiscordProblem::TokenRejected.needs_user());
        assert!(DiscordProblem::HistoryPermissionMissing.needs_user());
    }
}
