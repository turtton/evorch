//! The Discord pane: a dock tab beside Notifications that shows one project's Discord connection as the
//! core observed it (issue #1413, ADR 0049 §6, P5 mock 2/3).
//!
//! It lists each registered parent channel with its connection, how its replies are decided and
//! what is stopped, the stops the owner can lift, and the channels whose sync is incomplete. It is
//! opened from the badge on the project row. Drawing it never connects, changes a setting or
//! marks anything read. A stop is lifted by one press and one confirmation, one stop at a time
//! (`ResumeProjectDiscordWrites`); nothing else lifts it. IDs are shown as the core reports them.
use egui::Ui;
use workbench_protocol::{
    commands::Command,
    ids::{OperationId, ProjectId, ThreadId},
    namespaces::settings::SettingsCommand,
    namespaces::settings::{
        DiscordBindingStatus, DiscordWaitDirection, DiscordWriteScope, ResumeProjectDiscordWrites,
    },
};

use super::discord::{self, Editing, Listing, ReplyMode, SourceRow, Stop, Tone};
use super::discord_form::Kind;
use super::{Dialog, WorkspaceFeature};
use crate::core_client::features::{FeatureContext, Navigation};
use crate::theme::icons;
use crate::theme::text::{muted, section, semibold};
use crate::theme::tokens::{SP_1, SP_2, palette};
use crate::theme::widgets::{ghost_icon_button, surface_frame};

/// What the pane keeps between frames: the project it shows, the stop being confirmed and the
/// answer to the last Resume.
#[derive(Debug, Default)]
pub(super) struct Pane {
    /// The project whose badge opened the pane; the selected project when none did.
    project: Option<String>,
    /// The stop asked about and not yet answered: `(project, channel, scope)`.
    pub(super) confirming: Option<(String, String, DiscordWriteScope)>,
    /// A Resume is on its way: another is not offered until it ends.
    pub(super) sending: bool,
    note: Option<(bool, String)>,
}

impl Pane {
    /// The Resume of `project` ended.
    pub(super) fn settled(&mut self, project: &str, ok: bool, text: String) {
        self.sending = false;
        if self.project.as_deref() == Some(project) || self.project.is_none() {
            self.note = Some((ok, text));
        }
    }

    /// The pane shows another project: what was asked about the previous one is dropped.
    fn show(&mut self, project: &str) {
        if self.project.as_deref() != Some(project) {
            self.project = Some(project.to_owned());
            self.confirming = None;
            self.note = None;
        }
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    pub(super) fn project(&self) -> Option<&str> {
        self.project.as_deref()
    }
}

/// What the person pressed in the pane, applied after it is drawn.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Pressed {
    Resume {
        channel_id: String,
        scope: DiscordWriteScope,
    },
    OpenIntake(String),
    /// Select a conversation (the one posts are handed to, or the intake): nothing is sent.
    OpenThread(String),
    OpenSettings,
    OpenConfig,
}

impl WorkspaceFeature {
    /// The badge on a project row was pressed: the pane shows that project.
    pub(super) fn open_discord_pane(&mut self, project: &str) {
        self.discord_pane.show(project);
    }

    /// Draws the Discord tab. It reads nothing by itself: the status is the one the sidebar holds.
    pub(in crate::core_client) fn render_discord_pane(
        &mut self,
        ui: &mut Ui,
        ctx: &mut FeatureContext<'_>,
    ) {
        let project = self.discord_pane.project.clone().or_else(|| {
            ctx.selection()
                .project
                .as_ref()
                .map(|p| p.as_str().to_owned())
        });
        let Some(project) = project else {
            empty(
                ui,
                "Pick a project",
                "Press the Discord icon on a project to see its connection.",
            );
            return;
        };
        self.discord_pane.show(&project);
        self.want_discord(&project);
        let name = self
            .model
            .project_list(ctx.cache())
            .iter()
            .find(|p| p.id.as_str() == project)
            .map_or_else(|| project.clone(), |p| p.display_name.clone());
        let hand_off = |id: &str| {
            ctx.cache()
                .threads
                .get(id)
                .map_or_else(|| id.to_owned(), |thread| thread.title.clone())
        };
        let pressed = egui::ScrollArea::vertical()
            .id_salt(("discord-pane", &project))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = SP_1;
                let state = self.discord.get(&project);
                draw(
                    ui,
                    &name,
                    state,
                    &mut self.discord_pane,
                    &project,
                    &hand_off,
                )
            })
            .inner;
        match pressed {
            Some(Pressed::Resume { channel_id, scope }) => {
                self.resume_write(&project, &channel_id, scope);
            }
            Some(Pressed::OpenIntake(thread) | Pressed::OpenThread(thread)) => {
                if let (Ok(thread), Ok(project)) =
                    (ThreadId::new(&thread), ProjectId::new(&project))
                {
                    ctx.navigate(Navigation::SelectThread { project, thread });
                }
            }
            Some(Pressed::OpenSettings) => {
                if let Ok(id) = ProjectId::new(&project) {
                    self.absent_access.remove(&project);
                    self.dialog = Some(Dialog::Settings(id));
                }
            }
            Some(Pressed::OpenConfig) => {
                ctx.settings(crate::core_client::features::settings::SettingsIntent::ConfigFile);
            }
            None => {}
        }
        self.flush(ctx);
    }

    /// Sends the one command that lifts one stop. The reply and the operation's end are read like
    /// the form's: the status is read again from the core's change notice, never assumed.
    pub(super) fn resume_write(
        &mut self,
        project: &str,
        channel_id: &str,
        scope: DiscordWriteScope,
    ) {
        let (Ok(id), Ok(operation_id)) = (
            ProjectId::new(project),
            OperationId::new(format!("gui-discord-{}", uuid::Uuid::new_v4())),
        ) else {
            return;
        };
        self.discord_pane.sending = true;
        self.discord_pane.confirming = None;
        self.discord_pane.note = None;
        self.send_discord(
            project,
            Kind::ResumeWrite,
            operation_id.clone(),
            Command::Settings(SettingsCommand::ResumeProjectDiscordWrites(
                ResumeProjectDiscordWrites {
                    operation_id,
                    project: id,
                    channel_id: channel_id.to_owned(),
                    scope,
                },
            )),
        );
    }
}

fn empty(ui: &mut Ui, title: &str, line: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(SP_2 * 3.0);
        ui.label(semibold(title));
        ui.label(muted(line));
    });
}

pub(super) fn draw(
    ui: &mut Ui,
    name: &str,
    state: Option<&discord::DiscordState>,
    pane: &mut Pane,
    project: &str,
    hand_off: &dyn Fn(&str) -> String,
) -> Option<Pressed> {
    let mut pressed = None;
    ui.horizontal(|ui| {
        ui.label(section(name));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ghost_icon_button(ui, icons::GEAR, "Project settings").clicked() {
                pressed = Some(Pressed::OpenSettings);
            }
        });
    });
    if let Some(block) = discord::unbound(state, Editing::Form) {
        block_card(ui, &block);
        return pressed;
    }
    let Some(discord::DiscordState::Ready {
        status: DiscordBindingStatus::Binding(view),
        ..
    }) = state
    else {
        return pressed;
    };
    let listing = Listing::of(view, Editing::Form);
    ui.horizontal_wrapped(|ui| {
        ui.label(muted("Hand off to"));
        match &listing.hand_off {
            Some(thread) => ui.label(icons::with_icon(icons::CHAT_CIRCLE, hand_off(thread))),
            None => ui.label(muted(icons::with_icon(icons::PROHIBIT, "Off"))),
        };
    });
    if let Some((ok, text)) = &pane.note {
        let color = if *ok {
            palette().SUCCESS
        } else {
            palette().ERROR_FG
        };
        ui.label(muted(text).color(color));
    }
    headline(ui, &listing);
    if let Some(action) = activity(ui, &listing) {
        pressed = Some(action);
    }
    for row in &listing.rows {
        source_row(ui, row);
    }
    if listing.stopped() > 0 {
        ui.add_space(SP_1);
        ui.label(section("STOPPED"));
        for stop in &listing.stops {
            if let Some(action) = stop_row(ui, stop, pane, project) {
                pressed = Some(action);
            }
        }
        for (scope, channel) in &listing.unreadable {
            let name = listing.names.get(channel).and_then(Option::as_deref);
            unreadable_row(ui, *scope, &discord::channel_label(name));
        }
    }
    if !listing.syncs.is_empty() {
        ui.add_space(SP_1);
        ui.label(section("SYNC"));
        for sync in &listing.syncs {
            if let Some(action) = sync_row(ui, sync, &listing.intake_thread) {
                pressed = Some(action);
            }
        }
    }
    if listing
        .rows
        .iter()
        .any(|row| matches!(row.tone, Tone::Err | Tone::Warn))
    {
        ui.add_space(SP_1);
        if ui
            .button(icons::with_icon(icons::FILE_TEXT, "Open Config file"))
            .on_hover_text("Open the Config file screen")
            .clicked()
        {
            pressed = Some(Pressed::OpenConfig);
        }
    }
    pressed
}

fn block_card(ui: &mut Ui, block: &discord::Block) {
    surface_frame(palette().SURFACE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = SP_1;
        ui.label(semibold(&block.title).color(block.tone.color()));
        for line in &block.lines {
            ui.label(muted(line));
        }
        for (number, step) in block.steps.iter().enumerate() {
            ui.label(muted(format!("{}. {step}", number + 1)));
        }
    });
}

fn headline(ui: &mut Ui, listing: &Listing) {
    let all = listing.ok == listing.total && listing.stopped() == 0;
    let (icon, tone) = if all {
        (icons::CHECK_CIRCLE, Tone::Ok)
    } else {
        (icons::WARNING, Tone::Warn)
    };
    ui.label(
        semibold(icons::with_icon(
            icon,
            format!("{} / {} channels OK", listing.ok, listing.total),
        ))
        .color(tone.color()),
    );
}

fn tone_icon(tone: Tone) -> &'static str {
    match tone {
        Tone::Ok => icons::CHECK_CIRCLE,
        Tone::Running => icons::ARROWS_CLOCKWISE,
        Tone::Warn => icons::WARNING,
        Tone::Err => icons::STOP,
        Tone::Muted => icons::PROHIBIT,
    }
}

fn scope_icon(scope: DiscordWriteScope) -> &'static str {
    match scope {
        DiscordWriteScope::Replies => icons::ARROW_BEND_UP_LEFT,
        DiscordWriteScope::Deletes => icons::TRASH,
        DiscordWriteScope::Roles => icons::TAG,
    }
}

fn source_row(ui: &mut Ui, row: &SourceRow) {
    ui.horizontal(|ui| {
        ui.label(muted(tone_icon(row.tone)).color(row.tone.color()))
            .on_hover_text(&row.title);
        ui.vertical(|ui| {
            ui.label(icons::with_icon(
                icons::HASH,
                discord::channel_label(row.channel_name.as_deref()).trim_start_matches('#'),
            ));
            ui.label(muted(format!(
                "{} · {}",
                discord::guild_label(row.guild_name.as_deref()),
                row.title
            )));
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            for scope in &row.stopped {
                ui.label(muted(scope_icon(*scope)).color(Tone::Err.color()))
                    .on_hover_text("Stopped");
            }
            if row.sync {
                ui.label(muted(icons::ARROWS_CLOCKWISE).color(Tone::Warn.color()))
                    .on_hover_text("Sync incomplete");
            }
            let (icon, tip) = match row.reply {
                ReplyMode::Automatic => (icons::LIGHTNING, "Replies automatically"),
                ReplyMode::Approval => (icons::QUESTION, "Every reply needs your approval"),
                ReplyMode::Unknown => (icons::WARNING, "The reply setting could not be read"),
            };
            ui.label(muted(icon)).on_hover_text(tip);
        });
    });
    for note in &row.notes {
        ui.label(muted(note));
    }
}

fn stop_row(ui: &mut Ui, stop: &Stop, pane: &mut Pane, project: &str) -> Option<Pressed> {
    let mut pressed = None;
    let key = (project.to_owned(), stop.channel_id.clone(), stop.scope);
    let asking = pane.confirming.as_ref() == Some(&key);
    surface_frame(palette().SURFACE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(muted(scope_icon(stop.scope)).color(Tone::Err.color()));
            ui.vertical(|ui| {
                ui.label(semibold(match stop.scope {
                    DiscordWriteScope::Replies => "Replies",
                    DiscordWriteScope::Deletes => "Deletes",
                    DiscordWriteScope::Roles => "Role changes",
                }));
                ui.label(muted(discord::stop_reason(stop.scope, stop.reason)));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !asking
                    && ui
                        .add_enabled(
                            !pane.sending,
                            egui::Button::new(icons::with_icon(icons::ARROW_COUNTER_CLOCKWISE, "Resume")),
                        )
                        .on_hover_text("Lift this stop. Nothing else does.")
                        .clicked()
                {
                    pane.confirming = Some(key.clone());
                }
                let scope = match stop.scope {
                    DiscordWriteScope::Roles => {
                        format!("guild {}", discord::guild_label(stop.guild_name.as_deref()))
                    }
                    _ => format!(
                        "{} + threads",
                        discord::channel_label(stop.channel_name.as_deref())
                    ),
                };
                ui.label(muted(scope));
            });
        });
        for line in &stop.block.lines {
            ui.label(muted(line));
        }
        for (number, step) in stop.block.steps.iter().enumerate() {
            ui.label(muted(format!("{}. {step}", number + 1)));
        }
        if asking {
            ui.label(muted(match stop.scope {
                DiscordWriteScope::Replies => "Checked Discord? Resume replies here. A reply whose outcome is unknown is never sent again.",
                DiscordWriteScope::Deletes => "Checked Discord? Resume deletes here. A delete whose outcome is unknown is never repeated.",
                DiscordWriteScope::Roles => "Checked the members in Discord? Resume role changes here. A change whose outcome is unknown is never repeated or reverted.",
            }));
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!pane.sending, egui::Button::new("Resume"))
                    .clicked()
                {
                    pressed = Some(Pressed::Resume {
                        channel_id: stop.channel_id.clone(),
                        scope: stop.scope,
                    });
                }
                if ui.button("Cancel").clicked() {
                    pane.confirming = None;
                }
            });
        }
    });
    pressed
}

fn unreadable_row(ui: &mut Ui, scope: DiscordWriteScope, channel: &str) {
    ui.horizontal(|ui| {
        ui.label(muted(icons::WARNING).color(Tone::Warn.color()));
        ui.vertical(|ui| {
            ui.label(semibold(format!(
                "{}: the stop state could not be read",
                match scope {
                    DiscordWriteScope::Replies => "Replies",
                    DiscordWriteScope::Deletes => "Deletes",
                    DiscordWriteScope::Roles => "Role changes",
                }
            )));
            ui.label(muted(format!(
                "{channel}. Nothing is shown as sendable until the core can read it."
            )));
        });
    });
}

fn sync_row(ui: &mut Ui, sync: &discord::SyncRow, intake: &str) -> Option<Pressed> {
    let mut pressed = None;
    surface_frame(palette().SURFACE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(muted(icons::ARROWS_CLOCKWISE).color(Tone::Warn.color()));
            ui.vertical(|ui| {
                ui.label(semibold("Sync incomplete"));
                ui.label(muted(discord::channel_label(sync.channel_name.as_deref())));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("Open intake")
                    .on_hover_text("Select the intake thread; nothing is sent")
                    .clicked()
                {
                    pressed = Some(Pressed::OpenIntake(intake.to_owned()));
                }
            });
        });
        let block = sync.guidance.block();
        for line in &block.lines {
            ui.label(muted(line));
        }
        for (number, step) in block.steps.iter().enumerate() {
            ui.label(muted(format!("{}. {step}", number + 1)));
        }
    });
    pressed
}

/// A small outlined word in `tone`.
fn chip(ui: &mut Ui, text: &str, tone: Tone, hover: &str) {
    egui::Frame::new()
        .stroke(egui::Stroke::new(1.0, tone.color()))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).small().color(tone.color()))
                .on_hover_text(hover);
        });
}

/// What waits and the posts handed on or answered. Drawing it reads nothing and sends nothing;
/// **Open** only selects a conversation, and nothing resumes until the owner writes or resumes
/// there.
fn activity(ui: &mut Ui, listing: &Listing) -> Option<Pressed> {
    let mut pressed = None;
    if !listing.waiting.is_empty() {
        ui.add_space(SP_1);
        let count: u32 = listing.waiting.iter().map(|waiting| waiting.count).sum();
        ui.label(section(format!("WAITING {count}")));
        for waiting in &listing.waiting {
            let (reason, tone, choose_another) = discord::wait_reason(waiting.reason);
            let target = match waiting.direction {
                DiscordWaitDirection::ToConversation => listing.hand_off.clone(),
                DiscordWaitDirection::ToIntake => Some(listing.intake_thread.clone()),
            };
            surface_frame(palette().SURFACE).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(icons::with_icon(icons::CHAT_CIRCLE, &waiting.conversation));
                    ui.label(muted(format!("· {}", waiting.count)));
                    chip(ui, reason, tone, "Why it waits");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if choose_another {
                            if ui
                                .button("Choose another")
                                .on_hover_text("Pick another conversation in Project settings")
                                .clicked()
                            {
                                pressed = Some(Pressed::OpenSettings);
                            }
                        } else if let Some(thread) = target
                            && ui
                                .button("Open")
                                .on_hover_text(
                                    "Opens the conversation. Nothing resumes until you send or resume there.",
                                )
                                .clicked()
                        {
                            pressed = Some(Pressed::OpenThread(thread));
                        }
                    });
                });
            });
        }
        ui.label(muted(
            "Opens the conversation. Nothing resumes until you send or resume there.",
        ));
    }
    ui.add_space(SP_1);
    ui.label(section(format!("POSTS {}", listing.posts.len())));
    if listing.posts.is_empty() {
        empty(
            ui,
            "Nothing here",
            "No posts handed off or being replied to.",
        );
        return pressed;
    }
    for post in &listing.posts {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(discord::post_place(post));
                ui.label(muted(
                    post.author_name.as_deref().unwrap_or("Unknown author"),
                ));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(reply) = post.reply {
                    let (text, tone) = discord::post_reply(reply);
                    chip(ui, text, tone, "The reply on Discord");
                }
                if let Some(outcome) = post.outcome {
                    let (text, tone) = discord::post_outcome(outcome);
                    chip(ui, text, tone, "What the conversation reported");
                }
            });
        });
    }
    pressed
}
