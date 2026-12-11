//! The Discord form of Project settings: set up one binding (its intake thread, the conversation
//! it hands work to, and every guild with its parent channels), store its bot token and turn it on
//! and off (issue #1413, ADR 0049 §1).
//!
//! What the form holds is client state and nothing more: a draft of the fields, a write-only
//! token field and the operations it sent. Every command quotes the revision the form was read
//! at and is answered as an operation (settings or auth), so the form shows only what the core
//! read back. The core names the binding, the keyring account and the bot's user ID and decides
//! who may write; none of them is an input here.
//!
//! * **The token** is typed into a password field, moved into the command when it is sent and
//!   gone from the field then. It is cleared as well when the dialog closes or switches project,
//!   on a disconnect and on a new connection, and never shown again. A command that carried it
//!   is never sent a second time: after a lost reply the operation is looked up by its id.
//! * **Fields and Enabled are separate saves.** Saving fields never turns the binding on, and
//!   Enabled is not offered while the form holds unsaved changes.
//! * **A stopped write is lifted in the Discord pane**, one stop at a time; the form only reports
//!   how that ended.
//! * An included file that defines the binding makes the fields read-only; only a token of the
//!   same bot is stored (the core checks that).
use std::collections::{BTreeMap, BTreeSet};

use egui::Ui;
use workbench_protocol::{
    commands::{Command, CommandReply, CommandResult},
    ids::{OperationId, ProjectId},
    namespaces::{
        auth::{
            AuthCommand, AuthOperationView, AuthResult, DiscordTokenState,
            ProjectDiscordCredential, RefreshProjectDiscordCredential, RemoveProjectDiscordToken,
            SecretValue, StoreProjectDiscordToken,
        },
        settings::{
            DiscordBindingSettings, DiscordChannelSettings, DiscordClosedReason, DiscordDefinition,
            DiscordGuildSettings, ProjectDiscordSettingsView, SaveProjectDiscordSettings,
            SetProjectDiscordEnabled, SettingsCommand, SettingsOperationView, SettingsResult,
            SettingsRevision,
        },
    },
    operation::OperationState,
};

use super::{
    Inflight, Outgoing, Requests, WorkspaceFeature,
    discord::Tone,
    discord_fields::{self, Rows},
};
use crate::theme::icons;
use crate::theme::text::{muted, section, semibold};
use crate::theme::tokens::{SP_1, palette};
use crate::theme::widgets::{primary_button, reason_label, surface_frame};

/// What the person pressed, applied once the frame is drawn.
pub(super) enum Action {
    Save,
    Enable(bool),
    /// The typed token, moved out of the field, with the account and the other users of it that
    /// the person was shown (and confirmed).
    Store(SecretValue, String, Vec<String>),
    Remove,
    Refresh,
}

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Save => "Save",
            Self::Enable(true) => "Enable(true)",
            Self::Enable(false) => "Enable(false)",
            Self::Store(..) => "Store(..)",
            Self::Remove => "Remove",
            Self::Refresh => "Refresh",
        })
    }
}

/// What an operation of the form was for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Save,
    Enable(bool),
    /// One stop lifted from the Discord pane.
    ResumeWrite,
    Store,
    Remove,
    Refresh,
}

impl Kind {
    fn failure(self) -> &'static str {
        match self {
            Self::Save => "Not saved",
            Self::Enable(_) => "Enabled was not changed",
            Self::ResumeWrite => "The stop was not lifted",
            Self::Store => "The token was not stored",
            Self::Remove => "The token was not removed",
            Self::Refresh => "The token was not checked",
        }
    }

    fn success(self) -> &'static str {
        match self {
            Self::Save => "Saved. The core connects on its next check if Enabled is on.",
            Self::Enable(true) => "Enabled is on.",
            Self::Enable(false) => "Enabled is off.",
            Self::ResumeWrite => "The stop is lifted.",
            Self::Store => "The token is stored. It is not shown again.",
            Self::Remove => "The token was removed.",
            Self::Refresh => "",
        }
    }

    fn settings(self) -> bool {
        matches!(self, Self::Save | Self::Enable(_) | Self::ResumeWrite)
    }
}

#[derive(Debug, Clone)]
struct SentOp {
    project: String,
    kind: Kind,
}

/// How an operation ended.
#[derive(Debug, Clone)]
struct Ended {
    state: OperationState,
    message: Option<String>,
    /// The core could not say how it ended.
    unknown: bool,
}

impl Ended {
    fn of_settings(view: &SettingsOperationView) -> Self {
        Self {
            state: view.operation.state,
            message: view.message.clone(),
            unknown: false,
        }
    }

    fn of_auth(view: &AuthOperationView) -> Self {
        Self {
            state: view.operation.state,
            message: view.message.clone(),
            unknown: false,
        }
    }

    fn lost() -> Self {
        Self {
            state: OperationState::Pending,
            message: Some(
                "the result is not known (the core may have restarted); the form shows what is saved now"
                    .into(),
            ),
            unknown: true,
        }
    }

    fn ok(&self) -> bool {
        matches!(self.state, OperationState::Ready)
    }

    fn stale(&self) -> bool {
        matches!(
            self.state,
            OperationState::Failed {
                code: workbench_protocol::errors::ErrorCode::StaleRevision
            }
        )
    }
}

/// One parent channel of a guild as the form holds it. A new channel starts with both kinds of
/// automatic reply on and discovery off (ADR 0049 §1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChannelFields {
    pub(super) channel: String,
    pub(super) consent: bool,
    pub(super) auto: bool,
    pub(super) discover: bool,
    pub(super) thread_auto: bool,
}

impl Default for ChannelFields {
    fn default() -> Self {
        Self {
            channel: String::new(),
            consent: false,
            auto: true,
            discover: false,
            thread_auto: true,
        }
    }
}

impl ChannelFields {
    /// The place this row stands for changed: the confirmation of the text and the permission to
    /// discover public threads were given for the old one, so they are taken back. What the owner
    /// turned off stays off; the replies' own switches are not about a place and are kept.
    pub(super) fn retarget(&mut self) {
        self.consent = false;
        self.discover = false;
    }

    fn of(channel: &DiscordChannelSettings) -> Self {
        Self {
            channel: channel.channel_id.clone(),
            consent: channel.content_disclosure_confirmed,
            auto: channel.auto_reply,
            discover: channel.discover_public_threads,
            thread_auto: channel.thread_auto_reply,
        }
    }

    fn settings(&self) -> DiscordChannelSettings {
        DiscordChannelSettings {
            channel_id: self.channel.trim().to_owned(),
            content_disclosure_confirmed: self.consent,
            auto_reply: self.auto,
            discover_public_threads: self.discover,
            thread_auto_reply: self.thread_auto,
        }
    }
}

/// One guild of the form: its quarantine role (empty: none) and its parent channels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GuildFields {
    pub(super) guild: String,
    pub(super) role: String,
    pub(super) channels: Vec<ChannelFields>,
}

impl Default for GuildFields {
    fn default() -> Self {
        Self {
            guild: String::new(),
            role: String::new(),
            channels: vec![ChannelFields::default()],
        }
    }
}

impl GuildFields {
    fn of(guild: &DiscordGuildSettings) -> Self {
        Self {
            guild: guild.guild_id.clone(),
            role: guild.quarantine_role_id.clone().unwrap_or_default(),
            channels: guild.channels.iter().map(ChannelFields::of).collect(),
        }
    }

    fn settings(&self) -> DiscordGuildSettings {
        let role = self.role.trim();
        DiscordGuildSettings {
            guild_id: self.guild.trim().to_owned(),
            quarantine_role_id: (!role.is_empty()).then(|| role.to_owned()),
            channels: self.channels.iter().map(ChannelFields::settings).collect(),
        }
    }
}

/// The fields of the form: the intake thread, the conversation work is handed off to (none: off),
/// and every guild with its parent channels, as the binding holds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Fields {
    pub(super) intake: String,
    pub(super) hand_off: Option<String>,
    pub(super) guilds: Vec<GuildFields>,
}

impl Default for Fields {
    fn default() -> Self {
        Self {
            intake: String::new(),
            hand_off: None,
            guilds: vec![GuildFields::default()],
        }
    }
}

impl Fields {
    fn of(binding: &DiscordBindingSettings) -> Self {
        Self {
            intake: binding.intake_thread.clone(),
            hand_off: binding.lead_thread.clone(),
            guilds: binding.guilds.iter().map(GuildFields::of).collect(),
        }
    }

    pub(super) fn saved(view: &ProjectDiscordSettingsView) -> Self {
        view.binding.as_ref().map(Self::of).unwrap_or_default()
    }

    fn command(
        &self,
        project: &ProjectId,
        operation_id: OperationId,
        revision: SettingsRevision,
    ) -> SaveProjectDiscordSettings {
        SaveProjectDiscordSettings {
            operation_id,
            project: project.clone(),
            expected_revision: revision,
            intake_thread: self.intake.trim().to_owned(),
            lead_thread: self.hand_off.clone(),
            guilds: self.guilds.iter().map(GuildFields::settings).collect(),
        }
    }

    /// Whether an ID the form needs is still empty.
    fn missing(&self) -> bool {
        self.intake.trim().is_empty()
            || self.guilds.iter().any(|guild| {
                guild.guild.trim().is_empty()
                    || guild
                        .channels
                        .iter()
                        .any(|channel| channel.channel.trim().is_empty())
            })
    }

    /// A guild or a channel that appears twice, which the core would refuse.
    fn repeated(&self) -> bool {
        let mut guilds = std::collections::BTreeSet::new();
        let mut channels = std::collections::BTreeSet::new();
        self.guilds.iter().any(|guild| {
            !guilds.insert(guild.guild.trim())
                || guild
                    .channels
                    .iter()
                    .any(|channel| !channels.insert(channel.channel.trim()))
        })
    }
}

/// Unsaved fields, and the revision of the configuration they were typed against.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Draft {
    fields: Fields,
    base: SettingsRevision,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) enum SettingsLoad {
    #[default]
    Loading,
    Ready(Box<ProjectDiscordSettingsView>),
    Unavailable,
}

/// A conversation of the project the form may offer: its ID and the title the sidebar shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ThreadChoice {
    pub(super) id: String,
    pub(super) title: String,
    /// A conversation the owner started: not a lane, not a branch. Only these can be handed work.
    pub(super) conversation: bool,
    /// A conversation the core judged able to take a hand-off (it said so when the form opened):
    /// the only ones the hand-off picker offers.
    pub(super) handable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Note {
    ok: bool,
    text: String,
}

/// What the dialog of one project keeps between frames.
#[derive(Default)]
pub(super) struct Editor {
    /// The project whose dialog is open; the draft and the token field belong to it.
    project: Option<String>,
    /// Bumped when the dialog opens for another project and on a new connection: an answer
    /// asked before is dropped.
    generation: u64,
    settings: SettingsLoad,
    settings_wanted: bool,
    settings_asked: bool,
    credential: Option<DiscordTokenState>,
    credential_wanted: bool,
    credential_asked: bool,
    refresh_wanted: bool,
    /// What the core was connected to when the open settings were asked: `None` while the status
    /// of the project was not known. The role names of a guild asked while it was not connected
    /// may be older than its connection.
    asked_connected: Option<Vec<String>>,
    /// Guilds seen not connected since their names were read: their role names may be stale.
    lapsed: BTreeSet<String>,
    /// Guilds connected again whose names are not read after that yet: the form types the role's
    /// ID for them until the read is answered.
    awaiting: BTreeSet<String>,
    /// The part of `awaiting` the read on its way (if any) was asked after.
    awaiting_asked: BTreeSet<String>,
    draft: Option<Draft>,
    setting_up: bool,
    /// A save ended well and the project is not read back yet: the form waits for it.
    after_save: bool,
    token: String,
    confirm_remove: bool,
    /// Storing replaces a token that other bindings or providers use too: asked, not answered yet.
    /// Holds the account and the users the question named; that is what the command quotes.
    confirm_store_shared: Option<(String, Vec<String>)>,
    /// The save changes or ends the conversation work is handed off to: asked, not answered yet.
    confirm_hand_off: bool,
    /// The text typed in the search box of the hand-off picker.
    hand_off_search: String,
    /// The project's conversations the pickers offer, set each frame from the sidebar's view.
    threads: Vec<ThreadChoice>,
    /// Operations sent and not yet ended, by operation id.
    ops: BTreeMap<String, SentOp>,
    /// Ends that arrived before the reply that names them.
    ended: BTreeMap<String, (Kind, Ended)>,
    note: Option<Note>,
    /// Projects whose token field kept its own undo history in the text field's state: it is
    /// dropped on the next drawn frame, so that an undo cannot bring a typed token back.
    scrub: Vec<String>,
}

impl Editor {
    /// What still has to be dropped from the text field's state, and this dialog's own project.
    fn forgotten(&mut self) -> Vec<String> {
        let mut projects = std::mem::take(&mut self.scrub);
        projects.extend(self.project.clone());
        projects
    }

    /// The projects whose token field state is to be dropped now.
    pub(super) fn take_scrub(&mut self) -> Vec<String> {
        std::mem::take(&mut self.scrub)
    }

    /// The dialog opened (for `project`) or closed (`None`): everything typed is dropped.
    pub(super) fn switch(&mut self, project: Option<String>) {
        let opened = project.is_some();
        *self = Self {
            project,
            generation: self.generation + 1,
            scrub: self.forgotten(),
            ops: std::mem::take(&mut self.ops),
            ended: std::mem::take(&mut self.ended),
            settings_wanted: opened,
            credential_wanted: opened,
            refresh_wanted: opened,
            ..Self::default()
        };
    }

    /// A new connection: nothing of the old core is kept, and an operation of it is learned
    /// about from what the core says now.
    pub(super) fn reset(&mut self) {
        let scrub = self.forgotten();
        let project = self.project.take();
        let generation = self.generation;
        *self = Self::default();
        self.scrub = scrub;
        self.generation = generation + 1;
        self.switch(project);
    }

    /// The connection went: the token field is emptied now, whatever the dialog shows.
    pub(super) fn disconnected(&mut self) {
        self.token.clear();
        self.scrub = self.forgotten();
        self.confirm_remove = false;
        self.confirm_store_shared = None;
        self.confirm_hand_off = false;
    }

    fn busy_for(&self, project: &str) -> bool {
        self.ops.values().any(|op| op.project == project)
            || (self.after_save && self.project.as_deref() == Some(project))
    }

    /// The conversations the pickers offer, from the sidebar's view of the open project.
    pub(super) fn set_threads(&mut self, threads: Vec<ThreadChoice>) {
        if self.threads != threads {
            self.threads = threads;
        }
    }

    fn view(&self) -> Option<&ProjectDiscordSettingsView> {
        match &self.settings {
            SettingsLoad::Ready(view) => Some(view.as_ref()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn token_text(&self) -> &str {
        &self.token
    }
}

fn operation_id() -> Option<OperationId> {
    OperationId::new(format!("gui-discord-{}", uuid::Uuid::new_v4())).ok()
}

/// The operation a command's reply names, with how far it is.
fn replied(reply: &CommandReply) -> Option<(String, Ended)> {
    match reply.result.as_deref()? {
        CommandResult::Settings(SettingsResult::Operation(view)) => Some((
            view.operation.operation_id.as_str().to_owned(),
            Ended::of_settings(view),
        )),
        CommandResult::Auth(AuthResult::Operation(view)) => Some((
            view.operation.operation_id.as_str().to_owned(),
            Ended::of_auth(view),
        )),
        _ => None,
    }
}

impl WorkspaceFeature {
    /// Whether a change of the project's Discord form is on its way.
    #[cfg(test)]
    pub(super) fn discord_busy(&self, project: &str) -> bool {
        self.discord_form.busy_for(project)
    }

    /// Reads what the open form needs and sends nothing else. Called each frame: it sends
    /// nothing while an answer is awaited or already here.
    pub(super) fn ensure_discord_form(&mut self, cache: &crate::core_client::cache::Cache) {
        let open = match &self.dialog {
            Some(super::Dialog::Settings(project)) => Some(project.as_str().to_owned()),
            _ => None,
        };
        if open != self.discord_form.project {
            self.discord_form.switch(open.clone());
        }
        let Some(project) = open else {
            return;
        };
        let handable = self
            .discord_form
            .view()
            .map(|view| view.hand_off_candidates.clone())
            .unwrap_or_default();
        let choices = self.thread_choices(cache, &project, &handable);
        self.discord_form.set_threads(choices);
        self.follow_discord_connection(&project);
        let Ok(id) = ProjectId::new(&project) else {
            return;
        };
        let generation = self.discord_form.generation;
        if self.discord_form.settings_wanted && !self.discord_form.settings_asked {
            self.discord_form.settings_wanted = false;
            self.discord_form.settings_asked = true;
            self.discord_form.asked_connected = self.connected_known(&project);
            self.discord_form.awaiting_asked = self.discord_form.awaiting.clone();
            let tag = self.tag(Inflight::DiscordSettings(project.clone(), generation));
            self.outbox.push(Outgoing::Query(
                tag,
                workbench_protocol::queries::Query::Settings(
                    workbench_protocol::namespaces::settings::SettingsQuery::GetProjectDiscordSettings {
                        project: id.clone(),
                    },
                ),
            ));
        }
        if self.discord_form.credential_wanted && !self.discord_form.credential_asked {
            self.discord_form.credential_wanted = false;
            self.discord_form.credential_asked = true;
            let tag = self.tag(Inflight::DiscordCredential(project.clone(), generation));
            self.outbox.push(Outgoing::Query(
                tag,
                workbench_protocol::queries::Query::Auth(
                    workbench_protocol::namespaces::auth::AuthQuery::GetProjectDiscordCredential {
                        project: id,
                    },
                ),
            ));
        }
        // The person opened the settings of a project that has a binding: the core reads
        // that binding's keyring entry anyway, so it is asked once what the keyring says.
        if self.discord_form.refresh_wanted
            && let Some(view) = self.discord_form.view()
        {
            let bound = view.definition != DiscordDefinition::None;
            self.discord_form.refresh_wanted = false;
            if bound && !self.discord_form.busy_for(&project) {
                self.send_discord_refresh(&project);
            }
        }
    }

    /// The guilds the core is connected to, when the status of the project is known.
    fn connected_known(&self, project: &str) -> Option<Vec<String>> {
        let state = self.discord.get(project)?;
        matches!(
            state,
            super::discord::DiscordState::Ready {
                status: workbench_protocol::namespaces::settings::DiscordBindingStatus::Binding(_),
                ..
            }
        )
        .then(|| super::discord::connected_guilds(Some(state)))
    }

    /// A guild that was seen not connected and is connected again has role names that may be older
    /// than its connection: the settings are read once more, read-only, and the form types the
    /// role's ID for that guild until the answer comes. What the person typed stays.
    fn follow_discord_connection(&mut self, project: &str) {
        let Some(connected) = self.connected_known(project) else {
            return;
        };
        let Some(view) = self.discord_form.view() else {
            return;
        };
        let mut known: BTreeSet<String> = view
            .guild_hints
            .iter()
            .map(|hint| hint.guild_id.clone())
            .collect();
        if let Some(binding) = &view.binding {
            known.extend(binding.guilds.iter().map(|guild| guild.guild_id.clone()));
        }
        let form = &mut self.discord_form;
        for guild in known {
            if connected.contains(&guild) {
                if form.lapsed.remove(&guild) {
                    form.awaiting.insert(guild);
                    form.settings_wanted = true;
                }
            } else {
                form.awaiting.remove(&guild);
                form.lapsed.insert(guild);
            }
        }
    }

    fn send_discord_refresh(&mut self, project: &str) {
        let (Ok(id), Some(operation_id)) = (ProjectId::new(project), operation_id()) else {
            return;
        };
        self.send_discord(
            project,
            Kind::Refresh,
            operation_id.clone(),
            Command::Auth(AuthCommand::RefreshProjectDiscordCredential(
                RefreshProjectDiscordCredential {
                    operation_id,
                    project: id,
                },
            )),
        );
    }

    pub(super) fn send_discord(
        &mut self,
        project: &str,
        kind: Kind,
        id: OperationId,
        command: Command,
    ) {
        let key = id.as_str().to_owned();
        self.discord_form.ops.insert(
            key.clone(),
            SentOp {
                project: project.to_owned(),
                kind,
            },
        );
        let tag = self.tag(Inflight::DiscordCommand { kind, id: key });
        self.outbox.push(Outgoing::Command(tag, command));
    }

    /// Applies what the form asked for.
    pub(super) fn discord_action(&mut self, action: Action) {
        let Some(project) = self.discord_form.project.clone() else {
            return;
        };
        let Ok(id) = ProjectId::new(&project) else {
            return;
        };
        if self.discord_form.busy_for(&project) && !matches!(action, Action::Refresh) {
            return;
        }
        let Some(view) = self.discord_form.view().cloned() else {
            return;
        };
        let Some(operation_id) = operation_id() else {
            return;
        };
        self.discord_form.note = None;
        match action {
            Action::Save => {
                let Some(draft) = self.discord_form.draft.clone() else {
                    return;
                };
                let command = draft
                    .fields
                    .command(&id, operation_id.clone(), draft.base.clone());
                self.send_discord(
                    &project,
                    Kind::Save,
                    operation_id,
                    Command::Settings(SettingsCommand::SaveProjectDiscordSettings(command)),
                );
            }
            Action::Enable(enabled) => self.send_enabled(
                &project,
                Kind::Enable(enabled),
                enabled,
                view.revision.clone(),
            ),
            Action::Store(value, account, shared_with) => {
                self.discord_form.confirm_store_shared = None;
                self.send_discord(
                    &project,
                    Kind::Store,
                    operation_id.clone(),
                    Command::Auth(AuthCommand::StoreProjectDiscordToken(
                        StoreProjectDiscordToken {
                            operation_id,
                            project: id,
                            value,
                            account,
                            shared_with,
                        },
                    )),
                );
            }
            Action::Remove => {
                self.discord_form.confirm_remove = false;
                self.send_discord(
                    &project,
                    Kind::Remove,
                    operation_id.clone(),
                    Command::Auth(AuthCommand::RemoveProjectDiscordToken(
                        RemoveProjectDiscordToken {
                            operation_id,
                            project: id,
                            account: view.account.clone(),
                            shared_with: view.shared_with.clone(),
                        },
                    )),
                );
            }
            Action::Refresh => self.send_discord_refresh(&project),
        }
    }

    fn send_enabled(
        &mut self,
        project: &str,
        kind: Kind,
        enabled: bool,
        revision: SettingsRevision,
    ) {
        let (Ok(id), Some(operation_id)) = (ProjectId::new(project), operation_id()) else {
            return;
        };
        self.send_discord(
            project,
            kind,
            operation_id.clone(),
            Command::Settings(SettingsCommand::SetProjectDiscordEnabled(
                SetProjectDiscordEnabled {
                    operation_id,
                    project: id,
                    expected_revision: revision,
                    enabled,
                },
            )),
        );
    }

    /// The reply to a command of the form.
    pub(super) fn discord_command_replied(&mut self, kind: Kind, id: &str, reply: &CommandReply) {
        let Some((named, ended)) = replied(reply) else {
            self.discord_command_gone(
                kind,
                id,
                "the core answered something unexpected".to_owned(),
            );
            return;
        };
        if named != id {
            self.discord_command_gone(kind, id, "the core answered another operation".to_owned());
            return;
        }
        if let Some((_, early)) = self.discord_form.ended.remove(id) {
            self.discord_settle(id, early);
        } else if !matches!(ended.state, OperationState::Pending) {
            self.discord_settle(id, ended);
        }
    }

    /// A command that never left, or was refused: nothing was applied.
    pub(super) fn discord_command_gone(&mut self, kind: Kind, id: &str, message: String) {
        let ended = Ended {
            state: OperationState::Failed {
                code: workbench_protocol::errors::ErrorCode::InvalidRequest,
            },
            message: Some(message),
            unknown: false,
        };
        let _ = kind;
        self.discord_settle(id, ended);
    }

    /// The reply was lost: the command is not sent again, and its operation is looked up.
    pub(super) fn discord_command_unknown(&mut self, kind: Kind, id: &str) {
        let Ok(operation_id) = OperationId::new(id) else {
            self.discord_settle(id, Ended::lost());
            return;
        };
        let query = if kind.settings() {
            workbench_protocol::queries::Query::Settings(
                workbench_protocol::namespaces::settings::SettingsQuery::GetSettingsOperation {
                    operation_id,
                },
            )
        } else {
            workbench_protocol::queries::Query::Auth(
                workbench_protocol::namespaces::auth::AuthQuery::GetAuthOperation { operation_id },
            )
        };
        let tag = self.tag(Inflight::DiscordLookup { id: id.to_owned() });
        self.outbox.push(Outgoing::Query(tag, query));
    }

    /// What the lookup of a lost operation said.
    pub(super) fn discord_lookup_answered(&mut self, id: &str, reply: super::FeatureReply) {
        use workbench_protocol::{
            namespaces::{auth::AuthReply, settings::SettingsReply},
            queries::QueryReply,
        };
        let ended = match reply {
            super::FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Operation(
                view,
            )))) if view.operation.operation_id.as_str() == id => Ended::of_settings(&view),
            super::FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::Operation(view))))
                if view.operation.operation_id.as_str() == id =>
            {
                Ended::of_auth(&view)
            }
            _ => Ended::lost(),
        };
        let ended = if matches!(ended.state, OperationState::Pending) {
            Ended::lost()
        } else {
            ended
        };
        self.discord_settle(id, ended);
    }

    /// A settings operation ended.
    pub(in crate::core_client) fn discord_settings_ended(&mut self, view: &SettingsOperationView) {
        self.discord_ended(
            view.operation.operation_id.as_str(),
            Ended::of_settings(view),
        );
    }

    /// An auth operation ended.
    pub(in crate::core_client) fn discord_auth_ended(&mut self, view: &AuthOperationView) {
        self.discord_ended(view.operation.operation_id.as_str(), Ended::of_auth(view));
    }

    fn discord_ended(&mut self, id: &str, ended: Ended) {
        if !self.discord_form.ops.contains_key(id) {
            // Its reply has not arrived (or it is not an operation of the form).
            if self.discord_form.ended.len() < 16
                && id.starts_with("gui-discord-")
                && let Some(kind) = self.pending_kind(id)
            {
                self.discord_form.ended.insert(id.to_owned(), (kind, ended));
            }
            return;
        }
        self.discord_settle(id, ended);
    }

    fn pending_kind(&self, id: &str) -> Option<Kind> {
        self.inflight.values().find_map(|what| match what {
            Inflight::DiscordCommand { kind, id: sent, .. } if sent == id => Some(*kind),
            _ => None,
        })
    }

    fn discord_settle(&mut self, id: &str, ended: Ended) {
        let Some(op) = self.discord_form.ops.remove(id) else {
            return;
        };
        let kind = op.kind;
        let shown = kind != Kind::ResumeWrite
            && self.discord_form.project.as_deref() == Some(op.project.as_str());
        let ok = ended.ok();
        let text = if ok {
            kind.success().to_owned()
        } else if ended.stale() {
            "The Discord settings changed elsewhere; nothing was saved. The form shows what is saved now."
                .to_owned()
        } else {
            let message = ended
                .message
                .clone()
                .unwrap_or_else(|| "the core refused it".into());
            format!("{}: {message}.", kind.failure())
        };
        if shown {
            let form = &mut self.discord_form;
            match kind {
                Kind::Save if ok => form.after_save = true,
                Kind::Save if ended.stale() || ended.unknown => form.draft = None,
                Kind::Store | Kind::Remove | Kind::Refresh => {
                    form.credential_wanted = true;
                    form.settings_wanted = true;
                }
                _ => {}
            }
            if !text.is_empty() {
                form.note = Some(Note {
                    ok,
                    text: text.clone(),
                });
            }
            if kind.settings() {
                form.settings_wanted = true;
            }
            if matches!(kind, Kind::Store | Kind::Remove | Kind::Refresh) || ended.unknown {
                form.credential_wanted = true;
            }
        }
        if kind == Kind::ResumeWrite {
            self.discord_pane.settled(&op.project, ok, text);
        }
    }

    /// The answer to the read of the open form's settings.
    pub(super) fn discord_settings_answered(
        &mut self,
        project: &str,
        generation: u64,
        view: Option<ProjectDiscordSettingsView>,
    ) {
        let form = &mut self.discord_form;
        if generation != form.generation || form.project.as_deref() != Some(project) {
            return;
        }
        form.settings_asked = false;
        let saved_now = std::mem::take(&mut form.after_save);
        let asked = std::mem::take(&mut form.awaiting_asked);
        form.awaiting.retain(|guild| !asked.contains(guild));
        let Some(view) = view else {
            form.settings = SettingsLoad::Unavailable;
            return;
        };
        if saved_now {
            form.draft = None;
            form.setting_up = false;
        } else if let Some(draft) = &form.draft
            && draft.base != view.revision
        {
            form.draft = None;
            form.note = Some(Note {
                ok: false,
                text: "The Discord settings changed elsewhere. The form shows what is saved now; what you typed was dropped."
                    .into(),
            });
        }
        if form.view().is_some_and(|before| {
            before.shared_with != view.shared_with || before.account != view.account
        }) {
            form.confirm_remove = false;
            form.confirm_store_shared = None;
        }
        if form.credential.is_some()
            && form
                .view()
                .is_some_and(|before| before.account != view.account)
        {
            form.credential = None;
            form.credential_wanted = true;
        }
        // Names read while a guild was not connected may be older than its connection.
        if let Some(connected) = form.asked_connected.take() {
            let mut known: BTreeSet<String> = view
                .guild_hints
                .iter()
                .map(|hint| hint.guild_id.clone())
                .collect();
            if let Some(binding) = &view.binding {
                known.extend(binding.guilds.iter().map(|guild| guild.guild_id.clone()));
            }
            form.lapsed
                .extend(known.into_iter().filter(|guild| !connected.contains(guild)));
        }
        form.settings = SettingsLoad::Ready(Box::new(view));
    }

    /// The answer to the read of the keyring state.
    pub(super) fn discord_credential_answered(
        &mut self,
        project: &str,
        generation: u64,
        answer: Option<ProjectDiscordCredential>,
    ) {
        let form = &mut self.discord_form;
        if generation != form.generation || form.project.as_deref() != Some(project) {
            return;
        }
        form.credential_asked = false;
        form.credential = answer
            .filter(|credential| credential.project.as_str() == project)
            .filter(|credential| {
                form.view()
                    .is_none_or(|view| view.account == credential.account)
            })
            .map(|credential| credential.state);
    }

    /// The core says what it knows of a project's token changed.
    pub(in crate::core_client) fn discord_credential_changed(&mut self, project: &str) {
        if self.discord_form.project.as_deref() == Some(project) {
            self.discord_form.credential_wanted = true;
            self.discord_form.settings_wanted = true;
        }
    }

    /// The user configuration changed: the open form reads it again.
    pub(in crate::core_client) fn discord_settings_changed(&mut self) {
        if self.discord_form.project.is_some() {
            self.discord_form.settings_wanted = true;
        }
    }

    /// Handles the answer to a request of the form. Returns whether it was one.
    pub(super) fn discord_form_reply(
        &mut self,
        what: &Inflight,
        reply: &super::FeatureReply,
    ) -> bool {
        use super::FeatureReply;
        use workbench_protocol::{
            namespaces::{auth::AuthReply, settings::SettingsReply},
            queries::QueryReply,
        };
        match (what, reply) {
            (
                Inflight::DiscordSettings(project, generation),
                FeatureReply::Query(Ok(QueryReply::Settings(
                    SettingsReply::ProjectDiscordSettings(answer),
                ))),
            ) => {
                let view = (answer.project.as_str() == project)
                    .then(|| answer.view.clone())
                    .flatten();
                self.discord_settings_answered(project, *generation, view);
            }
            (
                Inflight::DiscordCredential(project, generation),
                FeatureReply::Query(Ok(QueryReply::Auth(AuthReply::ProjectDiscordCredential(
                    answer,
                )))),
            ) => self.discord_credential_answered(project, *generation, Some(answer.clone())),
            (Inflight::DiscordCommand { kind, id, .. }, FeatureReply::Command(Ok(reply))) => {
                self.discord_command_replied(*kind, id, reply);
            }
            (Inflight::DiscordLookup { id, .. }, FeatureReply::Query(_)) => {
                self.discord_lookup_answered(id, reply.clone());
            }
            _ => return false,
        }
        true
    }

    /// Handles the failure of a request of the form. Returns whether it was one.
    pub(super) fn discord_form_failed(
        &mut self,
        what: &Inflight,
        error: &super::FeatureError,
    ) -> bool {
        match what {
            Inflight::DiscordSettings(..) | Inflight::DiscordCredential(..) => {
                self.discord_read_failed(what);
            }
            Inflight::DiscordCommand { kind, id, .. } => {
                if error.outcome_unknown {
                    self.discord_command_unknown(*kind, id);
                } else {
                    self.discord_command_gone(*kind, id, error.message.clone());
                }
            }
            Inflight::DiscordLookup { id, .. } => self.discord_settle(id, Ended::lost()),
            _ => return false,
        }
        true
    }

    /// Whatever failed to be read.
    pub(super) fn discord_read_failed(&mut self, what: &Inflight) {
        match what {
            Inflight::DiscordSettings(project, generation) => {
                self.discord_settings_answered(project, *generation, None);
            }
            Inflight::DiscordCredential(project, generation) => {
                self.discord_credential_answered(project, *generation, None);
            }
            _ => {}
        }
    }
}

const TOKEN_LABEL: &str = "Bot token";
const TOKEN_HINT: &str = "Paste the bot token (never shown again)";

fn token_id(project: &str) -> egui::Id {
    egui::Id::new(("discord-token", project))
}

fn config_link(ui: &mut Ui, requests: &mut Requests, label: &str) {
    if ui
        .button(icons::with_icon(icons::FILE_TEXT, label))
        .on_hover_text("Open the Config file screen")
        .clicked()
    {
        requests.config_file = true;
    }
}

/// Draws the form: only settings. What the connection is doing is in the Discord pane.
pub(super) fn draw(
    ui: &mut Ui,
    editor: &mut Editor,
    project: &str,
    connected: &[String],
    requests: &mut Requests,
) {
    ui.add_space(SP_1);
    ui.label(section("DISCORD"));
    let busy = editor.busy_for(project);
    if let Some(note) = &editor.note {
        let color = if note.ok {
            palette().SUCCESS
        } else {
            palette().ERROR_FG
        };
        reason_label(ui, color, &note.text);
    }
    let view = match &editor.settings {
        SettingsLoad::Loading => {
            ui.label(muted("Reading the Discord settings…"));
            return;
        }
        SettingsLoad::Unavailable => {
            ui.label(muted(
                "The Discord settings cannot be edited here: the user configuration cannot be read. Fix the Config file, then open the settings again.",
            ));
            config_link(ui, requests, "Open Config file");
            return;
        }
        SettingsLoad::Ready(view) => (**view).clone(),
    };
    let editable = !matches!(view.definition, DiscordDefinition::IncludedFiles { .. });
    let saved = Fields::saved(&view);
    if view.binding.is_none() && !editor.setting_up && editor.draft.is_none() {
        ui.label(muted(
            "Connect this project to Discord text channels. New posts become body-less notices in a dedicated intake thread. Nothing is sent without your setting or approval.",
        ));
        if let Some(reason) = view.closed {
            let DiscordClosedReason::PhaseOneFormat = reason;
            ui.label(muted(
                "An earlier form of this binding is closed: nothing is connected or sent for it. Set the project up again here.",
            ));
        }
        if ui.add_enabled(!busy, egui::Button::new("Set up")).clicked() {
            editor.setting_up = true;
        }
        return;
    }
    let mut fields = editor
        .draft
        .as_ref()
        .map_or_else(|| saved.clone(), |draft| draft.fields.clone());
    let dirty = fields != saved;

    enabled_row(ui, &view, dirty, busy, requests);
    if let DiscordDefinition::IncludedFiles { files } = &view.definition {
        surface_frame(palette().SURFACE).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(semibold(format!("Defined in {}", files.join(", "))));
            ui.label(muted(
                "This binding comes from an included file, so its settings and Enabled are read-only here. A change in config.toml would be overridden by that file. Edit the file named above.",
            ));
            config_link(ui, requests, "Open Config file");
        });
    }
    token_row(ui, editor, &view, project, busy, requests);

    let threads = editor.threads.clone();
    // A guild that has just come back is offered its roles only from a read made after that.
    let connected: Vec<String> = connected
        .iter()
        .filter(|guild| !editor.awaiting.contains(*guild))
        .cloned()
        .collect();
    let connected = connected.as_slice();
    let rows = Rows {
        project,
        threads: &threads,
        hints: &view.guild_hints,
        connected,
        on: editable && !busy,
    };
    ui.label(section("INTAKE"));
    let mut bot = view
        .binding
        .as_ref()
        .map(|binding| binding.bot_user_id.clone())
        .unwrap_or_default();
    discord_fields::text_row(
        ui,
        "Bot user ID",
        &mut bot,
        false,
        "Resolved from the bot token when you save",
    );
    ui.label(muted(
        "Read-only. It is the one bot every guild below uses: invite this bot to each. To use another bot, edit bot_user_id in the Config file.",
    ));
    discord_fields::intake(ui, &mut fields, &rows);
    discord_fields::hand_off(ui, &mut fields, &mut editor.hand_off_search, &rows);
    let moved = hand_off_moves(&saved, &fields);
    if !moved {
        editor.confirm_hand_off = false;
    }
    if editor.confirm_hand_off {
        confirm_hand_off_row(ui, editor, &fields, busy, requests);
    }
    surface_frame(palette().SURFACE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(muted(icons::with_icon(
            icons::WARNING,
            "One intake reads every guild below. Keep communities that must not see each other’s content in separate projects.",
        )));
    });
    discord_fields::guilds(ui, &mut fields, &rows);
    let (users, roles) = view
        .binding
        .as_ref()
        .map_or((0, 0), |binding| (binding.users, binding.roles));
    discord_fields::author_rules(ui, users, roles, |ui| {
        config_link(ui, requests, "Edit in Config file");
    });

    if editable {
        let token_ready =
            view.binding.is_some() || editor.credential == Some(DiscordTokenState::Present);
        let hint = if fields.missing() {
            Some("Enter the intake thread and every guild ID and channel ID.")
        } else if fields.repeated() {
            Some("A guild or a channel is listed twice.")
        } else if !valid(&fields, project, &view) {
            Some("The IDs are digits only; the thread ID is letters, digits, “-” or “_”.")
        } else if !token_ready {
            Some("Store the bot token first: the bot’s user ID is resolved from it when you save.")
        } else {
            None
        };
        let changed = dirty || (view.binding.is_none() && !fields.missing());
        ui.horizontal_wrapped(|ui| {
            let save = ui
                .add_enabled_ui(
                    changed && hint.is_none() && !busy && !editor.confirm_hand_off,
                    |ui| primary_button(ui, "Save Discord settings"),
                )
                .inner;
            if save.clicked() {
                if moved {
                    editor.confirm_hand_off = true;
                } else {
                    requests.discord_save = true;
                }
            }
            let discard = ui.add_enabled(
                (dirty || view.binding.is_none()) && !busy,
                egui::Button::new("Discard"),
            );
            if discard.clicked() {
                fields = saved.clone();
                editor.setting_up = false;
                editor.confirm_hand_off = false;
            }
        });
        if let Some(hint) = hint
            && changed
        {
            ui.label(muted(hint));
        }
        ui.label(muted(if view.binding.is_some() {
            "Adding, changing or removing a channel starts a new connection for that channel only. The other channels keep their place, their pending notices and their reply limits."
        } else {
            "Saved to your config.toml as a Discord binding for this project. Only this window (a verified local connection) can change it."
        }));
    }

    let base = editor
        .draft
        .as_ref()
        .map_or_else(|| view.revision.clone(), |draft| draft.base.clone());
    editor.draft = (fields != saved).then_some(Draft { fields, base });
    if requests.discord_save {
        requests.discord_save = false;
        requests.discord.push(Action::Save);
    }
}

/// The save would end the hand-off to a conversation, or move it to another one.
fn hand_off_moves(saved: &Fields, fields: &Fields) -> bool {
    saved.hand_off.is_some() && saved.hand_off != fields.hand_off
}

/// Asked once before a save that changes or ends the hand-off: what waits does not move.
fn confirm_hand_off_row(
    ui: &mut Ui,
    editor: &mut Editor,
    fields: &Fields,
    busy: bool,
    requests: &mut Requests,
) {
    let target = fields
        .hand_off
        .as_deref()
        .map(|id| {
            editor
                .threads
                .iter()
                .find(|thread| thread.id == id)
                .and_then(|thread| discord_fields::hand_off_label(&editor.threads, &thread.id))
                .unwrap_or_else(|| id.to_owned())
        })
        .unwrap_or_else(|| "none".into());
    surface_frame(palette().SURFACE).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(
            muted(icons::with_icon(
                icons::WARNING,
                if fields.hand_off.is_some() {
                    format!("Posts still waiting won’t move to {target}.")
                } else {
                    "Handing off is turned off. Posts still waiting won’t be handed to anyone."
                        .to_owned()
                },
            ))
            .color(palette().WARNING_FG),
        );
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Change")).clicked() {
                editor.confirm_hand_off = false;
                requests.discord_save = true;
            }
            if ui.button("Cancel").clicked() {
                editor.confirm_hand_off = false;
            }
        });
    });
}

fn valid(fields: &Fields, project: &str, view: &ProjectDiscordSettingsView) -> bool {
    let (Ok(id), Ok(operation)) = (ProjectId::new(project), OperationId::new("check")) else {
        return false;
    };
    SettingsCommand::SaveProjectDiscordSettings(fields.command(
        &id,
        operation,
        view.revision.clone(),
    ))
    .validate()
    .is_ok()
}

fn enabled_row(
    ui: &mut Ui,
    view: &ProjectDiscordSettingsView,
    dirty: bool,
    busy: bool,
    requests: &mut Requests,
) {
    let binding = view.binding.as_ref();
    let included = matches!(view.definition, DiscordDefinition::IncludedFiles { .. });
    let enabled = binding.is_some_and(|binding| binding.enabled);
    let consent = binding.is_some_and(|binding| {
        binding
            .guilds
            .iter()
            .flat_map(|guild| guild.channels.iter())
            .all(|channel| channel.content_disclosure_confirmed)
    });
    let reason = if binding.is_none() {
        Some("Save the settings first.")
    } else if included {
        Some("Defined in an included file; change it there.")
    } else if dirty {
        Some("Save or discard the changes below first.")
    } else if !enabled && !consent {
        Some("Confirm the disclosure below and save it first.")
    } else {
        None
    };
    ui.horizontal_wrapped(|ui| {
        let mut shown = enabled;
        let toggle = ui.add_enabled(
            reason.is_none() && !busy,
            egui::Checkbox::new(&mut shown, "Enabled"),
        );
        if toggle.clicked() {
            requests.discord.push(Action::Enable(!enabled));
        }
        if let Some(reason) = reason {
            ui.label(muted(reason));
        } else {
            ui.label(muted("Saved when you press it."));
        }
    });
}

fn token_state_line(state: Option<DiscordTokenState>) -> Option<(Tone, &'static str)> {
    Some(match state? {
        DiscordTokenState::Present => return None,
        DiscordTokenState::Unchecked => (Tone::Muted, "The bot token has not been checked yet."),
        DiscordTokenState::Missing => (Tone::Muted, "No bot token is stored for this project."),
        DiscordTokenState::Locked => (
            Tone::Warn,
            "The credential store is locked. Unlock it, then check again.",
        ),
        DiscordTokenState::Denied => (
            Tone::Warn,
            "The credential store request was denied. Allow it, then check again.",
        ),
        DiscordTokenState::Unavailable => (
            Tone::Warn,
            "There is no usable credential store (start or unlock a Secret Service).",
        ),
        DiscordTokenState::Malformed => (
            Tone::Warn,
            "The stored value is not a bot token. Store the bare token again.",
        ),
    })
}

fn token_row(
    ui: &mut Ui,
    editor: &mut Editor,
    view: &ProjectDiscordSettingsView,
    project: &str,
    busy: bool,
    requests: &mut Requests,
) {
    ui.label(section("BOT TOKEN"));
    let sharers = sharers_text(&view.shared_with);
    if let Some(sharers) = &sharers {
        ui.label(muted(format!(
            "This token is also used by {sharers}. Changing it here changes it for them too."
        )));
    }
    let state = editor.credential;
    let present = state == Some(DiscordTokenState::Present);
    if let Some((tone, line)) = token_state_line(state.or(Some(DiscordTokenState::Unchecked))) {
        ui.label(muted(line).color(tone.color()));
    }
    let id = token_id(project);
    let typed = !editor.token.trim().is_empty();
    ui.horizontal(|ui| {
        if present {
            ui.label(
                muted(icons::with_icon(icons::CHECK_CIRCLE, "stored")).color(palette().SUCCESS),
            );
        }
        let width = (ui.available_width() - 160.0).max(120.0);
        ui.add_enabled(
            !busy,
            egui::TextEdit::singleline(&mut editor.token)
                .id(id)
                .password(true)
                .hint_text(TOKEN_HINT)
                .desired_width(width),
        )
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::TextEdit, !busy, TOKEN_LABEL));
        let label = if present { "Replace" } else { "Store" };
        let store = ui.add_enabled(
            typed && !busy,
            egui::Button::new(icons::with_icon(
                if present { icons::SWAP } else { icons::KEY },
                label,
            )),
        );
        if store.clicked() {
            if sharers.is_some() {
                editor.confirm_store_shared =
                    Some((view.account.clone(), view.shared_with.clone()));
            } else {
                let value = SecretValue::new(std::mem::take(&mut editor.token));
                egui::text_edit::TextEditState::default().store(ui.ctx(), id);
                requests
                    .discord
                    .push(Action::Store(value, view.account.clone(), Vec::new()));
            }
        }
        if present
            && ui
                .add_enabled(
                    !busy,
                    egui::Button::new(icons::with_icon(icons::TRASH, "Remove")),
                )
                .clicked()
        {
            editor.confirm_remove = true;
        }
    });
    ui.label(muted(
        "Only the bare token; evorch adds “Bot ” itself. It is checked with Discord and not shown again.",
    ));
    if !present
        && ui
            .add_enabled(!busy, egui::Button::new("Check again"))
            .clicked()
    {
        requests.discord.push(Action::Refresh);
    }
    if editor.confirm_remove && present {
        ui.label(muted(format!(
            "Remove the stored bot token? The connection stops until a token is stored again; nothing else is changed.{}",
            sharers
                .as_ref()
                .map(|names| format!(" This also removes it for {names}."))
                .unwrap_or_default()
        )));
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!busy, egui::Button::new("Remove token"))
                .clicked()
            {
                requests.discord.push(Action::Remove);
            }
            if ui.button("Keep").clicked() {
                editor.confirm_remove = false;
            }
        });
    }
    let asked = editor
        .confirm_store_shared
        .clone()
        .filter(|(account, users)| typed && account == &view.account && users == &view.shared_with);
    if let (Some((account, users)), Some(sharers)) = (asked, &sharers) {
        ui.label(muted(format!(
            "Replace the token that {sharers} also use with this one? They connect with the new token from now on.",
        )));
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!busy, egui::Button::new("Store for all"))
                .clicked()
            {
                let value = SecretValue::new(std::mem::take(&mut editor.token));
                egui::text_edit::TextEditState::default().store(ui.ctx(), id);
                requests.discord.push(Action::Store(value, account, users));
            }
            if ui.button("Cancel").clicked() {
                editor.confirm_store_shared = None;
            }
        });
    }
}

/// The other users of a keyring account as one phrase.
fn sharers_text(shared_with: &[String]) -> Option<String> {
    (!shared_with.is_empty()).then(|| shared_with.join(", "))
}

/// The dialog closed or another project took its place: the typed token goes from the text
/// field's own state as well.
pub(super) fn forget_token(ctx: &egui::Context, project: &str) {
    egui::text_edit::TextEditState::default().store(ctx, token_id(project));
}

impl WorkspaceFeature {
    /// The conversations of `project` the pickers offer: not archived, not a lane and not a branch.
    /// Being listed is a convenience only; the core checks the thread again when it is saved.
    fn thread_choices(
        &self,
        cache: &crate::core_client::cache::Cache,
        project: &str,
        handable: &[String],
    ) -> Vec<ThreadChoice> {
        let mut choices: Vec<ThreadChoice> = cache
            .threads
            .values()
            .filter(|thread| {
                thread.project.as_str() == project && !self.model.archived(thread.id.as_str())
            })
            .map(|thread| {
                let conversation =
                    !thread.lane && thread.lead_thread.is_none() && thread.branch_origin.is_none();
                ThreadChoice {
                    id: thread.id.as_str().to_owned(),
                    title: thread.title.clone(),
                    conversation,
                    handable: conversation && handable.iter().any(|id| id == thread.id.as_str()),
                }
            })
            .collect();
        choices.sort_by(|a, b| a.title.cmp(&b.title).then_with(|| a.id.cmp(&b.id)));
        choices
    }
}
