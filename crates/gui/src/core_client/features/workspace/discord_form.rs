//! The Discord form of Project settings: set up one binding, keep its bot token in the OS
//! keyring, turn it on and off, and resume stopped replies (issue #1413, ADR 0047 §5).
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
//! * **Resume replies** is two ordinary saves, `enabled = false` and then `enabled = true`, the
//!   second sent only after the first ended and the project was read again.
//! * An included file that defines the binding makes the fields read-only; only a token of the
//!   same bot is stored (the core checks that).
use std::collections::BTreeMap;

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
            DiscordBindingSettings, DiscordChannelSettings, DiscordDefinition,
            DiscordGuildSettings, ProjectDiscordSettingsView, SaveProjectDiscordSettings,
            SetProjectDiscordEnabled, SettingsCommand, SettingsOperationView, SettingsResult,
            SettingsRevision,
        },
    },
    operation::OperationState,
};

use super::{
    Inflight, Outgoing, Requests, WorkspaceFeature,
    discord::{Editing, Tone},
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
    Resume,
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
            Self::Resume => "Resume",
        })
    }
}

/// What an operation of the form was for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Save,
    Enable(bool),
    ResumeOff,
    ResumeOn,
    Store,
    Remove,
    Refresh,
}

impl Kind {
    fn failure(self) -> &'static str {
        match self {
            Self::Save => "Not saved",
            Self::Enable(_) => "Enabled was not changed",
            Self::ResumeOff | Self::ResumeOn => "Resume did not finish",
            Self::Store => "The token was not stored",
            Self::Remove => "The token was not removed",
            Self::Refresh => "The keyring was not checked",
        }
    }

    fn success(self) -> &'static str {
        match self {
            Self::Save => "Saved. The core connects on its next check if Enabled is on.",
            Self::Enable(true) => "Enabled is on.",
            Self::Enable(false) => "Enabled is off.",
            Self::ResumeOff => "",
            Self::ResumeOn => {
                "Enabled was turned off and on again. The card shows whether the stop is lifted."
            }
            Self::Store => "The token is stored in the OS keyring. It is not shown again.",
            Self::Remove => "The token was removed from the OS keyring.",
            Self::Refresh => "",
        }
    }

    fn settings(self) -> bool {
        matches!(
            self,
            Self::Save | Self::Enable(_) | Self::ResumeOff | Self::ResumeOn
        )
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
    /// The revision a settings save wrote.
    revision: Option<SettingsRevision>,
}

impl Ended {
    fn of_settings(view: &SettingsOperationView) -> Self {
        Self {
            state: view.operation.state,
            message: view.message.clone(),
            unknown: false,
            revision: view.revision.clone(),
        }
    }

    fn of_auth(view: &AuthOperationView) -> Self {
        Self {
            state: view.operation.state,
            message: view.message.clone(),
            unknown: false,
            revision: None,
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
            revision: None,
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

/// The fields of the form: the first guild and its first channel. What the form does not edit (the
/// other channels and guilds, the hand-off conversation, the rest of the first channel) is carried
/// over as it was saved; the next change edits all of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Fields {
    guild: String,
    channel: String,
    intake: String,
    consent: bool,
    auto: bool,
    kept: Kept,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    lead_thread: Option<String>,
    quarantine_role_id: Option<String>,
    discover_public_threads: bool,
    thread_auto_reply: bool,
    other_channels: Vec<DiscordChannelSettings>,
    other_guilds: Vec<DiscordGuildSettings>,
}

impl Default for Kept {
    fn default() -> Self {
        Self {
            lead_thread: None,
            quarantine_role_id: None,
            discover_public_threads: false,
            thread_auto_reply: true,
            other_channels: Vec::new(),
            other_guilds: Vec::new(),
        }
    }
}

impl Default for Fields {
    fn default() -> Self {
        Self {
            guild: String::new(),
            channel: String::new(),
            intake: String::new(),
            consent: false,
            auto: true,
            kept: Kept::default(),
        }
    }
}

impl Fields {
    fn of(binding: &DiscordBindingSettings) -> Self {
        let guild = binding.guilds.first();
        let channel = guild.and_then(|guild| guild.channels.first());
        Self {
            guild: guild.map(|g| g.guild_id.clone()).unwrap_or_default(),
            channel: channel.map(|c| c.channel_id.clone()).unwrap_or_default(),
            intake: binding.intake_thread.clone(),
            consent: channel.is_some_and(|c| c.content_disclosure_confirmed),
            auto: channel.is_none_or(|c| c.auto_reply),
            kept: Kept {
                lead_thread: binding.lead_thread.clone(),
                quarantine_role_id: guild.and_then(|g| g.quarantine_role_id.clone()),
                discover_public_threads: channel.is_some_and(|c| c.discover_public_threads),
                thread_auto_reply: channel.is_none_or(|c| c.thread_auto_reply),
                other_channels: guild
                    .map(|g| g.channels.iter().skip(1).cloned().collect())
                    .unwrap_or_default(),
                other_guilds: binding.guilds.iter().skip(1).cloned().collect(),
            },
        }
    }

    fn saved(view: &ProjectDiscordSettingsView) -> Self {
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
            lead_thread: self.kept.lead_thread.clone(),
            guilds: std::iter::once(DiscordGuildSettings {
                guild_id: self.guild.trim().to_owned(),
                quarantine_role_id: self.kept.quarantine_role_id.clone(),
                channels: std::iter::once(DiscordChannelSettings {
                    channel_id: self.channel.trim().to_owned(),
                    content_disclosure_confirmed: self.consent,
                    auto_reply: self.auto,
                    discover_public_threads: self.kept.discover_public_threads,
                    thread_auto_reply: self.kept.thread_auto_reply,
                })
                .chain(self.kept.other_channels.iter().cloned())
                .collect(),
            })
            .chain(self.kept.other_guilds.iter().cloned())
            .collect(),
        }
    }

    fn missing(&self) -> bool {
        [&self.guild, &self.channel, &self.intake]
            .iter()
            .any(|text| text.trim().is_empty())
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Off,
    Reading,
    On,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Resume {
    project: String,
    step: Step,
    /// The revision the save of Enabled = off wrote: Enabled is turned on again only on top of it.
    saved: Option<SettingsRevision>,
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
    draft: Option<Draft>,
    setting_up: bool,
    /// A save ended well and the project is not read back yet: the form waits for it.
    after_save: bool,
    token: String,
    replacing: bool,
    confirm_remove: bool,
    /// Storing replaces a token that other bindings or providers use too: asked, not answered yet.
    /// Holds the account and the users the question named; that is what the command quotes.
    confirm_store_shared: Option<(String, Vec<String>)>,
    pub(super) confirm_resume: bool,
    /// Operations sent and not yet ended, by operation id.
    ops: BTreeMap<String, SentOp>,
    /// Ends that arrived before the reply that names them.
    ended: BTreeMap<String, (Kind, Ended)>,
    resume: Option<Resume>,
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
            resume: self.resume.take(),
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
        self.replacing = false;
        self.confirm_remove = false;
        self.confirm_store_shared = None;
        self.confirm_resume = false;
    }

    pub(super) fn editing(&self) -> Editing {
        match &self.settings {
            SettingsLoad::Ready(view) => match view.definition {
                DiscordDefinition::IncludedFiles { .. } => Editing::TokenOnly,
                _ => Editing::Form,
            },
            _ => Editing::File,
        }
    }

    fn busy_for(&self, project: &str) -> bool {
        self.ops.values().any(|op| op.project == project)
            || (self.after_save && self.project.as_deref() == Some(project))
            || self.resume.as_ref().is_some_and(|r| r.project == project)
    }

    /// Why **Resume replies** cannot be pressed now.
    pub(super) fn resume_blocked(&self) -> Option<&'static str> {
        let project = self.project.as_deref()?;
        if self.busy_for(project) {
            Some("Another change is being applied.")
        } else if self.draft.is_some() {
            Some("Save or discard the changes below first.")
        } else {
            None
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
    pub(super) fn ensure_discord_form(&mut self) {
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
        let Ok(id) = ProjectId::new(&project) else {
            return;
        };
        let generation = self.discord_form.generation;
        if self.discord_form.settings_wanted && !self.discord_form.settings_asked {
            self.discord_form.settings_wanted = false;
            self.discord_form.settings_asked = true;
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

    fn send_discord(&mut self, project: &str, kind: Kind, id: OperationId, command: Command) {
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
                self.discord_form.replacing = false;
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
            Action::Resume => {
                let Some(binding) = &view.binding else {
                    return;
                };
                if view.definition != DiscordDefinition::MainFile
                    || self.discord_form.draft.is_some()
                {
                    return;
                }
                if binding.enabled {
                    self.discord_form.resume = Some(Resume {
                        project: project.clone(),
                        step: Step::Off,
                        saved: None,
                    });
                    self.send_enabled(&project, Kind::ResumeOff, false, view.revision.clone());
                } else {
                    self.discord_form.resume = Some(Resume {
                        project: project.clone(),
                        step: Step::On,
                        saved: None,
                    });
                    self.send_enabled(&project, Kind::ResumeOn, true, view.revision.clone());
                }
            }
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
            revision: None,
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
        let shown = self.discord_form.project.as_deref() == Some(op.project.as_str());
        let kind = op.kind;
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
                form.note = Some(Note { ok, text });
            }
            if kind.settings() {
                form.settings_wanted = true;
            }
            if matches!(kind, Kind::Store | Kind::Remove | Kind::Refresh) || ended.unknown {
                form.credential_wanted = true;
            }
        }
        match kind {
            Kind::ResumeOff => {
                if ok {
                    if let Some(resume) = &mut self.discord_form.resume {
                        resume.step = Step::Reading;
                        resume.saved = ended.revision.clone();
                    }
                    self.ask_resume_read(&op.project);
                } else {
                    self.discord_form.resume = None;
                }
            }
            Kind::ResumeOn => self.discord_form.resume = None,
            _ => {}
        }
        if self.discord_form.resume.is_none() && matches!(kind, Kind::ResumeOff) && !shown {
            // Nothing to show for a dialog that is gone; the status card says the rest.
        }
        if !ok && matches!(kind, Kind::ResumeOff | Kind::ResumeOn) && !shown {
            self.notice = Some(text_for_hidden(&op.project, kind, &ended));
        }
    }

    fn ask_resume_read(&mut self, project: &str) {
        let Ok(id) = ProjectId::new(project) else {
            self.discord_form.resume = None;
            return;
        };
        let tag = self.tag(Inflight::DiscordResumeRead(
            project.to_owned(),
            self.discord_generation,
        ));
        self.outbox.push(Outgoing::Query(
            tag,
            workbench_protocol::queries::Query::Settings(
                workbench_protocol::namespaces::settings::SettingsQuery::GetProjectDiscordSettings {
                    project: id,
                },
            ),
        ));
    }

    /// The project was read again after the first of the two saves of **Resume replies**.
    pub(super) fn discord_resume_read(
        &mut self,
        project: &str,
        generation: u64,
        view: Option<ProjectDiscordSettingsView>,
    ) {
        if generation != self.discord_generation {
            return;
        }
        let waiting = self
            .discord_form
            .resume
            .as_ref()
            .is_some_and(|r| r.project == project && r.step == Step::Reading);
        if !waiting {
            return;
        }
        let saved = self
            .discord_form
            .resume
            .as_ref()
            .and_then(|resume| resume.saved.clone());
        let ready = view.filter(|view| {
            // Only on top of what the save of Enabled = off wrote: a configuration that moved since
            // (another window, the file) is shown, not overwritten with an Enabled the person never
            // looked at.
            saved.as_ref().is_none_or(|saved| saved == &view.revision)
                && view.definition == DiscordDefinition::MainFile
                && view
                    .binding
                    .as_ref()
                    .is_some_and(|binding| !binding.enabled)
        });
        let Some(view) = ready else {
            self.discord_form.resume = None;
            let text = "Resume did not finish: the settings changed after Enabled was turned off (or it is not off any more), so it was not turned on again. The form shows what is saved now.".to_owned();
            self.discord_form.settings_wanted = true;
            if self.discord_form.project.as_deref() == Some(project) {
                self.discord_form.note = Some(Note { ok: false, text });
            }
            return;
        };
        if let Some(resume) = &mut self.discord_form.resume {
            resume.step = Step::On;
        }
        self.send_enabled(project, Kind::ResumeOn, true, view.revision);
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
                Inflight::DiscordResumeRead(project, generation),
                FeatureReply::Query(Ok(QueryReply::Settings(
                    SettingsReply::ProjectDiscordSettings(answer),
                ))),
            ) => {
                let view = (answer.project.as_str() == project)
                    .then(|| answer.view.clone())
                    .flatten();
                self.discord_resume_read(project, *generation, view);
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
            Inflight::DiscordSettings(..)
            | Inflight::DiscordCredential(..)
            | Inflight::DiscordResumeRead(..) => self.discord_read_failed(what),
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
            Inflight::DiscordResumeRead(project, generation)
                if *generation == self.discord_generation
                    && self
                        .discord_form
                        .resume
                        .as_ref()
                        .is_some_and(|r| &r.project == project) =>
            {
                self.discord_form.resume = None;
                self.discord_form.settings_wanted = true;
                if self.discord_form.project.as_deref() == Some(project.as_str()) {
                    self.discord_form.note = Some(Note {
                            ok: false,
                            text: "Resume did not finish: the settings could not be read after turning Enabled off, so it was not turned on again. Enabled is off."
                                .into(),
                        });
                }
            }
            _ => {}
        }
    }
}

fn text_for_hidden(project: &str, kind: Kind, ended: &Ended) -> String {
    format!(
        "Discord settings of {project}: {}: {}.",
        kind.failure(),
        ended.message.as_deref().unwrap_or("the core refused it")
    )
}

const TOKEN_LABEL: &str = "Bot token";
const TOKEN_HINT: &str = "Paste the bot token (stored in the OS keyring, never shown again)";

fn token_id(project: &str) -> egui::Id {
    egui::Id::new(("discord-token", project))
}

fn text_row(
    ui: &mut Ui,
    label: &str,
    text: &mut String,
    enabled: bool,
    hint: &str,
) -> egui::Response {
    ui.label(muted(label));
    let response = ui
        .add_enabled(
            enabled,
            egui::TextEdit::singleline(text)
                .hint_text(hint)
                .desired_width(ui.available_width()),
        )
        .on_disabled_hover_text(label);
    let enabled_now = response.enabled();
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::TextEdit, enabled_now, label));
    response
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

/// Draws the form below the card.
pub(super) fn draw(ui: &mut Ui, editor: &mut Editor, project: &str, requests: &mut Requests) {
    ui.add_space(SP_1);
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
            "Connect this project to one Discord text channel. New posts become body-less notices in a dedicated intake thread. Nothing is sent without your setting or approval.",
        ));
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

    enabled_row(ui, editor, &view, dirty, busy, requests);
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

    ui.label(section("CHANNEL"));
    let fields_on = editable && !busy;
    text_row(
        ui,
        "Guild ID",
        &mut fields.guild,
        fields_on,
        "e.g. 111111111111111111",
    );
    text_row(
        ui,
        "Channel ID",
        &mut fields.channel,
        fields_on,
        "A plain text channel of that guild",
    );
    let mut bot = view
        .binding
        .as_ref()
        .map(|binding| binding.bot_user_id.clone())
        .unwrap_or_default();
    text_row(
        ui,
        "Bot user ID",
        &mut bot,
        false,
        "Resolved from the bot token when you save",
    );
    ui.label(muted(
        "Read-only. It is the bot the token belongs to; to use another bot, edit bot_user_id in the Config file.",
    ));
    text_row(
        ui,
        "Intake thread",
        &mut fields.intake,
        fields_on,
        "The evorch thread ID",
    );
    ui.label(muted(
        "The ID of an evorch thread (not a Discord ID) with no work history. To use a new one: create a thread, press “Copy thread ID” on it, and paste it here.",
    ));
    ui.add_enabled(
        fields_on,
        egui::Checkbox::new(
            &mut fields.consent,
            "The channel is dedicated and announced, MESSAGE_CONTENT is on, and I accept that text the intake reads is sent to my model provider (fallback included).",
        ),
    );
    ui.label(muted("Required before Enabled can be turned on."));
    ui.add_enabled(
        fields_on && view.binding.is_some(),
        egui::Checkbox::new(&mut fields.auto, "Reply automatically in this channel"),
    );
    ui.label(muted(if view.binding.is_some() {
        "Off: every reply waits for your approval. At most 3 automatic replies per 10 minutes."
    } else {
        "Off: every reply waits for your approval. Automatic replies can be turned on after the first save."
    }));
    ui.horizontal_wrapped(|ui| {
        match &view.binding {
            Some(binding) if binding.users + binding.roles > 0 => {
                ui.label(muted(format!(
                    "Author rules: {} users · {} roles",
                    binding.users, binding.roles
                )));
            }
            _ => {
                ui.label(muted("Author rules: none"));
            }
        }
        config_link(ui, requests, "Edit in Config file");
    });

    if editable {
        let token_ready =
            view.binding.is_some() || editor.credential == Some(DiscordTokenState::Present);
        let hint = if fields.missing() {
            Some("Enter the guild ID, the channel ID and the intake thread ID.")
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
                .add_enabled_ui(changed && hint.is_none() && !busy, |ui| {
                    primary_button(ui, "Save Discord settings")
                })
                .inner;
            if save.clicked() {
                requests.discord_save = true;
            }
            let discard = ui.add_enabled(
                (dirty || view.binding.is_none()) && !busy,
                egui::Button::new("Discard"),
            );
            if discard.clicked() {
                fields = saved.clone();
                editor.setting_up = false;
            }
        });
        if let Some(hint) = hint
            && changed
        {
            ui.label(muted(hint));
        }
        ui.label(muted(if view.binding.is_some() {
            "Changing guild, channel or thread starts a new connection; pending notices are not carried over."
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
    editor: &Editor,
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
    let _ = editor;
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
        DiscordTokenState::Unchecked => (Tone::Muted, "The OS keyring has not been checked yet."),
        DiscordTokenState::Missing => (Tone::Muted, "No bot token is stored for this project."),
        DiscordTokenState::Locked => (
            Tone::Warn,
            "The OS keyring is locked. Unlock it, then check again.",
        ),
        DiscordTokenState::Denied => (
            Tone::Warn,
            "The OS keyring request was denied. Allow it, then check again.",
        ),
        DiscordTokenState::Unavailable => (
            Tone::Warn,
            "There is no usable OS keyring (start or unlock a Secret Service keyring).",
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
            "The keyring account {} is also used by {sharers}. Changing the token here changes it for them too.",
            view.account
        )));
    }
    let state = editor.credential;
    let present = state == Some(DiscordTokenState::Present);
    if present && !editor.replacing {
        ui.horizontal_wrapped(|ui| {
            ui.label(icons::with_icon(icons::KEY, "Stored in OS keyring"));
            ui.label(muted(format!("evorch / {}", view.account)));
        });
        if editor.confirm_remove {
            ui.label(muted(format!(
                "Remove the bot token evorch / {} from the OS keyring? The connection stops until a token is stored again; nothing else is changed.{}",
                view.account,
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
        } else {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        !busy,
                        egui::Button::new(icons::with_icon(icons::SWAP, "Replace")),
                    )
                    .clicked()
                {
                    editor.replacing = true;
                }
                if ui
                    .add_enabled(
                        !busy,
                        egui::Button::new(icons::with_icon(icons::TRASH, "Remove")),
                    )
                    .clicked()
                {
                    editor.confirm_remove = true;
                }
            });
        }
        return;
    }
    if let Some((tone, line)) = token_state_line(state.or(Some(DiscordTokenState::Unchecked))) {
        ui.label(muted(line).color(tone.color()));
    }
    let id = token_id(project);
    let typed = !editor.token.trim().is_empty();
    ui.add_enabled(
        !busy,
        egui::TextEdit::singleline(&mut editor.token)
            .id(id)
            .password(true)
            .hint_text(TOKEN_HINT)
            .desired_width(ui.available_width()),
    )
    .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::TextEdit, !busy, TOKEN_LABEL));
    ui.label(muted(
        "Only the bare token; evorch adds “Bot ” itself. It is checked with Discord, stored in the OS keyring only, and not shown again.",
    ));
    ui.horizontal_wrapped(|ui| {
        let label = if editor.replacing {
            "Store replacement"
        } else {
            "Store in keyring"
        };
        let store = ui.add_enabled(
            typed && !busy,
            egui::Button::new(icons::with_icon(icons::KEY, label)),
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
        if editor.replacing && ui.button("Cancel").clicked() {
            editor.token.clear();
            editor.replacing = false;
            egui::text_edit::TextEditState::default().store(ui.ctx(), id);
        }
        if !present
            && ui
                .add_enabled(!busy, egui::Button::new("Check keyring"))
                .clicked()
        {
            requests.discord.push(Action::Refresh);
        }
    });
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
