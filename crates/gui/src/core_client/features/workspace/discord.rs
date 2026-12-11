//! What the sidebar and the Discord pane show of a project's Discord binding (issue #1413).
//!
//! The pane reports each parent channel's connection, its stopped writes (replies, deletes and role
//! changes) and its sync as the core observed them, and says where the owner changes what is wrong
//! (Project settings, or the Config file where the form cannot). Drawing it sends nothing. The only
//! thing it does is lift one stop at a time, after one confirmation, and **Open intake thread**,
//! which only selects an existing thread. The same project view feeds the project row, the intake
//! thread row and the pane, so the three never disagree.
use egui::Color32;
use workbench_protocol::namespaces::settings::{
    DiscordBindingStatus, DiscordBindingView, DiscordConnectionState, DiscordObservationFailure,
    DiscordPostOutcome, DiscordPostReply, DiscordPostView, DiscordProblem, DiscordReplyPause,
    DiscordReplyState, DiscordSourceView, DiscordUnresolvedReason, DiscordWaitReason,
    DiscordWaitingView, DiscordWriteScope, DiscordWriteState,
};

use crate::panes::sidebar_widgets::DiscordMark;
use crate::theme::tokens::palette;

/// What the core said about a project's Discord binding. A project without an entry is still
/// being read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::core_client) enum DiscordState {
    Ready {
        /// Orders the answers of the core connection this was read on; never compared with
        /// a number from another connection.
        revision: u64,
        status: DiscordBindingStatus,
    },
    /// The core could not answer.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    Muted,
    Ok,
    Running,
    Warn,
    Err,
}

impl Tone {
    pub(super) fn color(self) -> Color32 {
        match self {
            Self::Muted => palette().TEXT_MUTED,
            Self::Ok => palette().SUCCESS,
            Self::Running => palette().RUNNING,
            Self::Warn => palette().WARNING_FG,
            Self::Err => palette().ERROR_FG,
        }
    }
}

/// One fact of the card: its headline, what it means and what the owner does about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Block {
    pub(super) tone: Tone,
    pub(super) title: String,
    pub(super) lines: Vec<String>,
    pub(super) steps: Vec<String>,
}

impl Block {
    fn new(tone: Tone, title: impl Into<String>) -> Self {
        Self {
            tone,
            title: title.into(),
            lines: Vec::new(),
            steps: Vec::new(),
        }
    }

    fn line(mut self, line: impl Into<String>) -> Self {
        self.lines.push(line.into());
        self
    }

    fn step(mut self, step: impl Into<String>) -> Self {
        self.steps.push(step.into());
        self
    }
}

/// What the Project settings form can change, which decides where the pane sends the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Editing {
    /// The fields, the token and Enabled.
    Form,
    /// The form is not available (the settings are unread or unreadable): the Config file.
    File,
}

impl Editing {
    fn token(self) -> bool {
        self != Self::File
    }
    fn fields(self) -> bool {
        self == Self::Form
    }
}

const CONFIG_WHERE: &str = "in the Config file";
const DISCORD_CLOSED_OLD_INTAKE: &str =
    "The earlier intake thread cannot be continued; do not reuse it.";
const DISCORD_CLOSED_STOP: &str = "Then quit evorch.";
const DISCORD_CLOSED_MOVE: &str =
    "Move discord-epochs.json out of its Config folder (or delete it).";
const DISCORD_CLOSED_START: &str = "Start evorch again. Discord then connects as new connections; what was not collected is shown as Sync incomplete.";

/// The new intake thread, saved while Discord is still closed: the order matters, because a new
/// thread saved after the restart would not carry the warning about the position that was lost.
fn thread_save_advice(edit: Editing) -> &'static str {
    if edit.fields() {
        "Create a new thread for this project, copy its ID with “Copy thread ID”, paste it into Intake thread in Project settings and save."
    } else {
        "Create a new thread for this project, copy its ID with “Copy thread ID”, paste it into intake_thread in the Config file and save."
    }
}

fn thread_advice(edit: Editing) -> &'static str {
    if edit.fields() {
        "Create a new thread for this project, copy its ID with “Copy thread ID”, and paste it into Intake thread in Project settings."
    } else {
        "Create a new thread for this project, copy its ID with “Copy thread ID”, and paste it into intake_thread in the Config file."
    }
}

fn unresolved(reason: DiscordUnresolvedReason, intake: &str, edit: Editing) -> Block {
    use DiscordUnresolvedReason as R;
    let waiting = |detail: String| {
        Block::new(Tone::Warn, "Waiting for a usable intake thread")
            .line(detail)
            .step(thread_advice(edit))
    };
    match reason {
        R::EpochNotRecorded => Block::new(Tone::Running, "Applying the settings…").line(
            "The core has not recorded this configuration yet. A save in the GUI is picked up at once, a hand edit on the next 30 s check.",
        ),
        R::ProjectAlreadyBound => Block::new(Tone::Warn, "Another binding names this project")
            .line("A project can have only one Discord binding, so none of them is used.")
            .step(format!("Remove the extra binding {CONFIG_WHERE}.")),
        R::ThreadNotFound => waiting(format!("The intake thread {intake} does not exist.")),
        R::ThreadOfAnotherProject => waiting(format!("The intake thread {intake} belongs to another project.")),
        R::ThreadNotDedicated => waiting(format!(
            "The intake thread {intake} is not a plain root conversation (a fork, lane, setup, archived or replaced thread)."
        )),
        R::ThreadHasWorkHistory => waiting(format!(
            "The intake thread {intake} already has work history that is not Discord intake."
        )),
    }
}

fn problem(problem: DiscordProblem, retrying: bool, edit: Editing) -> Block {
    use DiscordProblem as P;
    let tone = Tone::Warn;
    let (title, line, step): (&str, &str, Option<&str>) = match problem {
        P::Network => (
            "Can’t reach Discord",
            "Network or Discord error. evorch tries again by itself; nothing is sent meanwhile.",
            None,
        ),
        P::RateLimited => (
            "Discord asked evorch to slow down",
            "evorch waits for the time Discord gave and tries again. Replies are not stopped by this.",
            None,
        ),
        P::CredentialChanged => (
            "Reconnecting with the stored token",
            "The token in the OS keyring changed, so the old connection ended. evorch connects again with the stored one.",
            None,
        ),
        P::CredentialMissing => (
            "Bot token not found",
            "No token is stored in the OS keyring for this binding.",
            Some(if edit.token() {
                "Store the bot token in Project settings."
            } else {
                "Store the bot token in the OS keyring (docs/discord.md §3)."
            }),
        ),
        P::CredentialLocked => (
            "OS keyring is locked",
            "evorch cannot read the token. It tries again within a minute.",
            Some("Unlock your keyring."),
        ),
        P::CredentialDenied => (
            "OS keyring request was denied",
            "The keyring did not give the token to evorch.",
            Some("Allow the request when the keyring asks again."),
        ),
        P::CredentialUnavailable => (
            "No usable OS keyring",
            "evorch keeps the bot token only in the OS keyring and has none to use.",
            Some("Start or unlock a Secret Service keyring (docs/discord.md §3)."),
        ),
        P::CredentialMalformed => (
            "The stored value is not a bot token",
            "The keyring entry cannot be a Discord bot token.",
            Some(if edit.token() {
                "Store the bare bot token again in Project settings."
            } else {
                "Store the bare bot token again (docs/discord.md §3)."
            }),
        ),
        P::NotKeyringReference => (
            "The credential is not an OS keyring entry",
            "The binding does not name the OS keyring service evorch reads.",
            Some(
                "Use type = \"keyring\" and service = \"evorch\" for the binding in the Config file.",
            ),
        ),
        P::TokenRejected => (
            "Bot token rejected (401)",
            "Discord does not accept the stored token.",
            Some(if edit.token() {
                "Replace the bot token in Project settings."
            } else {
                "Replace the bot token in the OS keyring."
            }),
        ),
        P::PermissionDenied => (
            "Missing permission (403)",
            "The bot may not read or send in the channel.",
            Some(
                "Check View Channel, Read Message History and Send Messages for the bot on the channel.",
            ),
        ),
        P::MessageContentIntentMissing => (
            "MESSAGE_CONTENT intent is off",
            "Without it Discord sends the messages empty.",
            Some("Turn on MESSAGE_CONTENT for the application in the Discord Developer Portal."),
        ),
        P::HistoryPermissionMissing => (
            "Can’t read the channel history",
            "Discord would answer every history request with nothing.",
            Some("Give the bot View Channel and Read Message History on the channel."),
        ),
        P::BotMismatch => (
            "The token belongs to another bot",
            "The token is not the bot named by bot_user_id.",
            Some(if edit.token() {
                "Store the token of the bot the binding names. A binding’s bot is changed only by editing bot_user_id in the Config file."
            } else {
                "Fix bot_user_id or the token."
            }),
        ),
        P::ChannelMismatch => (
            "Not a text channel of this guild",
            "The channel is not an ordinary text channel of the binding’s guild.",
            Some(if edit.fields() {
                "Fix the Guild ID or Channel ID in Project settings."
            } else {
                "Fix guild_id or channel_id in the Config file."
            }),
        ),
        P::LedgerUnavailable => (
            "The reply ledger can’t be used",
            "evorch makes no connection while it cannot record replies.",
            Some("Check the core’s log and the free space of its data directory."),
        ),
    };
    let mut block = Block::new(tone, title).line(line);
    if !retrying && let Some(step) = step {
        block = block.step(step);
    }
    block
}
fn write_label(scope: DiscordWriteScope) -> &'static str {
    match scope {
        DiscordWriteScope::Replies => "Replies",
        DiscordWriteScope::Deletes => "Deletes",
        DiscordWriteScope::Roles => "Role changes",
    }
}

/// The short reason of a stop, as the pane's row shows it.
pub(super) fn stop_reason(scope: DiscordWriteScope, reason: DiscordReplyPause) -> &'static str {
    match reason {
        DiscordReplyPause::Unauthorized => "Bot token rejected (401)",
        DiscordReplyPause::Forbidden => "Missing permission (403)",
        DiscordReplyPause::Identity => "Bot or channel mismatch",
        DiscordReplyPause::OutcomeUnknown => match scope {
            DiscordWriteScope::Replies => "Outcome unknown. Check Discord",
            DiscordWriteScope::Deletes => "Outcome unknown. Check Discord",
            DiscordWriteScope::Roles => "Outcome unknown. Check members in Discord",
        },
    }
}

/// What a stop of `scope` means and what the owner does before lifting it.
fn pause(
    scope: DiscordWriteScope,
    reason: DiscordReplyPause,
    channel: &str,
    edit: Editing,
) -> Block {
    let what = write_label(scope);
    let (title, line, step): (String, &str, &str) = match reason {
        DiscordReplyPause::Unauthorized => (
            format!("{what} stopped · bot token rejected (401)"),
            "Discord does not accept the stored token.",
            if edit.token() {
                "Replace the bot token in Project settings."
            } else {
                "Replace the bot token in the OS keyring."
            },
        ),
        DiscordReplyPause::Forbidden => (
            format!("{what} stopped · missing permission (403)"),
            "The bot may not do this on Discord. Check its permissions on the channel (or, for role changes, Manage Roles and its position in the guild).",
            "Fix the bot’s permissions in Discord.",
        ),
        DiscordReplyPause::Identity => (
            format!("{what} stopped · bot or channel mismatch"),
            "The token or the channel is not the one the binding names.",
            if edit.fields() {
                "Fix the Channel ID in Project settings, or store the token of the bot the binding names."
            } else if edit.token() {
                "Fix channel_id or bot_user_id in the Config file, or store the token of the bot the binding names."
            } else {
                "Fix bot_user_id, channel_id or the token."
            },
        ),
        DiscordReplyPause::OutcomeUnknown => (
            format!("{what} stopped · an outcome is unknown"),
            "It may or may not have happened on Discord, or the core could not record it. evorch never repeats or reverts it; check Discord and do it by hand if needed.",
            "Check Discord.",
        ),
    };
    let scope_line = match scope {
        DiscordWriteScope::Roles => format!("Stopped for the guild of {channel}."),
        _ => format!("Stopped for {channel} and its threads, whatever the connection shows."),
    };
    Block::new(Tone::Err, title)
        .line(scope_line)
        .line(line)
        .step(step)
        .step("Then press Resume. That is your re-enable; nothing else lifts a stop.")
}

/// One source of the binding, flattened: what its connection row needs.
#[derive(Debug, Clone)]
pub(super) struct FlatView {
    pub(super) intake_thread: String,
    pub(super) channel_name: Option<String>,
    pub(super) connection: DiscordConnectionState,
    pub(super) sync_incomplete: bool,
}

impl FlatView {
    pub(super) fn source(intake_thread: &str, source: &DiscordSourceView) -> Self {
        Self {
            intake_thread: intake_thread.to_owned(),
            channel_name: source.channel_name.clone(),
            connection: source.connection.clone(),
            sync_incomplete: source.sync_incomplete,
        }
    }
}

fn connection(view: &FlatView, edit: Editing) -> Block {
    match &view.connection {
        DiscordConnectionState::Disabled => Block::new(Tone::Muted, "Disabled")
            .line("Nothing is read or sent. The settings are kept."),
        DiscordConnectionState::Unresolved { reason } => {
            unresolved(*reason, &view.intake_thread, edit)
        }
        DiscordConnectionState::Unknown => Block::new(Tone::Muted, "Not checked yet")
            .line("The core has not looked at this connection yet."),
        DiscordConnectionState::Connecting => Block::new(Tone::Running, "Connecting…")
            .line("Checking the bot, the channel, MESSAGE_CONTENT and read permissions."),
        DiscordConnectionState::Connected { .. } => {
            Block::new(Tone::Ok, "Connected").line(format!(
                "{} · checked every 30 s",
                channel_label(view.channel_name.as_deref())
            ))
        }
        DiscordConnectionState::Retrying { reason, .. } => problem(*reason, true, edit),
        DiscordConnectionState::Unavailable { reason, .. } => problem(*reason, false, edit),
    }
}

/// What to tell the owner about an incomplete sync. The wire flag is "the history cannot be
/// read now" or "a stored mark", and the two cannot be told apart while the first holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncGuidance {
    /// The connection cannot read the history: restore the permission first.
    PermissionFirst,
    /// Messages may be waiting: look at the intake thread; a message there acknowledges.
    Uncollected,
}

/// The guidance of a binding, or none while its sync is complete.
pub(super) fn sync_guidance(view: &FlatView) -> Option<SyncGuidance> {
    if !view.sync_incomplete {
        return None;
    }
    let history_unreadable = matches!(
        view.connection,
        DiscordConnectionState::Retrying {
            reason: DiscordProblem::HistoryPermissionMissing,
            ..
        } | DiscordConnectionState::Unavailable {
            reason: DiscordProblem::HistoryPermissionMissing,
            ..
        }
    );
    Some(if history_unreadable {
        SyncGuidance::PermissionFirst
    } else {
        SyncGuidance::Uncollected
    })
}

impl SyncGuidance {
    pub(super) fn block(self) -> Block {
        let block = Block::new(Tone::Warn, "Sync incomplete");
        match self {
            Self::PermissionFirst => block
                .line("The bot cannot read the channel history, so messages may be waiting that were not collected.")
                .step("Give the bot View Channel and Read Message History on the channel.")
                .step("If this stays after the connection verifies again, open the intake thread and check it."),
            Self::Uncollected => block
                .line("Some messages may not have been collected. They are not treated as read.")
                .step("Open the intake thread and check it. To mark it as checked, send a message there."),
        }
    }

    /// The tooltip of the chip on the intake row.
    pub(super) fn tooltip(self) -> &'static str {
        match self {
            Self::PermissionFirst => {
                "Discord messages may not have been collected because the bot cannot read the history. Give the bot View Channel and Read Message History first, then check this thread."
            }
            Self::Uncollected => {
                "Some Discord messages may not have been collected. Check this thread; to mark it as checked, send a message here."
            }
        }
    }
}

/// The sync guidance of the first source that has one: what the intake thread row's chip says.
pub(super) fn first_sync(view: &DiscordBindingView) -> Option<SyncGuidance> {
    view.sources
        .iter()
        .find_map(|source| sync_guidance(&FlatView::source(&view.intake_thread, source)))
}

/// What the pane says for a project that has no binding to list: not read yet, unreadable, not set
/// up, closed or not observed. A binding has none (its sources are listed).
pub(super) fn unbound(state: Option<&DiscordState>, edit: Editing) -> Option<Block> {
    let status = match state {
        None => return Some(Block::new(Tone::Muted, "Reading the Discord status…")),
        Some(DiscordState::Unavailable) => {
            return Some(
                Block::new(Tone::Warn, "The Discord status could not be read")
                    .line("Open the pane again to ask once more."),
            );
        }
        Some(DiscordState::Ready { status, .. }) => status,
    };
    Some(match status {
        DiscordBindingStatus::NotConfigured => Block::new(Tone::Muted, "Not set up")
            .line("No Discord binding names this project’s root.")
            .step(if edit.fields() {
                "Open Project settings, fill in the Discord settings, store the bot token, save, then turn Enabled on.".to_owned()
            } else {
                format!("Add a [discord.bindings.<name>] block {CONFIG_WHERE} (docs/discord.md §4). A binding whose project_root does not resolve to a registered project’s root is not shown here.")
            }),
        DiscordBindingStatus::Unobserved { reason } => {
            let block = Block::new(Tone::Warn, "The Discord status is not available");
            match reason {
                DiscordObservationFailure::DiscordUnavailable => block
                    .line("Discord is closed on this core: its saved connection state cannot be used.")
                    .step(DISCORD_CLOSED_OLD_INTAKE)
                    .step(thread_save_advice(edit))
                    .step(DISCORD_CLOSED_STOP)
                    .step(DISCORD_CLOSED_MOVE)
                    .step(DISCORD_CLOSED_START),
                DiscordObservationFailure::SettingsUnreadable => {
                    block.line("The user configuration cannot be read, so no binding is judged.")
                }
                DiscordObservationFailure::StateUnreadable => {
                    block.line("The workspace or the database cannot be read.")
                }
            }
        }
        DiscordBindingStatus::Closed { .. } => Block::new(Tone::Warn, "Closed: set this project up again")
            .line("The binding of this project is in the form of the earlier version. Nothing is connected or sent for it.")
            .step(if edit.fields() {
                "Open Project settings, fill in the Discord settings, store the bot token if needed, save, then turn Enabled on.".to_owned()
            } else {
                format!("Replace the binding {CONFIG_WHERE} with the guilds and channels form (docs/discord.md §4).")
            }),
        DiscordBindingStatus::Binding(_) => return None,
    })
}

/// How a channel's replies are decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReplyMode {
    Approval,
    Automatic,
    Unknown,
}

/// A parent channel's row of the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SourceRow {
    pub(super) guild_id: String,
    pub(super) channel_id: String,
    pub(super) guild_name: Option<String>,
    pub(super) channel_name: Option<String>,
    pub(super) tone: Tone,
    pub(super) title: String,
    /// What the core knows of why the channel is not connected, then what to do about it: the
    /// lines and steps of its connection block, none while it is fine.
    pub(super) notes: Vec<String>,
    pub(super) reply: ReplyMode,
    pub(super) stopped: Vec<DiscordWriteScope>,
    pub(super) sync: bool,
}

/// One stop the owner can lift: the channel it is kept for (for role changes any channel of the
/// guild) and what it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stop {
    pub(super) scope: DiscordWriteScope,
    pub(super) guild_id: String,
    pub(super) channel_id: String,
    pub(super) guild_name: Option<String>,
    pub(super) channel_name: Option<String>,
    pub(super) reason: DiscordReplyPause,
    pub(super) block: Block,
}

/// The sync of a source that is incomplete, with its guidance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SyncRow {
    pub(super) channel_id: String,
    pub(super) channel_name: Option<String>,
    pub(super) guidance: SyncGuidance,
}

/// A channel as the owner's screen says it: its name, or that the name is not known. Never an ID.
pub(super) fn channel_label(name: Option<&str>) -> String {
    name.map_or_else(|| "Unknown channel".to_owned(), |name| format!("#{name}"))
}

/// A guild as the owner's screen says it: its name, or that the name is not known. Never an ID.
pub(super) fn guild_label(name: Option<&str>) -> String {
    name.map_or_else(|| "Unknown server".to_owned(), str::to_owned)
}

/// A binding as the pane lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Listing {
    pub(super) intake_thread: String,
    pub(super) hand_off: Option<String>,
    pub(super) ok: usize,
    pub(super) total: usize,
    pub(super) rows: Vec<SourceRow>,
    pub(super) stops: Vec<Stop>,
    /// A stop whose state the core could not read: nothing is shown as lifted or sendable.
    pub(super) unreadable: Vec<(DiscordWriteScope, String)>,
    /// The names of the channels by ID, for the lines that mention one. Display only.
    pub(super) names: std::collections::BTreeMap<String, Option<String>>,
    pub(super) syncs: Vec<SyncRow>,
    /// What waits to reach a conversation or the intake, and the posts handed on or answered, as
    /// the core reports them: names only, never an ID.
    pub(super) waiting: Vec<DiscordWaitingView>,
    pub(super) posts: Vec<DiscordPostView>,
}

impl Listing {
    pub(super) fn of(view: &DiscordBindingView, edit: Editing) -> Self {
        let mut listing = Self {
            intake_thread: view.intake_thread.clone(),
            hand_off: view.lead_thread.clone(),
            ok: 0,
            total: view.sources.len(),
            rows: Vec::new(),
            stops: Vec::new(),
            unreadable: Vec::new(),
            names: std::collections::BTreeMap::new(),
            syncs: Vec::new(),
            waiting: view.waiting.clone(),
            posts: view.posts.clone(),
        };
        let mut guilds_with_role_stop = std::collections::BTreeSet::new();
        for source in &view.sources {
            let flat = FlatView::source(&view.intake_thread, source);
            let connection = connection(&flat, edit);
            listing
                .names
                .insert(source.channel_id.clone(), source.channel_name.clone());
            let mut stopped = Vec::new();
            let mut healthy = matches!(source.connection, DiscordConnectionState::Connected { .. });
            let writes = [
                (DiscordWriteScope::Replies, reply_state(&source.replies)),
                (DiscordWriteScope::Deletes, Some(source.deletes.clone())),
                (DiscordWriteScope::Roles, Some(source.roles.clone())),
            ];
            for (scope, state) in writes {
                let paused = match state {
                    Some(DiscordWriteState::Paused { reason }) => Some(reason),
                    Some(DiscordWriteState::Unknown) => {
                        healthy = false;
                        let seen = (scope == DiscordWriteScope::Roles
                            && !guilds_with_role_stop.insert(source.guild_id.clone()))
                            || listing
                                .unreadable
                                .iter()
                                .any(|(s, c)| *s == scope && *c == source.channel_id);
                        if !seen {
                            listing.unreadable.push((scope, source.channel_id.clone()));
                        }
                        None
                    }
                    _ => None,
                };
                if let Some(reason) = paused {
                    healthy = false;
                    stopped.push(scope);
                    // Role changes are kept per guild: the guild's sources show the same stop.
                    let once = scope != DiscordWriteScope::Roles
                        || guilds_with_role_stop.insert(source.guild_id.clone());
                    if once {
                        listing.stops.push(Stop {
                            scope,
                            guild_id: source.guild_id.clone(),
                            channel_id: source.channel_id.clone(),
                            guild_name: source.guild_name.clone(),
                            channel_name: source.channel_name.clone(),
                            reason,
                            block: pause(
                                scope,
                                reason,
                                &channel_label(source.channel_name.as_deref()),
                                edit,
                            ),
                        });
                    }
                }
            }
            let guidance = sync_guidance(&flat);
            if let Some(guidance) = guidance {
                healthy = false;
                listing.syncs.push(SyncRow {
                    channel_id: source.channel_id.clone(),
                    channel_name: source.channel_name.clone(),
                    guidance,
                });
            }
            if healthy {
                listing.ok += 1;
            }
            let tone = if stopped.is_empty() {
                if guidance.is_some() && connection.tone == Tone::Ok {
                    Tone::Warn
                } else {
                    connection.tone
                }
            } else {
                Tone::Err
            };
            listing.rows.push(SourceRow {
                guild_id: source.guild_id.clone(),
                channel_id: source.channel_id.clone(),
                guild_name: source.guild_name.clone(),
                channel_name: source.channel_name.clone(),
                tone,
                title: connection.title,
                notes: if connection.tone == Tone::Ok {
                    Vec::new()
                } else {
                    connection
                        .lines
                        .into_iter()
                        .chain(connection.steps)
                        .collect()
                },
                reply: match source.replies {
                    DiscordReplyState::Automatic => ReplyMode::Automatic,
                    DiscordReplyState::Approval => ReplyMode::Approval,
                    _ => ReplyMode::Unknown,
                },
                stopped,
                sync: guidance.is_some(),
            });
        }
        listing
    }

    /// The channels' stops, the first of them for the row's headline.
    pub(super) fn stopped(&self) -> usize {
        self.stops.len() + self.unreadable.len()
    }
}

/// The posts that wait, by the thread whose row carries the count: the conversation posts are
/// handed to, and the intake for outcomes on their way back.
pub(super) fn waiting_by_thread(view: &DiscordBindingView) -> Vec<(&str, u32)> {
    use workbench_protocol::namespaces::settings::DiscordWaitDirection;
    let total = |direction| {
        view.waiting
            .iter()
            .filter(|waiting| waiting.direction == direction)
            .map(|waiting| waiting.count)
            .sum::<u32>()
    };
    let mut counted = Vec::new();
    let to_lead = total(DiscordWaitDirection::ToConversation);
    if let (Some(lead), true) = (view.lead_thread.as_deref(), to_lead > 0) {
        counted.push((lead, to_lead));
    }
    let to_intake = total(DiscordWaitDirection::ToIntake);
    if to_intake > 0 {
        counted.push((view.intake_thread.as_str(), to_intake));
    }
    counted
}

/// Why something waits, as a chip: its words, its tone, and whether the owner's way out is to pick
/// another conversation.
pub(super) fn wait_reason(reason: DiscordWaitReason) -> (&'static str, Tone, bool) {
    match reason {
        DiscordWaitReason::WaitingForYou => ("Waiting for you", Tone::Warn, false),
        DiscordWaitReason::ConversationStopped => ("Conversation stopped", Tone::Warn, false),
        DiscordWaitReason::ConversationArchived => ("Conversation archived", Tone::Err, true),
        DiscordWaitReason::HistoryUnverified => {
            ("Can't confirm conversation history", Tone::Err, true)
        }
        DiscordWaitReason::IntakeStopped => ("Intake stopped", Tone::Warn, false),
    }
}

/// What the conversation reported of a post, as a chip.
pub(super) fn post_outcome(outcome: DiscordPostOutcome) -> (&'static str, Tone) {
    match outcome {
        DiscordPostOutcome::Waiting => ("Waiting", Tone::Muted),
        DiscordPostOutcome::InProgress => ("In progress", Tone::Running),
        DiscordPostOutcome::Declined => ("Declined", Tone::Muted),
        DiscordPostOutcome::Done => ("Done", Tone::Ok),
    }
}

/// What became of the reply to a post, as a chip.
pub(super) fn post_reply(reply: DiscordPostReply) -> (&'static str, Tone) {
    match reply {
        DiscordPostReply::NeedsApproval => ("Needs approval", Tone::Warn),
        DiscordPostReply::Sent => ("Sent", Tone::Ok),
        DiscordPostReply::Unknown => ("Unknown", Tone::Err),
    }
}

/// The post as the list names it: the guild, the channel and the thread when it is in one. Two
/// guilds may have a channel of one name, so the guild is part of it. Names the core saw; an
/// unknown one is said so, never replaced by an ID.
pub(super) fn post_place(post: &DiscordPostView) -> String {
    let channel = channel_label(post.channel_name.as_deref());
    let place = format!(
        "{} › {}",
        guild_label(post.guild_name.as_deref()),
        channel.trim_start_matches('#')
    );
    match post.thread_name.as_deref() {
        Some(thread) => format!("{place} › {thread}"),
        None => place,
    }
}

fn reply_state(state: &DiscordReplyState) -> Option<DiscordWriteState> {
    match state {
        DiscordReplyState::Paused { reason } => Some(DiscordWriteState::Paused { reason: *reason }),
        DiscordReplyState::Unknown => Some(DiscordWriteState::Unknown),
        DiscordReplyState::Approval | DiscordReplyState::Automatic => None,
    }
}

/// The guilds the core is connected to now: those of which a source is `Connected` in the latest
/// status of the project. Nothing known says none, so a role is then typed by its ID.
pub(in crate::core_client) fn connected_guilds(state: Option<&DiscordState>) -> Vec<String> {
    let Some(DiscordState::Ready {
        status: DiscordBindingStatus::Binding(view),
        ..
    }) = state
    else {
        return Vec::new();
    };
    let mut guilds: Vec<String> = view
        .sources
        .iter()
        .filter(|source| matches!(source.connection, DiscordConnectionState::Connected { .. }))
        .map(|source| source.guild_id.clone())
        .collect();
    guilds.sort();
    guilds.dedup();
    guilds
}

/// The project row's mark. A project without a binding has none, and one the core could not
/// read says so instead of looking healthy.
pub(super) fn mark(state: Option<&DiscordState>) -> Option<(Tone, String)> {
    let DiscordState::Ready { status, .. } = state? else {
        return None;
    };
    let view = match status {
        DiscordBindingStatus::NotConfigured => return None,
        DiscordBindingStatus::Unobserved { .. } => {
            return Some((
                Tone::Warn,
                "Discord · status not available. Open Discord pane".to_owned(),
            ));
        }
        DiscordBindingStatus::Closed { .. } => {
            return Some((
                Tone::Warn,
                "Discord · closed, set the project up again. Open Discord pane".to_owned(),
            ));
        }
        DiscordBindingStatus::Binding(view) => view,
    };
    let listing = Listing::of(view, Editing::File);
    let tone = listing
        .rows
        .iter()
        .map(|row| row.tone)
        .max_by_key(|tone| match tone {
            Tone::Err => 4,
            Tone::Warn => 3,
            Tone::Running => 2,
            Tone::Ok => 1,
            Tone::Muted => 0,
        })
        .unwrap_or(Tone::Muted);
    let mut text = format!("Discord · {}/{} OK", listing.ok, listing.total);
    if listing.stopped() > 0 {
        text.push_str(&format!(" · {} stopped", listing.stopped()));
    }
    if !listing.syncs.is_empty() {
        text.push_str(" · sync incomplete");
    }
    Some((tone, format!("{text}. Open Discord pane")))
}

/// What the project row draws: a muted chat icon while all is well, a colored dot when
/// something asks for attention.
pub(super) fn row_mark<'a>(mark: &'a Option<(Tone, String)>) -> Option<DiscordMark<'a>> {
    let (tone, text) = mark.as_ref()?;
    Some(DiscordMark {
        tooltip: text,
        dot: matches!(tone, Tone::Warn | Tone::Err | Tone::Running).then(|| tone.color()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(
        connection: DiscordConnectionState,
        replies: DiscordReplyState,
        sync: bool,
    ) -> DiscordBindingView {
        DiscordBindingView {
            binding: "main".into(),
            intake_thread: "thread-intake".into(),
            lead_thread: None,
            waiting: Vec::new(),
            posts: Vec::new(),
            sources: vec![DiscordSourceView {
                guild_name: None,
                channel_name: Some("ops".into()),
                guild_id: "111".into(),
                channel_id: "222".into(),
                connection,
                replies,
                deletes: DiscordWriteState::Ready,
                roles: DiscordWriteState::Ready,
                sync_incomplete: sync,
            }],
        }
    }

    fn state(view: DiscordBindingView) -> DiscordState {
        DiscordState::Ready {
            revision: 1,
            status: DiscordBindingStatus::Binding(Box::new(view)),
        }
    }

    const CONNECTED: DiscordConnectionState = DiscordConnectionState::Connected {
        verified_at_ms: None,
    };

    // Given: a connected channel whose replies are stopped (403) and whose sync is incomplete
    // When: the listing and the row mark are built
    // Then: the connection, the stop and the sync are three separate facts, the stop names its
    //       channel and how to lift it, and the mark counts the channel as not fine
    #[test]
    fn the_three_facts_stand_side_by_side() {
        let view = binding(
            CONNECTED,
            DiscordReplyState::Paused {
                reason: DiscordReplyPause::Forbidden,
            },
            true,
        );
        let listing = Listing::of(&view, Editing::Form);
        assert_eq!(listing.rows[0].title, "Connected");
        assert_eq!(listing.stops.len(), 1);
        let stop = &listing.stops[0];
        assert_eq!(
            stop.block.title,
            "Replies stopped · missing permission (403)"
        );
        assert!(stop.block.lines.iter().any(|line| line.contains("#ops")));
        assert!(stop.block.steps.iter().any(|step| step.contains("Resume")));
        assert_eq!(listing.syncs.len(), 1);
        assert_eq!((listing.ok, listing.total), (0, 1));
        let (tone, text) = mark(Some(&state(view))).unwrap();
        assert_eq!(tone, Tone::Err);
        assert_eq!(
            text,
            "Discord · 0/1 OK · 1 stopped · sync incomplete. Open Discord pane"
        );
    }

    // Given: a core whose Discord connection is closed because its saved state cannot be used
    // When: the pane's block is built, for the form and for the Config file
    // Then: it names the file to remove and the new intake thread the owner has to choose, in the
    //       order that cannot lose the position, and points at the right place for the thread
    #[test]
    fn a_closed_discord_connection_states_the_way_out() {
        let state = DiscordState::Ready {
            revision: 1,
            status: DiscordBindingStatus::Unobserved {
                reason: DiscordObservationFailure::DiscordUnavailable,
            },
        };
        for (edit, field) in [
            (Editing::Form, "Intake thread in Project settings"),
            (Editing::File, "intake_thread"),
        ] {
            let block = unbound(Some(&state), edit).unwrap();
            let steps = &block.steps;
            assert_eq!(steps.len(), 5, "{steps:?}");
            assert!(steps[0].contains("cannot be continued"), "{steps:?}");
            assert!(
                steps[1].contains("Create a new thread")
                    && steps[1].contains(field)
                    && steps[1].contains("save"),
                "{steps:?}"
            );
            assert!(steps[2].contains("quit evorch"), "{steps:?}");
            assert!(steps[3].contains("discord-epochs.json"), "{steps:?}");
            assert!(steps[4].contains("Start evorch"), "{steps:?}");
        }
    }

    #[test]
    fn a_project_without_a_binding_has_no_mark_and_an_unread_one_is_not_healthy() {
        let none = DiscordState::Ready {
            revision: 1,
            status: DiscordBindingStatus::NotConfigured,
        };
        assert!(mark(Some(&none)).is_none());
        assert!(mark(None).is_none());
        let unread = DiscordState::Ready {
            revision: 1,
            status: DiscordBindingStatus::Unobserved {
                reason: DiscordObservationFailure::StateUnreadable,
            },
        };
        assert_eq!(mark(Some(&unread)).unwrap().0, Tone::Warn);
        assert!(
            unbound(
                Some(&state(binding(
                    CONNECTED,
                    DiscordReplyState::Approval,
                    false
                ))),
                Editing::Form
            )
            .is_none()
        );
    }

    // Given: a binding that is turned off while its replies are stopped with an unknown outcome
    // When: the listing is built
    // Then: the stop is still listed and names the channel it holds for, which the connection row
    //       (Disabled) does not
    #[test]
    fn a_stop_names_its_channel_whatever_the_connection_shows() {
        let view = binding(
            DiscordConnectionState::Disabled,
            DiscordReplyState::Paused {
                reason: DiscordReplyPause::OutcomeUnknown,
            },
            false,
        );
        let listing = Listing::of(&view, Editing::File);
        assert_eq!(listing.rows[0].title, "Disabled");
        assert!(
            listing.rows[0]
                .notes
                .iter()
                .all(|note| !note.contains("#ops"))
        );
        let stop = &listing.stops[0];
        assert_eq!(stop.block.title, "Replies stopped · an outcome is unknown");
        assert!(stop.block.lines.iter().any(|line| line.contains("#ops")));
    }

    fn all_text(block: &Block) -> String {
        block
            .lines
            .iter()
            .chain(&block.steps)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }

    // Given: bindings whose sync is complete, incomplete for a lost history permission (Retrying or
    //        Unavailable), or incomplete under any other connection
    // When: the guidance, its block and the chip's tooltip are asked for
    // Then: a complete sync has none; the permission case sends the owner to the permission first
    //       and neither promises that it clears nor says a message fixes it; any other case says
    //       to check the intake thread and to send a message there to mark it
    #[test]
    fn the_guidance_follows_the_wire_flag_and_the_connection_reason() {
        let guidance =
            |connection, sync| first_sync(&binding(connection, DiscordReplyState::Approval, sync));
        assert_eq!(guidance(CONNECTED, false), None);
        for connection in [
            DiscordConnectionState::Retrying {
                reason: DiscordProblem::HistoryPermissionMissing,
                next_attempt_at_ms: None,
            },
            DiscordConnectionState::Unavailable {
                reason: DiscordProblem::HistoryPermissionMissing,
                next_attempt_at_ms: None,
            },
        ] {
            let found = guidance(connection, true);
            assert_eq!(found, Some(SyncGuidance::PermissionFirst));
            let found = found.unwrap();
            let text = all_text(&found.block());
            assert!(text.contains("View Channel and Read Message History"));
            assert!(text.contains("open the intake thread and check it"));
            assert!(
                found
                    .tooltip()
                    .contains("View Channel and Read Message History")
            );
            for shown in [text.as_str(), found.tooltip()] {
                for forbidden in ["clears", "goes away", "send a message", "acknowledg"] {
                    assert!(!shown.contains(forbidden), "{forbidden:?} in {shown:?}");
                }
            }
        }
        for connection in [
            CONNECTED,
            DiscordConnectionState::Connecting,
            DiscordConnectionState::Retrying {
                reason: DiscordProblem::Network,
                next_attempt_at_ms: None,
            },
        ] {
            let found = guidance(connection, true).unwrap();
            assert_eq!(found, SyncGuidance::Uncollected);
            assert!(all_text(&found.block()).contains("send a message there"));
            assert!(!all_text(&found.block()).contains("Read Message History"));
            assert!(found.tooltip().contains("send a message here"));
        }
    }

    // Given: a stopped reply, a stopped delete and a stopped role change of two channels of one
    //        guild, and a channel whose stop state could not be read
    // When: the listing is built
    // Then: role changes are listed once per guild, a stop whose state is unknown is not a stop
    //       that can be lifted, and neither counts as a fine channel
    #[test]
    fn the_listing_lists_a_guilds_role_stop_once_and_never_lifts_an_unknown_one() {
        let stopped = DiscordWriteState::Paused {
            reason: DiscordReplyPause::OutcomeUnknown,
        };
        let mut view = binding(CONNECTED, DiscordReplyState::Approval, false);
        let mut second = view.sources[0].clone();
        second.channel_id = "333".into();
        view.sources[0].roles = stopped.clone();
        second.roles = stopped;
        second.deletes = DiscordWriteState::Unknown;
        view.sources.push(second);
        let listing = Listing::of(&view, Editing::Form);
        assert_eq!(listing.stops.len(), 1);
        assert_eq!(listing.stops[0].scope, DiscordWriteScope::Roles);
        assert_eq!(
            listing.unreadable,
            [(DiscordWriteScope::Deletes, "333".to_owned())]
        );
        assert_eq!((listing.ok, listing.total), (0, 2));
    }
}
