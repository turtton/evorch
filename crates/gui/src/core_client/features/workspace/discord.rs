//! What the sidebar and Project settings show of a project's Discord binding (issue #1413).
//!
//! The card reports the connection, the replies and the sync as the core observed them, and says
//! where the owner changes what is wrong: in the form below it when the form can (`Editing`),
//! otherwise in the Config file. Drawing it sends nothing. It has two buttons: **Open intake
//! thread**, which only selects an existing thread, and **Resume replies**, which the form
//! turns into the two ordinary saves of `Enabled` (the card itself changes nothing). The same
//! project view feeds the project row, the intake thread row and the settings card, so the three
//! never disagree.
use egui::{Color32, Ui};
use workbench_protocol::namespaces::settings::{
    DiscordBindingStatus, DiscordBindingView, DiscordConnectionState, DiscordObservationFailure,
    DiscordProblem, DiscordReplyPause, DiscordReplyState, DiscordSourceView,
    DiscordUnresolvedReason,
};

use crate::panes::sidebar_widgets::DiscordMark;
use crate::theme::text::{muted, section, semibold};
use crate::theme::tokens::{SP_1, SP_2, palette};
use crate::theme::widgets::surface_frame;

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

/// The card of the settings dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Card {
    pub(super) blocks: Vec<Block>,
    /// The intake thread to open, when the sync is incomplete.
    pub(super) open_intake: Option<String>,
    /// The **Resume replies** button, while the replies are stopped and the form can resume
    /// them. `blocked` says why it cannot be pressed now.
    pub(super) resume: Option<ResumeButton>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ResumeButton {
    pub(super) blocked: Option<&'static str>,
}

/// What the form below the card can change, which decides where the card sends the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Editing {
    /// The fields, the token and Enabled.
    Form,
    /// An included file defines the binding: only a same-bot token is changed in the form.
    TokenOnly,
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
const RE_ENABLE_FILE: &str = "Then turn the binding off and on again: save enabled = false, then enabled = true, in the Config file. That is your re-enable; nothing else lifts a stop. See docs/discord.md.";
const RE_ENABLE_FORM: &str =
    "Then press Resume replies; that is your re-enable, and nothing else lifts a stop.";
const RE_ENABLE_INCLUDED: &str = "Then turn the binding off and on again in the file that defines it (the form is read-only for it): enabled = false, then enabled = true. That is your re-enable; nothing else lifts a stop.";

/// The new intake thread, saved while Discord is still closed: the order matters, because a new
/// thread saved after the restart would not carry the warning about the position that was lost.
fn thread_save_advice(edit: Editing) -> &'static str {
    if edit.fields() {
        "Create a new thread for this project, copy its ID with “Copy thread ID”, paste it into Intake thread below and save."
    } else {
        "Create a new thread for this project, copy its ID with “Copy thread ID”, paste it into intake_thread in the Config file and save."
    }
}

fn thread_advice(edit: Editing) -> &'static str {
    if edit.fields() {
        "Create a new thread for this project, copy its ID with “Copy thread ID”, and paste it into Intake thread below."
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
                "Store the bot token below."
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
                "Store the bare bot token again below."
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
                "Replace the bot token below."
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
                "Fix Guild ID or Channel ID below."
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

fn pause(reason: DiscordReplyPause, channel: &str, edit: Editing) -> Block {
    let (title, line, step): (&str, &str, &str) = match reason {
        DiscordReplyPause::Unauthorized => (
            "Replies stopped · bot token rejected (401)",
            "Discord does not accept the stored token.",
            if edit.token() {
                "Replace the bot token below."
            } else {
                "Replace the bot token in the OS keyring."
            },
        ),
        DiscordReplyPause::Forbidden => (
            "Replies stopped · missing permission (403)",
            "The bot may not send in the channel. Check View Channel, Read Message History and Send Messages on it.",
            "Fix the bot’s channel permissions in Discord.",
        ),
        DiscordReplyPause::Identity => (
            "Replies stopped · bot or channel mismatch",
            "The token or the channel is not the one the binding names.",
            if edit.fields() {
                "Fix Channel ID below, or store the token of the bot the binding names."
            } else if edit.token() {
                "Fix channel_id or bot_user_id in the Config file, or store the token of the bot the binding names."
            } else {
                "Fix bot_user_id, channel_id or the token."
            },
        ),
        DiscordReplyPause::OutcomeUnknown => (
            "Replies stopped · a reply’s outcome is unknown",
            "A reply may or may not have been posted, or the core could not record it. That message will never be answered again; check Discord and answer it by hand if needed.",
            "Check the channel in Discord.",
        ),
    };
    Block::new(Tone::Err, title)
        .line(format!(
            "Stopped for channel #{channel}, whatever the connection shows."
        ))
        .line(line)
        .step(step)
        .step(match edit {
            Editing::Form => RE_ENABLE_FORM,
            Editing::TokenOnly => RE_ENABLE_INCLUDED,
            Editing::File => RE_ENABLE_FILE,
        })
}

/// One source of the binding, flattened: the whole binding shows the source that needs attention
/// first (the Discord pane of the next change lists every source).
#[derive(Debug, Clone)]
pub(super) struct FlatView {
    pub(super) intake_thread: String,
    pub(super) channel_id: String,
    pub(super) connection: DiscordConnectionState,
    pub(super) replies: DiscordReplyState,
    pub(super) sync_incomplete: bool,
}

impl FlatView {
    pub(super) fn of(view: &DiscordBindingView) -> Self {
        let source: Option<&DiscordSourceView> = view
            .sources
            .iter()
            .find(|source| {
                !matches!(source.connection, DiscordConnectionState::Connected { .. })
                    || !matches!(
                        source.replies,
                        DiscordReplyState::Approval | DiscordReplyState::Automatic
                    )
                    || source.sync_incomplete
            })
            .or(view.sources.first());
        Self {
            intake_thread: view.intake_thread.clone(),
            channel_id: source.map(|s| s.channel_id.clone()).unwrap_or_default(),
            connection: source.map_or(DiscordConnectionState::Unknown, |s| s.connection.clone()),
            replies: source.map_or(DiscordReplyState::Unknown, |s| s.replies.clone()),
            sync_incomplete: view.sources.iter().any(|s| s.sync_incomplete),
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
        DiscordConnectionState::Connected { .. } => Block::new(Tone::Ok, "Connected")
            .line(format!("#{} · checked every 30 s", view.channel_id)),
        DiscordConnectionState::Retrying { reason, .. } => problem(*reason, true, edit),
        DiscordConnectionState::Unavailable { reason, .. } => problem(*reason, false, edit),
    }
}

fn replies(view: &FlatView, edit: Editing) -> Option<Block> {
    let active = matches!(
        view.connection,
        DiscordConnectionState::Connecting
            | DiscordConnectionState::Connected { .. }
            | DiscordConnectionState::Retrying { .. }
            | DiscordConnectionState::Unavailable { .. }
    );
    match &view.replies {
        DiscordReplyState::Paused { reason } => Some(pause(*reason, &view.channel_id, edit)),
        DiscordReplyState::Unknown => Some(
            Block::new(Tone::Warn, "Replies: the stop state could not be read")
                .line("Nothing is shown as sendable until the core can read it."),
        ),
        DiscordReplyState::Approval if active => Some(
            Block::new(Tone::Muted, "Replies: each needs your approval")
                .line("Automatic replies are off."),
        ),
        DiscordReplyState::Automatic if active => Some(
            Block::new(Tone::Muted, "Replies: automatic")
                .line("At most 3 automatic replies per 10 minutes."),
        ),
        DiscordReplyState::Approval | DiscordReplyState::Automatic => None,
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
    fn block(self) -> Block {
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

/// The card of a project, or what stands in for it while the core has not answered.
pub(super) fn card(
    state: Option<&DiscordState>,
    edit: Editing,
    resume_blocked: Option<&'static str>,
) -> Card {
    let one = |block| Card {
        blocks: vec![block],
        open_intake: None,
        resume: None,
    };
    let status = match state {
        None => return one(Block::new(Tone::Muted, "Reading the Discord status…")),
        Some(DiscordState::Unavailable) => {
            return one(
                Block::new(Tone::Warn, "The Discord status could not be read")
                    .line("Open the settings again to ask once more."),
            );
        }
        Some(DiscordState::Ready { status, .. }) => status,
    };
    match status {
        DiscordBindingStatus::NotConfigured => one(Block::new(Tone::Muted, "Not set up")
            .line("No Discord binding names this project’s root.")
            .step(if edit.fields() {
                "Fill in the settings below, store the bot token, save, then turn Enabled on. A binding in the Config file whose project_root does not resolve to a registered project’s root is not shown here.".to_owned()
            } else {
                format!("Add a [discord.bindings.<name>] block {CONFIG_WHERE} (docs/discord.md §4). A binding whose project_root does not resolve to a registered project’s root is not shown here.")
            })),
        DiscordBindingStatus::Unobserved { reason } => {
            let block = Block::new(Tone::Warn, "The Discord status is not available");
            one(match reason {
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
            })
        }
        DiscordBindingStatus::Closed { .. } => one(
            Block::new(Tone::Warn, "Closed: set this project up again")
                .line("The binding of this project is in the form of the earlier version. Nothing is connected or sent for it.")
                .step(if edit.fields() {
                    "Fill in the settings below, store the bot token if needed, save, then turn Enabled on.".to_owned()
                } else {
                    format!("Replace the binding {CONFIG_WHERE} with the guilds and channels form (docs/discord.md §4).")
                }),
        ),
        DiscordBindingStatus::Binding(view) => {
            let view = &FlatView::of(view);
            let mut blocks = vec![connection(view, edit)];
            blocks.extend(replies(view, edit));
            let resume = (edit == Editing::Form
                && matches!(view.replies, DiscordReplyState::Paused { .. }))
            .then_some(ResumeButton {
                blocked: resume_blocked,
            });
            let guidance = sync_guidance(view);
            let open_intake = guidance.map(|_| view.intake_thread.clone());
            blocks.extend(guidance.map(SyncGuidance::block));
            Card {
                blocks,
                open_intake,
                resume,
            }
        }
    }
}

#[cfg(test)]
pub(super) fn file_card(state: Option<&DiscordState>) -> Card {
    card(state, Editing::File, None)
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
                "Discord: the status is not available. Click to open Project settings.".to_owned(),
            ));
        }
        DiscordBindingStatus::Closed { .. } => {
            return Some((
                Tone::Warn,
                "Discord: closed, set the project up again. Click to open Project settings."
                    .to_owned(),
            ));
        }
        DiscordBindingStatus::Binding(view) => FlatView::of(view),
    };
    let view = &view;
    let connection = connection(view, Editing::File);
    let (tone, headline) = if let DiscordReplyState::Paused { reason } = &view.replies {
        (
            Tone::Err,
            pause(*reason, &view.channel_id, Editing::File).title,
        )
    } else if view.sync_incomplete && connection.tone != Tone::Err {
        let headline = if connection.tone == Tone::Ok {
            "Sync incomplete".to_owned()
        } else {
            format!("{} · sync incomplete", connection.title)
        };
        (Tone::Warn, headline)
    } else {
        (connection.tone, connection.title)
    };
    Some((
        tone,
        format!("Discord: {headline}. Click to open Project settings."),
    ))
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

/// What the owner pressed on the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CardAction {
    None,
    OpenIntake,
    /// **Resume replies** was confirmed.
    Resume,
}

/// Draws the card. Returns what was pressed. With `scroll_to` set the section is brought into
/// view once and the flag is cleared. `confirming` is the Resume confirmation the form keeps.
pub(super) fn draw_card(
    ui: &mut Ui,
    card: &Card,
    scroll_to: &mut bool,
    confirming: &mut bool,
) -> CardAction {
    let mut action = CardAction::None;
    let heading = ui.label(section("DISCORD"));
    if std::mem::take(scroll_to) {
        heading.scroll_to_me(Some(egui::Align::TOP));
    }
    surface_frame(palette().SURFACE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = SP_1;
        for (index, block) in card.blocks.iter().enumerate() {
            if index > 0 {
                ui.add_space(SP_2);
            }
            ui.label(semibold(&block.title).color(block.tone.color()));
            for line in &block.lines {
                ui.label(muted(line));
            }
            for (number, step) in block.steps.iter().enumerate() {
                ui.label(muted(format!("{}. {step}", number + 1)));
            }
        }
        if let Some(thread) = &card.open_intake {
            ui.add_space(SP_1);
            if ui
                .button("Open intake thread")
                .on_hover_text(format!("Select the thread {thread}; nothing is sent"))
                .clicked()
            {
                action = CardAction::OpenIntake;
            }
        }
        if let Some(resume) = card.resume {
            ui.add_space(SP_1);
            if *confirming && resume.blocked.is_none() {
                ui.label(muted(
                    "Resume replies saves Enabled off and then on again, as two ordinary saves. A reply whose outcome is unknown is never sent again.",
                ));
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Resume replies").clicked() {
                        action = CardAction::Resume;
                        *confirming = false;
                    }
                    if ui.button("Cancel").clicked() {
                        *confirming = false;
                    }
                });
            } else {
                *confirming = false;
                let button = ui.add_enabled(
                    resume.blocked.is_none(),
                    egui::Button::new("Resume replies…"),
                );
                if let Some(reason) = resume.blocked {
                    button.on_disabled_hover_text(reason);
                    ui.label(muted(reason));
                } else if button.clicked() {
                    *confirming = true;
                }
            }
        }
    });
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::namespaces::settings::DiscordWriteState;

    fn view(
        connection: DiscordConnectionState,
        replies: DiscordReplyState,
        sync: bool,
    ) -> DiscordState {
        DiscordState::Ready {
            revision: 1,
            status: DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
                binding: "main".into(),
                intake_thread: "thread-intake".into(),
                sources: vec![DiscordSourceView {
                    guild_id: "111".into(),
                    channel_id: "222".into(),
                    connection,
                    replies,
                    deletes: DiscordWriteState::Ready,
                    roles: DiscordWriteState::Ready,
                    sync_incomplete: sync,
                }],
            })),
        }
    }

    #[test]
    fn the_three_facts_stand_side_by_side() {
        let state = view(
            DiscordConnectionState::Connected {
                verified_at_ms: None,
            },
            DiscordReplyState::Paused {
                reason: DiscordReplyPause::Forbidden,
            },
            true,
        );
        let card = card(Some(&state), Editing::File, None);
        let titles: Vec<_> = card.blocks.iter().map(|b| b.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Connected",
                "Replies stopped · missing permission (403)",
                "Sync incomplete"
            ]
        );
        assert_eq!(card.open_intake.as_deref(), Some("thread-intake"));
        let (tone, text) = mark(Some(&state)).unwrap();
        assert_eq!(tone, Tone::Err);
        assert!(text.contains("Replies stopped"), "{text}");
    }

    // Given: a core whose Discord connection is closed because its saved state cannot be used
    // When: the card is built, in the form and in the file view
    // Then: it names the file to remove and the new intake thread the owner has to choose,
    //       and the form view points at the form's own field
    #[test]
    fn a_closed_discord_connection_states_the_way_out() {
        let state = DiscordState::Ready {
            revision: 1,
            status: DiscordBindingStatus::Unobserved {
                reason: DiscordObservationFailure::DiscordUnavailable,
            },
        };
        for (edit, field) in [
            (Editing::Form, "Intake thread below"),
            (Editing::File, "intake_thread"),
        ] {
            let card = card(Some(&state), edit, None);
            let steps = &card.blocks[0].steps;
            // The new intake thread is saved first; only then is the core stopped, the ledger
            // moved aside and the core started: no step may send the owner the other way round.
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
            assert!(
                steps
                    .iter()
                    .enumerate()
                    .filter(|(_, step)| step.contains("discord-epochs.json"))
                    .all(|(at, _)| at == 3),
                "the file is named once, after the new thread is saved: {steps:?}"
            );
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
    }

    // Given: a binding that is turned off while its replies are stopped with an unknown outcome
    // When: the card is built
    // Then: the stop is still shown, and it names the channel it holds for although the
    //       connection row (Disabled) names none
    #[test]
    fn a_stop_names_its_channel_whatever_the_connection_shows() {
        let state = view(
            DiscordConnectionState::Disabled,
            DiscordReplyState::Paused {
                reason: DiscordReplyPause::OutcomeUnknown,
            },
            false,
        );
        let card = card(Some(&state), Editing::File, None);
        let titles: Vec<_> = card.blocks.iter().map(|b| b.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Disabled", "Replies stopped · a reply’s outcome is unknown"]
        );
        let stop = &card.blocks[1];
        assert!(
            stop.lines.iter().any(|line| line.contains("#222")),
            "{stop:?}"
        );
        assert!(
            card.blocks[0]
                .lines
                .iter()
                .all(|line| !line.contains("#222")),
            "the connection row does not carry it"
        );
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

    // Given: bindings whose sync is complete, or incomplete for a lost history permission
    //        (Retrying or Unavailable), or incomplete under any other connection
    // When: the guidance, the card's sync block and the chip's tooltip are asked for
    // Then: a complete sync has none; the permission case sends the owner to the permission
    //       first and neither promises that it clears nor says a message fixes it; any other
    //       case says to check the intake thread and to send a message there to mark it
    #[test]
    fn the_guidance_follows_the_wire_flag_and_the_connection_reason() {
        let lost = |connection| view(connection, DiscordReplyState::Approval, true);
        let binding_of = |state: &DiscordState| match state {
            DiscordState::Ready {
                status: DiscordBindingStatus::Binding(view),
                ..
            } => FlatView::of(view),
            _ => unreachable!(),
        };
        let connected = DiscordConnectionState::Connected {
            verified_at_ms: None,
        };
        let complete = view(connected.clone(), DiscordReplyState::Approval, false);
        assert_eq!(sync_guidance(&binding_of(&complete)), None);
        let shown = card(Some(&complete), Editing::File, None);
        assert!(shown.blocks.iter().all(|b| b.title != "Sync incomplete"));
        assert_eq!(shown.open_intake, None);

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
            let state = lost(connection);
            let guidance = sync_guidance(&binding_of(&state));
            assert_eq!(guidance, Some(SyncGuidance::PermissionFirst));
            let card = card(Some(&state), Editing::File, None);
            assert_eq!(card.open_intake.as_deref(), Some("thread-intake"));
            let text = all_text(
                card.blocks
                    .iter()
                    .find(|b| b.title == "Sync incomplete")
                    .unwrap(),
            );
            assert!(text.contains("View Channel and Read Message History"));
            assert!(text.contains("open the intake thread and check it"));
            let tooltip = guidance.unwrap().tooltip();
            assert!(tooltip.contains("View Channel and Read Message History"));
            for shown in [text.as_str(), tooltip] {
                for forbidden in ["clears", "goes away", "send a message", "acknowledg"] {
                    assert!(!shown.contains(forbidden), "{forbidden:?} in {shown:?}");
                }
            }
        }

        for connection in [
            connected,
            DiscordConnectionState::Connecting,
            DiscordConnectionState::Retrying {
                reason: DiscordProblem::Network,
                next_attempt_at_ms: None,
            },
        ] {
            let state = lost(connection);
            let guidance = sync_guidance(&binding_of(&state));
            assert_eq!(guidance, Some(SyncGuidance::Uncollected));
            let card = card(Some(&state), Editing::File, None);
            let text = all_text(
                card.blocks
                    .iter()
                    .find(|b| b.title == "Sync incomplete")
                    .unwrap(),
            );
            assert!(text.contains("send a message there"));
            assert!(!text.contains("Read Message History"));
            assert!(guidance.unwrap().tooltip().contains("send a message here"));
        }
    }

    // Given: a lost history permission together with a stopped reply
    // When: the card is built
    // Then: the stop names its channel and the permission case does not turn into a stop on
    //       its own (without a stored stop there is no stopped block)
    #[test]
    fn a_stop_still_names_its_channel_and_a_history_problem_alone_is_no_stop() {
        let lost = DiscordConnectionState::Unavailable {
            reason: DiscordProblem::HistoryPermissionMissing,
            next_attempt_at_ms: None,
        };
        let stopped = view(
            lost.clone(),
            DiscordReplyState::Paused {
                reason: DiscordReplyPause::Forbidden,
            },
            true,
        );
        let blocks = card(Some(&stopped), Editing::File, None).blocks;
        assert!(
            blocks
                .iter()
                .any(|b| all_text(b).contains("#222") && b.title.contains("stopped"))
        );
        let alone = view(lost, DiscordReplyState::Approval, true);
        let blocks = card(Some(&alone), Editing::File, None).blocks;
        assert!(
            blocks
                .iter()
                .all(|b| !b.title.to_lowercase().contains("stopped"))
        );
    }

    #[test]
    fn a_healthy_binding_is_muted_and_a_disabled_one_shows_no_reply_state() {
        let ok = view(
            DiscordConnectionState::Connected {
                verified_at_ms: None,
            },
            DiscordReplyState::Approval,
            false,
        );
        assert_eq!(mark(Some(&ok)).unwrap().0, Tone::Ok);
        let off = view(
            DiscordConnectionState::Disabled,
            DiscordReplyState::Approval,
            false,
        );
        assert_eq!(card(Some(&off), Editing::File, None).blocks.len(), 1);
    }
}
