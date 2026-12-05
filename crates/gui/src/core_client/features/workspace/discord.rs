//! What the sidebar and Project settings show of a project's Discord binding (issue #1413).
//!
//! The view is read-only: it reports the connection, the replies and the sync as the core
//! observed them, and says where the owner changes what is wrong. Nothing here sends a command,
//! stores or reads a token, or lifts a stop. The one operation is **Open intake thread**, which
//! only selects an existing thread. The same project view feeds the project row, the intake
//! thread row and the settings card, so the three never disagree.
use egui::{Color32, Ui};
use workbench_protocol::namespaces::settings::{
    DiscordBindingStatus, DiscordBindingView, DiscordConnectionState, DiscordObservationFailure,
    DiscordProblem, DiscordReplyPause, DiscordReplyState, DiscordUnresolvedReason,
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
}

const CONFIG_WHERE: &str = "in the Config file";
const RE_ENABLE: &str = "Then turn the binding off and on again: save enabled = false, then enabled = true, in the Config file. That is your re-enable; nothing else lifts a stop. See docs/discord.md.";

fn thread_advice() -> &'static str {
    "Create a new thread for this project, copy its ID with “Copy thread ID”, and paste it into intake_thread in the Config file."
}

fn unresolved(reason: DiscordUnresolvedReason, intake: &str) -> Block {
    use DiscordUnresolvedReason as R;
    let waiting = |detail: String| {
        Block::new(Tone::Warn, "Waiting for a usable intake thread")
            .line(detail)
            .step(thread_advice())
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

fn problem(problem: DiscordProblem, retrying: bool) -> Block {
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
            Some("Store the bot token in the OS keyring (docs/discord.md §3)."),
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
            Some("Store the bare bot token again (docs/discord.md §3)."),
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
            Some("Replace the bot token in the OS keyring."),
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
            Some("Fix bot_user_id or the token."),
        ),
        P::ChannelMismatch => (
            "Not a text channel of this guild",
            "The channel is not an ordinary text channel of the binding’s guild.",
            Some("Fix guild_id or channel_id in the Config file."),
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

fn pause(reason: DiscordReplyPause, channel: &str) -> Block {
    let (title, line, step): (&str, String, &str) = match reason {
        DiscordReplyPause::Unauthorized => (
            "Replies stopped · bot token rejected (401)",
            format!("Discord does not accept the stored token. Replies for #{channel} are stopped."),
            "Replace the bot token in the OS keyring.",
        ),
        DiscordReplyPause::Forbidden => (
            "Replies stopped · missing permission (403)",
            format!(
                "The bot may not send in #{channel}. Check View Channel, Read Message History and Send Messages on the channel."
            ),
            "Fix the bot’s channel permissions in Discord.",
        ),
        DiscordReplyPause::Identity => (
            "Replies stopped · bot or channel mismatch",
            format!("The token or the channel is not the one the binding names for #{channel}."),
            "Fix bot_user_id, channel_id or the token.",
        ),
        DiscordReplyPause::OutcomeUnknown => (
            "Replies stopped · a reply’s outcome is unknown",
            "A reply may or may not have been posted, or the core could not record it. That message will never be answered again; check Discord and answer it by hand if needed.".to_owned(),
            "Check the channel in Discord.",
        ),
    };
    Block::new(Tone::Err, title)
        .line(line)
        .step(step)
        .step(RE_ENABLE)
}

fn connection(view: &DiscordBindingView) -> Block {
    match &view.connection {
        DiscordConnectionState::Disabled => Block::new(Tone::Muted, "Disabled")
            .line("Nothing is read or sent. The settings are kept."),
        DiscordConnectionState::Unresolved { reason } => unresolved(*reason, &view.intake_thread),
        DiscordConnectionState::Unknown => Block::new(Tone::Muted, "Not checked yet")
            .line("The core has not looked at this connection yet."),
        DiscordConnectionState::Connecting => Block::new(Tone::Running, "Connecting…")
            .line("Checking the bot, the channel, MESSAGE_CONTENT and read permissions."),
        DiscordConnectionState::Connected { .. } => Block::new(Tone::Ok, "Connected")
            .line(format!("#{} · checked every 30 s", view.channel_id)),
        DiscordConnectionState::Retrying { reason, .. } => problem(*reason, true),
        DiscordConnectionState::Unavailable { reason, .. } => problem(*reason, false),
    }
}

fn replies(view: &DiscordBindingView) -> Option<Block> {
    let active = matches!(
        view.connection,
        DiscordConnectionState::Connecting
            | DiscordConnectionState::Connected { .. }
            | DiscordConnectionState::Retrying { .. }
            | DiscordConnectionState::Unavailable { .. }
    );
    match &view.replies {
        DiscordReplyState::Paused { reason } => Some(pause(*reason, &view.channel_id)),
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

fn sync_incomplete() -> Block {
    Block::new(Tone::Warn, "Sync incomplete")
        .line("Some messages may not have been collected (history unreadable, or more than 100 waiting). They are not treated as read.")
        .step("Open the intake thread and send a message; that acknowledges it.")
}

/// The card of a project, or what stands in for it while the core has not answered.
pub(super) fn card(state: Option<&DiscordState>) -> Card {
    let one = |block| Card {
        blocks: vec![block],
        open_intake: None,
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
            .step(format!(
                "Add a [discord.bindings.<name>] block {CONFIG_WHERE} (docs/discord.md §4). A binding whose project_root does not resolve to a registered project’s root is not shown here."
            ))),
        DiscordBindingStatus::Unobserved { reason } => one(Block::new(
            Tone::Warn,
            "The Discord status is not available",
        )
        .line(match reason {
            DiscordObservationFailure::DiscordUnavailable => {
                "This core runs without its Discord connection (its epoch ledger cannot be read)."
            }
            DiscordObservationFailure::SettingsUnreadable => {
                "The user configuration cannot be read, so no binding is judged."
            }
            DiscordObservationFailure::StateUnreadable => {
                "The workspace or the database cannot be read."
            }
        })),
        DiscordBindingStatus::Binding(view) => {
            let mut blocks = vec![connection(view)];
            blocks.extend(replies(view));
            let open_intake = view.sync_incomplete.then(|| view.intake_thread.clone());
            if open_intake.is_some() {
                blocks.push(sync_incomplete());
            }
            Card {
                blocks,
                open_intake,
            }
        }
    }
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
        DiscordBindingStatus::Binding(view) => view,
    };
    let connection = connection(view);
    let (tone, headline) = if let DiscordReplyState::Paused { reason } = &view.replies {
        (Tone::Err, pause(*reason, &view.channel_id).title)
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

/// Draws the card. Returns whether **Open intake thread** was pressed.
pub(super) fn draw_card(ui: &mut Ui, card: &Card) -> bool {
    let mut open = false;
    ui.label(section("DISCORD"));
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
                open = true;
            }
        }
    });
    open
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(
        connection: DiscordConnectionState,
        replies: DiscordReplyState,
        sync: bool,
    ) -> DiscordState {
        DiscordState::Ready {
            revision: 1,
            status: DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
                binding: "main".into(),
                channel_id: "222".into(),
                intake_thread: "thread-intake".into(),
                connection,
                replies,
                sync_incomplete: sync,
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
        let card = card(Some(&state));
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
        assert_eq!(card(Some(&off)).blocks.len(), 1);
    }
}
