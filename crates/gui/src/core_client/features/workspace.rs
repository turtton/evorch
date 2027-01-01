//! Desktop feature of the `workspace` area: the sidebar of projects and
//! threads, drawn from what the core says (ADR 0045, PR 09).
//!
//! The core is the writer of the shared sidebar. This feature holds no
//! authority over it: it renders the projection the client already has, asks
//! the core for the details a command needs (the revision it is decided on),
//! sends typed commands and shows what the core answered. A rejection, in
//! particular a conflict with another client, is shown as such and nothing is
//! assumed applied. Window selection and anything the user has not sent stay
//! client state (`Selection`, drafts).
mod body_search;
mod categories;
mod dialogs;
mod discord;
mod discord_fields;
mod discord_form;
mod discord_pane;
mod folder_picker;
mod lane_drag;
pub(in crate::core_client) mod learning;
mod plan_bar;
mod presses;
mod search;
mod sidebar;
mod skills;
mod tree;

pub use self::body_search::{
    BodyHit, Scope as SearchScope, SearchView, State as SearchState, Stop as SearchStop,
};
pub(in crate::core_client) use self::presses::PressView;
pub(in crate::core_client) use self::sidebar::{NarrowLine, NarrowSection, narrow_row_state};
pub use self::skills::ProjectSkills;
pub(in crate::core_client) use self::tree::{LaneGroup, RunIndex};

pub(crate) use self::tree::{RunState, run_state_of};
use super::{
    Availability, Feature, FeatureContext, FeatureError, FeatureId, FeatureReply, Navigation,
    Selection, Visibility,
};
use crate::core_client::cache::Cache;
use crate::core_client::discord_cards::{DiscordPostCard, is_candidate_id};
use std::collections::{BTreeMap, BTreeSet};
use workbench_protocol::{
    commands::{Command, CommandResult},
    events::UiEvent,
    handshake::Capability,
    ids::{OperationId, ProjectId, ThreadId},
    namespaces::{
        WorkspaceEvent, WorkspaceQuery, WorkspaceReply,
        settings::{
            DISCORD_POST_ID_CHOSEN, DiscordPostOutcome, ProjectDiscordStatus,
            ProjectRoleProfileView, SetProjectRoleProfile, SettingsCommand, SettingsOperationKind,
            SettingsOperationView, SettingsQuery, SettingsReply, SettingsResult,
        },
        workspace::{
            AllowedDirectoryAction, FamilyIdentity, FamilyView, ProjectAccessView, RegisterProject,
            RenameProject, RenameThread, SetFamilyArchived, SetFamilyPinned, SetProjectTrust,
            SetThreadSandboxReview, ThreadDetail, ThreadSandboxReview, TrustLevel,
            UpdateAllowedDirectory, WorkspaceCommand, WorkspaceRejection, WorkspaceResult,
        },
    },
    operation::OperationState,
    queries::{PageRequest, Query, QueryReply},
    views::ProjectSummary,
    wire::Revision,
};

fn family_identity(family: &FamilyView) -> FamilyIdentity {
    FamilyIdentity {
        key: family.key.clone(),
        membership_epoch: family.membership_epoch,
    }
}

/// How many detail queries may wait for an answer at once.
const DETAILS_IN_FLIGHT: usize = 16;

/// How many times a read the core refused as `Busy` (the shared sidebar is being saved)
/// is asked again by itself before the refusal is shown.
const MAX_BUSY_RETRIES: u8 = 5;

const THREAD_RENAME_FIELD: &str = "thread-rename";
const CATEGORY_NAME_FIELD: &str = "category-name";

struct ThreadRename {
    thread: String,
    original: String,
    text: String,
}

/// What the user asked for on a thread, to be sent once its revision is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    Rename(String),
    ModelChoice(workbench_protocol::commands::ModelChoice),
    Archive(bool),
    Pin(bool),
    /// Pin (`Some`) or release (`None`) a thread's own sandbox review. `seen` is the setting the
    /// person decided on; it is sent only while the newest detail still holds exactly that.
    SandboxReview {
        value: Option<workbench_protocol::namespaces::settings::SandboxEscalationFeature>,
        seen: Option<ThreadSandboxReview>,
    },
}

/// A page of a listing, and how often it was asked again after a `Busy` refusal.
#[derive(Debug, Clone, Default)]
struct Attempt {
    page: PageRequest,
    retries: u8,
}

/// The reads of the sidebar's document carry how often this very read was asked again
/// after a `Busy` refusal; a new read starts at 0.
#[derive(Debug, Clone)]
enum Inflight {
    Families(Attempt),
    Models(String, u64),
    Projects(Attempt, u64),
    Detail(String, u8),
    /// The review setting the next new thread of a project starts with.
    NewDefaults(String, u8),
    Skills(String, u64),
    Command {
        thread: String,
        model_choice: bool,
        /// The control whose press this command is.
        press: Option<presses::Sent>,
    },
    Access(String, u8),
    /// A project's role configuration, read for its dialog, with the generation it was asked in.
    RoleProfile(String, u64),
    TrustCommand(String),
    ProjectCommand(String),
    /// A settings operation that selects a project's role configuration; it ends with an event.
    RoleProfileCommand(String),
    Register,
    /// The thread search's request, with the epoch it was asked in.
    Search(u64),
    /// A read of the project layout: the number of the read, and how often it was asked again
    /// after a `Busy` refusal.
    Layout(u64, u8),
    /// The edit of the project layout; its end is the reply.
    LayoutCommand,
    /// A project's Discord status, with the generation it was asked in.
    Discord(String, u64),
    /// The Discord form's settings, read for the open dialog (with the editor's generation).
    DiscordSettings(String, u64),
    /// The keyring state of the open dialog's Discord token.
    DiscordCredential(String, u64),
    /// The settings read between the two saves of Resume replies, with the connection
    /// generation.
    /// A command of the Discord form; its end is an operation event.
    DiscordCommand {
        kind: discord_form::Kind,
        id: String,
    },
    /// The lookup of the operation of a command whose reply was lost.
    DiscordLookup {
        id: String,
    },
}

/// What the user asked for on a project's access, to be sent once its revision is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectIntent {
    Rename(String),
    AddDirectory {
        path: String,
        trust: TrustLevel,
    },
    RemoveDirectory(String),
    /// Select a role configuration for the project; `None` follows the user configuration.
    SelectRoleProfile(Option<String>),
}

/// The text the project forms hold between frames.
#[derive(Debug, Default)]
struct ProjectForms {
    register_name: String,
    /// The name a picked folder filled in, while the field still holds it: another pick may
    /// replace it, a name the person typed is never replaced.
    register_name_default: Option<String>,
    register_path: String,
    /// The folder chooser opened from the New project dialog, until it answers.
    choosing: folder_picker::Choosing,
    rename: String,
    directory: String,
    directory_approved: bool,
}

impl ProjectForms {
    /// A picked folder names the project after itself unless the person already chose a name.
    fn default_name_from(&mut self, folder: &std::path::Path) {
        let Some(name) = folder
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            return;
        };
        let untouched = self.register_name.trim().is_empty()
            || self.register_name_default.as_deref() == Some(self.register_name.as_str());
        if untouched {
            self.register_name.clone_from(&name);
            self.register_name_default = Some(name);
        }
    }
}

/// A request waiting to leave with the next frame.
#[derive(Debug, Clone)]
pub enum Outgoing {
    Command(u64, Command),
    Query(u64, Query),
}

/// What the sidebar knows about the core's answer; all of it disposable.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SidebarModel {
    pub families: BTreeMap<String, FamilyView>,
    pub details: BTreeMap<String, ThreadDetail>,
    /// Trust and allowed directories of the projects asked about.
    pub access: BTreeMap<String, ProjectAccessView>,
    /// The projects as last listed; until then the snapshot's are shown.
    pub projects: Option<Vec<ProjectSummary>>,
}

impl SidebarModel {
    /// The family of `thread`, once both its detail and the family list are known.
    pub fn family_of(&self, thread: &str) -> Option<&FamilyView> {
        let key = self.details.get(thread)?.family.as_ref()?;
        self.families.get(key.as_str())
    }

    #[cfg(test)]
    pub fn pinned(&self, thread: &str) -> bool {
        self.details.get(thread).is_some_and(|d| d.pinned)
    }

    /// The projects to show: the last listing, or the snapshot's before one arrived.
    pub fn project_list<'a>(&'a self, cache: &'a Cache) -> Vec<&'a ProjectSummary> {
        match &self.projects {
            Some(projects) => projects.iter().collect(),
            None => cache.projects.values().collect(),
        }
    }
}

/// How the sidebar is arranged in this window; never sent and kept across a reset.
#[derive(Debug, Default)]
struct SidebarView {
    collapsed_projects: BTreeSet<ProjectId>,
    /// The categories whose heading the person folded. Kept in the session file.
    collapsed_categories: BTreeSet<String>,
    hidden_projects: BTreeSet<ProjectId>,
    /// The threads whose children the person folded; the rest show theirs. Kept in the
    /// session file, so a restart does not unfold them.
    folded_threads: BTreeSet<String>,
    /// The threads whose lane list the person hid; the rest show theirs. Kept in the
    /// session file like the folds. How many lanes "See more" has shown is not kept.
    closed_lanes: BTreeSet<String>,
}

impl WorkspaceFeature {
    /// This window's layout preferences, independent of the current project listing.
    pub fn project_visibility(&self) -> (&BTreeSet<ProjectId>, &BTreeSet<ProjectId>) {
        (&self.view.collapsed_projects, &self.view.hidden_projects)
    }

    pub fn restore_project_visibility(
        &mut self,
        collapsed: BTreeSet<ProjectId>,
        hidden: BTreeSet<ProjectId>,
    ) {
        self.view.collapsed_projects = collapsed;
        self.view.hidden_projects = hidden;
    }

    pub fn project_hidden(&self, project: &ProjectId) -> bool {
        self.view.hidden_projects.contains(project)
    }

    /// The threads folded in the sidebar, for the session file.
    pub fn folded_threads(&self) -> Vec<String> {
        self.view.folded_threads.iter().cloned().collect()
    }

    /// Folds the threads the session file kept.
    pub fn restore_folded_threads(&mut self, threads: impl IntoIterator<Item = String>) {
        self.view.folded_threads = threads.into_iter().collect();
    }

    /// The threads whose lane list is hidden in the sidebar, for the session file.
    pub fn closed_lanes(&self) -> Vec<String> {
        self.view.closed_lanes.iter().cloned().collect()
    }

    /// Hides the lane lists the session file kept hidden.
    pub fn restore_closed_lanes(&mut self, threads: impl IntoIterator<Item = String>) {
        self.view.closed_lanes = threads.into_iter().collect();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Dialog {
    AddProject,
    Settings(ProjectId),
}

/// What a frame of the sidebar asked for, applied once it is drawn.
#[derive(Debug, Default)]
struct Requests {
    details: Vec<String>,
    navigations: Vec<Navigation>,
    asks: Vec<(String, Intent)>,
    trust: Vec<(String, TrustLevel)>,
    project: Vec<(String, ProjectIntent)>,
    register: Option<(String, String)>,
    lanes: Vec<super::lanes::LaneIntent>,
    /// The rows drawn while a lane is held, and what a release on each does.
    lane_slots: Vec<lane_drag::LaneDropSlot>,
    pull_requests: Vec<super::pull_requests::PullRequestIntent>,
    reminder_hover: Option<(ProjectId, ThreadId)>,
    /// The `(thread, root)` of each Done row drawn in sight.
    learning: Vec<(ThreadId, workbench_protocol::ids::RunId)>,
    /// What the Discord form asked for.
    discord: Vec<discord_form::Action>,
    /// Save was pressed this frame (applied after the draft is updated).
    discord_save: bool,
    /// A Config file link was pressed.
    config_file: bool,
    /// A project row's Discord badge was pressed: the Discord pane shows that project.
    discord_pane: Option<String>,
}

/// A project's role configuration as the dialog shows it. A project without an entry is still
/// being read, and its choice stays disabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RoleProfileState {
    Ready(ProjectRoleProfileView),
    /// The core could not show the project's file.
    Unavailable,
}

/// What the cards of the conversations were made from: the connection, and for each project the
/// revision of its status and whether a newer one was announced and is not read yet.
type CardsFrom = (u64, Vec<(String, u64, bool)>);

#[derive(Default)]
pub struct WorkspaceFeature {
    pub(in crate::core_client) reminders: crate::core_client::reminders::Model,
    model: SidebarModel,
    model_catalogs: BTreeMap<String, workbench_protocol::namespaces::settings::ProjectModelChoices>,
    model_catalog_generation: u64,
    /// What the next new thread of each project starts with (`None`: nothing), as last read.
    new_defaults: BTreeMap<
        String,
        Option<workbench_protocol::namespaces::settings::SandboxEscalationFeature>,
    >,
    /// Projects whose default could not be read since the core last said something changed.
    absent_defaults: BTreeSet<String>,
    skills: BTreeMap<String, ProjectSkills>,
    skills_generation: u64,
    detail_generation: u64,
    detail_generations: BTreeMap<u64, u64>,
    detail_reset_tag: u64,
    next_tag: u64,
    /// Which request each tag stands for. Kept across a reset: a reply to a
    /// request sent before it is still delivered.
    inflight: BTreeMap<u64, Inflight>,
    intents: BTreeMap<String, Intent>,
    /// The pressed controls of threads that the core has not settled. Kept across a reset.
    presses: presses::Presses,
    trust_intents: BTreeMap<String, TrustLevel>,
    project_intents: BTreeMap<String, ProjectIntent>,
    /// The role configuration operations sent and not yet ended, by operation id, with the
    /// project each is for.
    role_profile_ops: BTreeMap<String, String>,
    /// Operations whose end arrived before the reply that names them.
    role_profile_ended: BTreeMap<String, SettingsOperationView>,
    /// What the core said about each project's role configuration. Only the project whose
    /// dialog is open is asked for; an entry is dropped when the dialog opens and whenever a
    /// settings change could alter the candidates, so the dialog never shows a stale list.
    role_profiles: BTreeMap<String, RoleProfileState>,
    role_profile_generation: u64,
    /// The project whose dialog the role configuration was last asked for.
    role_profile_shown: Option<String>,
    /// What the core said about each project's Discord binding on this connection. One shared
    /// view feeds the project row, the intake thread row and the settings card.
    discord: BTreeMap<String, discord::DiscordState>,
    /// The highest revision a change notice named, per project, on this connection.
    discord_noticed: BTreeMap<String, u64>,
    /// Bumped by a reset: an answer asked on an earlier connection is dropped, and its
    /// revision is never compared with one of this connection.
    discord_generation: u64,
    /// The statuses the cards of the conversations were last made from: the connection and the
    /// revision of each project's. Nothing is made again while they are the same.
    discord_cards_from: Option<CardsFrom>,
    /// The Discord form of the open settings dialog.
    discord_form: discord_form::Editor,
    /// The Discord pane: the project it shows and the stop it asks about.
    discord_pane: discord_pane::Pane,
    forms: ProjectForms,
    /// The project just registered, whose new chat is opened once the sidebar lists it.
    open_new_chat: Option<ProjectId>,
    host: folder_picker::Host,
    /// What the last project operation did, once the core said it was applied.
    confirmation: Option<String>,
    outbox: Vec<Outgoing>,
    /// The core says something changed (or nothing was read yet).
    stale: bool,
    refreshing: bool,
    notice: Option<String>,
    /// The thread whose title is being edited, and the text typed so far.
    renaming: Option<ThreadRename>,
    /// The rename field takes the keyboard focus when it next appears.
    focus_rename: bool,
    /// The pages of the family list read so far, until the last one arrives.
    family_pages: Vec<FamilyView>,
    /// The pages of the project list read so far, until the last one arrives.
    project_pages: Vec<ProjectSummary>,
    project_list_generation: u64,
    listing_projects: bool,
    view: SidebarView,
    /// The core's layout of the project list and the edit of it that may be on its way.
    layout: categories::state::LayoutState,
    dialog: Option<Dialog>,
    /// Threads whose run ended while another thread was shown, until they are opened.
    unread: BTreeSet<String>,
    /// What the runs of each cached thread made of it at the last pass, to see a run end.
    last_state: BTreeMap<String, RunState>,
    /// Threads with a working run at the last pass, to refuse archiving their family.
    working: BTreeSet<String>,
    working_families: BTreeSet<ThreadId>,
    /// Details and accesses that may be out of date. They stay shown until the fresh
    /// one replaces them, but nothing is decided on them.
    refetch_details: BTreeSet<String>,
    /// Detached lanes whose detail was read again for the summary revision stored here: the
    /// detail named another family than the lane itself, so it predates the detach.
    detached_reread: BTreeMap<String, Revision>,
    /// Only model saves wait for their readback before the composer can send.
    /// A background refresh of the same detail does not block sending.
    refetch_model_choices: BTreeSet<String>,
    /// Threads the core answered NotFound for since its last change. They are not asked
    /// for again until the core reports a change or the snapshot is replaced, so they cannot
    /// keep the detail queries at their cap every pass.
    absent_details: BTreeSet<String>,
    refetch_access: BTreeSet<String>,
    /// Projects whose access stayed `Busy` through every retry. Like `absent_details`, they
    /// are not asked for again by a pass of the sidebar until the core reports a change,
    /// the snapshot is replaced, or the person asks for something on the project.
    absent_access: BTreeSet<String>,
    /// What the lanes feature can offer in a lane thread's menu; `None` while it cannot.
    lane_menu: Option<super::lanes::LaneMenu>,
    /// What the pull requests feature shows in the rows and menus; `None` while it cannot.
    pull_request_menu: Option<super::pull_requests::PullRequestMenu>,
    /// What the Ctrl+K thread search found in the core's thread bodies.
    search: body_search::BodySearch,
    /// Whether the learning of the Done rows on screen failed.
    learning: learning::Learning,
}

impl WorkspaceFeature {
    pub(super) fn set_lane_menu(&mut self, menu: Option<super::lanes::LaneMenu>) {
        self.lane_menu = menu;
    }

    pub(super) fn set_pull_request_menu(
        &mut self,
        menu: Option<super::pull_requests::PullRequestMenu>,
    ) {
        self.pull_request_menu = menu;
    }

    /// The core says the execution of `thread` (its goal, ledger or learning jobs) changed.
    pub(super) fn learning_changed(&mut self, thread: &ThreadId) {
        self.learning.changed(thread);
    }

    pub fn model(&self) -> &SidebarModel {
        &self.model
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// The outcome of the last project operation, when the core applied it.
    pub fn confirmation(&self) -> Option<&str> {
        self.confirmation.as_deref()
    }

    fn open_new_chat_once_listed(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(project) = &self.open_new_chat else {
            return;
        };
        if self
            .model
            .project_list(ctx.cache())
            .iter()
            .any(|listed| &listed.id == project)
        {
            ctx.navigate(Navigation::NewConversation(project.clone()));
            self.open_new_chat = None;
        }
    }

    /// The user asked to register the directory `path` as a project named `name`. A leading
    /// `~` is the home directory; the core canonicalises the path and refuses one it does not
    /// accept, nothing else is guessed here.
    pub fn register_project(&mut self, name: &str, path: &str) {
        self.notice = None;
        self.confirmation = None;
        let (name, path) = (name.trim(), path.trim());
        if name.is_empty() || path.is_empty() {
            self.notice = Some("the project needs a name and a directory".into());
            return;
        }
        let tag = self.tag(Inflight::Register);
        self.outbox.push(Outgoing::Command(
            tag,
            Command::Workspace(WorkspaceCommand::RegisterProject(RegisterProject {
                name: name.to_owned(),
                path: folder_picker::expand_home(path, self.host.home.as_deref()),
            })),
        ));
    }

    /// The user asked for `intent` on `project`; it is sent with the revision the core
    /// reports for the project's access, never with one guessed here.
    pub fn ask_project(&mut self, project: &str, intent: ProjectIntent) {
        self.notice = None;
        self.confirmation = None;
        if let ProjectIntent::SelectRoleProfile(profile) = intent {
            self.send_role_profile(project, profile);
            return;
        }
        self.absent_access.remove(project);
        self.project_intents.insert(project.to_owned(), intent);
        if self.current_access(project) {
            self.send_project_intent(project);
        } else {
            self.want_access(project);
        }
    }

    fn send_project_intent(&mut self, project: &str) {
        let (Some(intent), Some(access)) = (
            self.project_intents.remove(project),
            self.model.access.get(project).cloned(),
        ) else {
            return;
        };
        let command = match intent {
            ProjectIntent::Rename(name) => WorkspaceCommand::RenameProject(RenameProject {
                project: access.project,
                name,
                expected_revision: access.revision,
            }),
            ProjectIntent::AddDirectory { path, trust } => {
                WorkspaceCommand::UpdateAllowedDirectory(UpdateAllowedDirectory {
                    project: access.project,
                    action: AllowedDirectoryAction::Add { path, trust },
                    expected_revision: access.revision,
                })
            }
            ProjectIntent::RemoveDirectory(path) => {
                WorkspaceCommand::UpdateAllowedDirectory(UpdateAllowedDirectory {
                    project: access.project,
                    action: AllowedDirectoryAction::Remove { path },
                    expected_revision: access.revision,
                })
            }
            ProjectIntent::SelectRoleProfile(_) => return,
        };
        let tag = self.tag(Inflight::ProjectCommand(project.to_owned()));
        self.outbox
            .push(Outgoing::Command(tag, Command::Workspace(command)));
    }

    /// The selection is a settings operation: it quotes the revision of the project's file the
    /// dialog was shown with, and ends with an event.
    fn send_role_profile(&mut self, project: &str, profile: Option<String>) {
        let (Some(RoleProfileState::Ready(view)), Ok(id)) =
            (self.role_profiles.get(project), ProjectId::new(project))
        else {
            self.notice = Some("the project's role configuration cannot be read".into());
            return;
        };
        let revision = view.revision.clone();
        let Ok(operation_id) =
            OperationId::new(format!("gui-project-role-{}", uuid::Uuid::new_v4()))
        else {
            return;
        };
        let tag = self.tag(Inflight::RoleProfileCommand(project.to_owned()));
        self.outbox.push(Outgoing::Command(
            tag,
            Command::Settings(SettingsCommand::SetProjectRoleProfile(
                SetProjectRoleProfile {
                    operation_id,
                    project: id,
                    profile,
                    expected_project_config_revision: revision,
                },
            )),
        ));
    }

    /// Whether a role configuration for `project` is on its way or waiting for its end.
    pub(super) fn role_profile_busy(&self, project: &str) -> bool {
        self.role_profile_ops.values().any(|p| p == project)
            || self
                .inflight
                .values()
                .any(|f| matches!(f, Inflight::RoleProfileCommand(p) if p == project))
    }

    /// What the dialog of `project` shows for its role configuration: `None` while the core's
    /// answer is awaited.
    pub(super) fn role_profile_state(&self, project: &str) -> Option<&RoleProfileState> {
        self.role_profiles.get(project)
    }

    /// Drops what was learned about the projects' role configurations; the open dialog reads
    /// its project again at once. Answers asked before are ignored.
    pub(super) fn invalidate_role_profiles(&mut self) {
        self.role_profiles.clear();
        self.role_profile_generation += 1;
    }

    /// What the core said about the project's Discord binding, if it has said anything yet.
    #[cfg(test)]
    pub(super) fn discord_state(&self, project: &str) -> Option<&discord::DiscordState> {
        self.discord.get(project)
    }

    fn discord_asked(&self, project: &str) -> bool {
        let generation = self.discord_generation;
        self.inflight
            .values()
            .any(|f| matches!(f, Inflight::Discord(p, g) if p == project && *g == generation))
    }

    fn ask_discord(&mut self, project: &str) {
        let Ok(id) = ProjectId::new(project) else {
            return;
        };
        let tag = self.tag(Inflight::Discord(
            project.to_owned(),
            self.discord_generation,
        ));
        self.outbox.push(Outgoing::Query(
            tag,
            Query::Settings(SettingsQuery::GetProjectDiscordStatus { project: id }),
        ));
    }

    /// Reads the status of a project the view has nothing for yet. Called each frame; it
    /// sends nothing while an answer is awaited or already here, so a pass of the sidebar
    /// never asks twice.
    fn want_discord(&mut self, project: &str) {
        if !self.discord.contains_key(project) && !self.discord_asked(project) {
            self.ask_discord(project);
        }
    }

    /// The settings dialog opening is the person asking again for a status that could not be
    /// read.
    fn reread_unavailable_discord(&mut self, project: &str) {
        if matches!(
            self.discord.get(project),
            Some(discord::DiscordState::Unavailable)
        ) {
            self.discord.remove(project);
        }
    }

    /// The core said a project's Discord status may have changed.
    pub(super) fn discord_changed(&mut self, project: &str, revision: u64) {
        let noticed = self.discord_noticed.entry(project.to_owned()).or_default();
        *noticed = (*noticed).max(revision);
        match self.discord.get(project) {
            // Not read yet: the first read sees the change.
            None => {}
            Some(discord::DiscordState::Unavailable) => {
                self.discord.remove(project);
            }
            Some(discord::DiscordState::Ready {
                revision: shown, ..
            }) if *shown < revision && !self.discord_asked(project) => {
                self.ask_discord(project);
            }
            Some(discord::DiscordState::Ready { .. }) => {}
        }
    }

    /// Hands the conversations the posts of the projects' Discord statuses that were handed on to
    /// them, as the owner's screen names them (P5 mock, the "Discord post" row). A project whose
    /// status is not here (not asked yet, unavailable, another connection) hands none: a post not
    /// found is not drawn as a row. Neither is one of a project whose newer status was announced and
    /// not read yet: what it said (a name, a place, a post whose author was blocked since) is not
    /// drawn until the answer is here.
    fn sync_discord_cards(&mut self, cache: &Cache) {
        let from = (
            self.discord_generation,
            self.discord
                .iter()
                .map(|(project, state)| match state {
                    discord::DiscordState::Ready { revision, .. } => (
                        project.clone(),
                        *revision,
                        self.discord_noticed
                            .get(project)
                            .is_some_and(|n| n > revision),
                    ),
                    discord::DiscordState::Unavailable => (project.clone(), u64::MAX, true),
                })
                .collect::<Vec<_>>(),
        );
        if self.discord_cards_from.as_ref() == Some(&from) {
            return;
        }
        let mut cards = BTreeMap::new();
        for (project, state) in &self.discord {
            if self
                .discord_noticed
                .get(project)
                .is_some_and(|noticed| matches!(state, discord::DiscordState::Ready { revision, .. } if noticed > revision))
            {
                continue;
            }
            let discord::DiscordState::Ready {
                status:
                    workbench_protocol::namespaces::settings::DiscordBindingStatus::Binding(view),
                ..
            } = state
            else {
                continue;
            };
            let Some(lead) = view.lead_thread.as_deref() else {
                continue;
            };
            for post in &view.posts {
                // Only a post the core marked as handed to this conversation is one of it: a bare
                // candidate ID is what an older core wrote, which never checked the conversation.
                let Some(candidate) = post
                    .post_id
                    .strip_prefix(DISCORD_POST_ID_CHOSEN)
                    .filter(|candidate| is_candidate_id(candidate))
                else {
                    continue;
                };
                cards.insert(
                    candidate.to_owned(),
                    DiscordPostCard {
                        conversation: lead.to_owned(),
                        intake: view.intake_thread.clone(),
                        place: discord::post_place(post),
                        author: post.author_name.clone(),
                        outcome: post.outcome.unwrap_or(DiscordPostOutcome::Waiting),
                    },
                );
            }
        }
        cache.discord_cards.replace(cards);
        self.discord_cards_from = Some(from);
    }

    fn discord_answered(
        &mut self,
        project: &str,
        generation: u64,
        answer: Option<ProjectDiscordStatus>,
    ) {
        if generation != self.discord_generation {
            return;
        }
        let Some(answer) = answer.filter(|a| a.project.as_str() == project) else {
            self.discord
                .insert(project.to_owned(), discord::DiscordState::Unavailable);
            return;
        };
        let newer = match self.discord.get(project) {
            Some(discord::DiscordState::Ready { revision, .. }) => answer.revision >= *revision,
            _ => true,
        };
        let revision = answer.revision;
        if newer {
            self.discord.insert(
                project.to_owned(),
                discord::DiscordState::Ready {
                    revision,
                    status: answer.binding_status,
                },
            );
        }
        // A change was named while this answer was on its way: read once more.
        let shown = match self.discord.get(project) {
            Some(discord::DiscordState::Ready { revision, .. }) => *revision,
            _ => 0,
        };
        if self
            .discord_noticed
            .get(project)
            .is_some_and(|n| *n > shown)
            && !self.discord_asked(project)
        {
            self.ask_discord(project);
        }
    }

    /// Asks for the role configuration of the project whose dialog is open. The dialog opening
    /// is the person asking again, so what an earlier opening read is not reused. Called each
    /// frame; it sends nothing while the answer is awaited or already here.
    fn ensure_role_profile(&mut self) {
        let open = match &self.dialog {
            Some(Dialog::Settings(project)) => Some(project.as_str().to_owned()),
            _ => None,
        };
        if open != self.role_profile_shown {
            if let Some(project) = &open {
                self.role_profiles.remove(project);
                self.role_profile_generation += 1;
                self.reread_unavailable_discord(project);
            }
            self.role_profile_shown = open.clone();
        }
        let Some(project) = open else {
            return;
        };
        let generation = self.role_profile_generation;
        if self.role_profiles.contains_key(&project)
            || self.inflight.values().any(
                |f| matches!(f, Inflight::RoleProfile(p, g) if *p == project && *g == generation),
            )
        {
            return;
        }
        let Ok(id) = ProjectId::new(&project) else {
            return;
        };
        let tag = self.tag(Inflight::RoleProfile(project, generation));
        self.outbox.push(Outgoing::Query(
            tag,
            Query::Settings(SettingsQuery::GetProjectRoleProfile { project: id }),
        ));
    }

    /// An operation of the settings namespace ended. One that selects a project's role
    /// configuration ends what the dialog waits for: the project is read again, and the model
    /// choices of the project follow what new runs will use.
    pub(super) fn role_profile_ended(&mut self, operation: &SettingsOperationView) {
        if operation.kind != SettingsOperationKind::SetProjectRoleProfile {
            return;
        }
        let id = operation.operation.operation_id.as_str().to_owned();
        let Some(project) = self.role_profile_ops.remove(&id) else {
            // Its reply has not arrived; the reply takes it from here.
            if self.role_profile_ended.len() < 16 {
                self.role_profile_ended.insert(id, operation.clone());
            }
            return;
        };
        match &operation.operation.state {
            OperationState::Ready => {
                self.confirmation = Some("the role configuration was saved".into());
                self.invalidate_model_catalogs();
            }
            _ => {
                self.notice = Some(
                    operation
                        .message
                        .clone()
                        .unwrap_or_else(|| "the role configuration could not be saved".into()),
                );
            }
        }
        self.role_profiles.remove(&project);
        self.role_profile_generation += 1;
    }

    /// Whether the sidebar is waiting for an answer of the core.
    pub fn settled(&self) -> bool {
        !self.stale && self.inflight.is_empty() && self.outbox.is_empty()
    }

    pub fn model_catalog(
        &self,
        project: &str,
    ) -> Option<&workbench_protocol::namespaces::settings::ProjectModelChoices> {
        self.model_catalogs.get(project)
    }

    /// Forget the model catalogs: the applied settings changed. `Features`
    /// calls this for the settings events (the feature only receives its own
    /// namespace). Answers of requests sent earlier are dropped by generation.
    pub(super) fn invalidate_model_catalogs(&mut self) {
        self.model_catalogs.clear();
        self.model_catalog_generation += 1;
        self.new_defaults.clear();
        self.absent_defaults.clear();
    }

    /// A sandbox review choice of `thread` waits for its detail or for the core's answer.
    pub fn review_pending(&self, thread: &str) -> bool {
        matches!(self.intents.get(thread), Some(Intent::SandboxReview { .. }))
            || self
                .inflight
                .values()
                .any(|i| matches!(i, Inflight::Command { thread: t, .. } if t == thread))
    }

    /// What the model picker of `thread` shows of its press.
    pub(in crate::core_client) fn model_press(&self, thread: &str) -> PressView {
        self.presses.view(thread, presses::Control::Model)
    }

    /// What the next ordinary new thread of `project` starts with, once the core said: the
    /// outer `None` is "not read yet", which is not "nothing".
    pub fn new_thread_default(
        &self,
        project: &str,
    ) -> Option<Option<workbench_protocol::namespaces::settings::SandboxEscalationFeature>> {
        self.new_defaults.get(project).copied()
    }

    fn ask_new_defaults(&mut self, project: &str) {
        self.ask_new_defaults_again(project, 0);
    }

    fn ask_new_defaults_again(&mut self, project: &str, retries: u8) {
        if self.absent_defaults.contains(project)
            || self
                .inflight
                .values()
                .any(|f| matches!(f, Inflight::NewDefaults(p, _) if p == project))
        {
            return;
        }
        let Ok(id) = ProjectId::new(project) else {
            return;
        };
        let tag = self.tag(Inflight::NewDefaults(project.to_owned(), retries));
        self.outbox.push(Outgoing::Query(
            tag,
            Query::Workspace(WorkspaceQuery::GetNewThreadDefaults(
                workbench_protocol::namespaces::workspace::ProjectTarget { project: id },
            )),
        ));
    }

    pub fn model_choice_pending(&self, thread: &str) -> bool {
        matches!(self.intents.get(thread), Some(Intent::ModelChoice(_)))
            || self.inflight.values().any(|i| {
                matches!(i, Inflight::Command { thread: t, model_choice: true, .. } if t == thread)
            })
            || self.refetch_model_choices.contains(thread)
    }

    fn want_model_catalog(&mut self, project: &workbench_protocol::ids::ProjectId) {
        if self.model_catalogs.contains_key(project.as_str()) || self.inflight.values().any(|i| matches!(i, Inflight::Models(p, g) if p == project.as_str() && *g == self.model_catalog_generation)) { return; }
        let tag = self.tag(Inflight::Models(
            project.to_string(),
            self.model_catalog_generation,
        ));
        self.outbox.push(Outgoing::Query(
            tag,
            Query::Settings(
                workbench_protocol::namespaces::settings::SettingsQuery::ModelChoices {
                    project: project.clone(),
                },
            ),
        ));
    }

    fn tag(&mut self, what: Inflight) -> u64 {
        self.next_tag += 1;
        if matches!(what, Inflight::Detail(..)) {
            self.detail_generations
                .insert(self.next_tag, self.detail_generation);
        }
        self.inflight.insert(self.next_tag, what);
        self.next_tag
    }

    /// Puts the families of the fixture in the model, for the tests that archive a thread without
    /// the full listing that real use waits for.
    #[cfg(test)]
    pub(in crate::core_client) fn set_families_for_test(&mut self, families: Vec<FamilyView>) {
        self.model.families = families
            .into_iter()
            .map(|f| (f.key.to_string(), f))
            .collect();
    }

    /// Opens the add-project dialog, for the tests of where it may not show.
    #[cfg(test)]
    pub(in crate::core_client) fn open_add_project_for_test(&mut self) {
        self.dialog = Some(Dialog::AddProject);
    }

    /// A change decided on the cut that is being replaced is not recorded.
    pub fn not_sent_while_syncing(&mut self) {
        self.notice = Some(crate::core_client::NOT_SENT_SYNCING.into());
    }

    /// The user asked for `intent` on `thread`. It is sent with the revision
    /// the core reports, never with one guessed here.
    pub fn ask(&mut self, thread: &str, intent: Intent) {
        self.notice = None;
        self.absent_details.remove(thread);
        self.presses.press(thread, &intent);
        let control = presses::Presses::control(&intent);
        // One change of a thread waits for its detail at a time: the one it replaces is told.
        if let Some(replaced) = self.intents.insert(thread.to_owned(), intent)
            && let Some(replaced) = presses::Presses::control(&replaced)
            && Some(replaced) != control
        {
            self.presses.not_sent(thread, replaced, None);
        }
        if self.current_detail(thread) {
            self.send_intent(thread);
        } else {
            self.want_detail(thread);
        }
    }

    /// The user asked for `trust` on `project`; it is sent with the revision
    /// the core reports for the project's access.
    pub fn ask_trust(&mut self, project: &str, trust: TrustLevel) {
        self.notice = None;
        self.absent_access.remove(project);
        self.trust_intents.insert(project.to_owned(), trust);
        if self.current_access(project) {
            self.send_trust(project);
        } else {
            self.want_access(project);
        }
    }

    /// The detail of `thread` is read and not out of date.
    fn current_detail(&self, thread: &str) -> bool {
        self.model.details.contains_key(thread) && !self.refetch_details.contains(thread)
    }

    /// The access of `project` is read and not out of date.
    fn current_access(&self, project: &str) -> bool {
        self.model.access.contains_key(project) && !self.refetch_access.contains(project)
    }

    /// Asks the core for the access of `project` unless that is already on its way.
    pub fn want_access(&mut self, project: &str) {
        self.ask_access(project, 0);
    }

    fn ask_access(&mut self, project: &str, retries: u8) {
        if self.current_access(project)
            || self
                .inflight
                .values()
                .any(|f| matches!(f, Inflight::Access(p, _) if p == project))
        {
            return;
        }
        let Ok(id) = workbench_protocol::ids::ProjectId::new(project) else {
            return;
        };
        let tag = self.tag(Inflight::Access(project.to_owned(), retries));
        self.outbox.push(Outgoing::Query(
            tag,
            Query::Workspace(WorkspaceQuery::GetProjectAccess(
                workbench_protocol::namespaces::workspace::ProjectTarget { project: id },
            )),
        ));
    }

    fn send_trust(&mut self, project: &str) {
        let (Some(trust), Some(access)) = (
            self.trust_intents.remove(project),
            self.model.access.get(project).cloned(),
        ) else {
            return;
        };
        let tag = self.tag(Inflight::TrustCommand(project.to_owned()));
        self.outbox.push(Outgoing::Command(
            tag,
            Command::Workspace(WorkspaceCommand::SetProjectTrust(SetProjectTrust {
                project: access.project,
                trust,
                expected_revision: access.revision,
            })),
        ));
    }

    /// Asks for the details of `thread` unless they are known or on their way.
    pub fn want_detail(&mut self, thread: &str) {
        self.ask_detail(thread, DETAILS_IN_FLIGHT);
    }

    /// The selection's project access and thread detail are asked for first, so the
    /// local panes and the conversation's root never queue behind other threads.
    pub fn want_selection(&mut self, selection: &Selection, cache: &Cache) {
        if let Some(project) = &selection.project {
            if !self.absent_access.contains(project.as_str()) {
                self.want_access(project.as_str());
            }
            self.want_model_catalog(project);
            self.want_skills(project);
            if !self.new_defaults.contains_key(project.as_str()) {
                self.ask_new_defaults(project.as_str());
            }
        }
        if let Some(thread) = &selection.thread
            && cache.threads.contains_key(thread.as_str())
        {
            // One above the cap: the other threads' queries never hold this one back.
            self.ask_detail(thread.as_str(), DETAILS_IN_FLIGHT + 1);
        }
    }

    /// Asks for the details of `thread` while fewer than `cap` detail queries wait, and
    /// says whether it asked.
    fn ask_detail(&mut self, thread: &str, cap: usize) -> bool {
        self.ask_detail_again(thread, cap, 0)
    }

    fn ask_detail_again(&mut self, thread: &str, cap: usize, retries: u8) -> bool {
        let waiting = self
            .inflight
            .values()
            .filter(|f| matches!(f, Inflight::Detail(..)))
            .count();
        let known = self
            .inflight
            .values()
            .any(|f| matches!(f, Inflight::Detail(t, _) if t == thread));
        if known
            || waiting >= cap
            || self.absent_details.contains(thread)
            || self.current_detail(thread)
        {
            return false;
        }
        let Ok(id) = ThreadId::new(thread) else {
            return false;
        };
        let tag = self.tag(Inflight::Detail(thread.to_owned(), retries));
        self.outbox.push(Outgoing::Query(
            tag,
            Query::Workspace(WorkspaceQuery::GetThreadDetail(
                workbench_protocol::commands::ThreadTarget { thread: id },
            )),
        ));
        true
    }

    fn send_intent(&mut self, thread: &str) {
        // The intent stays until the detail it is decided on is known.
        let Some(detail) = self.model.details.get(thread).cloned() else {
            return;
        };
        let Some(intent) = self.intents.remove(thread) else {
            return;
        };
        let model_choice = matches!(intent, Intent::ModelChoice(_));
        let control = presses::Presses::control(&intent);
        let command = match intent {
            Intent::SandboxReview { value, seen } => {
                // Decided on what the dialog showed. A newest detail that holds anything else
                // (changed in another window, or by the creation of a lane) is not overwritten:
                // the person is asked to choose again. The revision itself may have moved on for
                // an unrelated reason (a title), and is then simply the newest one.
                if detail.sandbox_review != seen {
                    self.notice = Some(
                        "The sandbox review of this thread changed elsewhere. Open the shield and choose again."
                            .into(),
                    );
                    self.refresh_after_thread_command(thread, false);
                    return;
                }
                WorkspaceCommand::SetThreadSandboxReview(SetThreadSandboxReview {
                    thread: detail.thread.clone(),
                    expected_revision: detail.revision,
                    value,
                })
            }
            Intent::ModelChoice(choice) => WorkspaceCommand::SetThreadModelChoice(
                workbench_protocol::namespaces::workspace::SetThreadModelChoice {
                    thread: detail.thread.clone(),
                    choice,
                    expected_revision: detail.revision,
                },
            ),
            Intent::Rename(title) => WorkspaceCommand::RenameThread(RenameThread {
                thread: detail.thread.clone(),
                title,
                expected_revision: detail.revision,
            }),
            Intent::Archive(archived) => {
                let Some(family) = self.model.family_of(thread) else {
                    self.intents
                        .insert(thread.to_owned(), Intent::Archive(archived));
                    self.stale = true;
                    return;
                };
                // The same guards as the row's Archive button, on the newest detail: a
                // pinned family or one with a working run is not archived. As in the
                // embedded workbench, such a click is ignored. Restoring is always safe.
                if archived && (detail.pinned || family.pinned || self.family_works(thread, family))
                {
                    self.presses.not_sent(
                        thread,
                        presses::Control::Archive,
                        Some("the thread is pinned or has a working run"),
                    );
                    return;
                }
                WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
                    thread: detail.thread.clone(),
                    archived,
                    expected_family: family_identity(family),
                    expected_revision: family.archive_revision,
                })
            }
            Intent::Pin(pinned) => {
                let Some(family) = self.model.family_of(thread) else {
                    self.intents.insert(thread.to_owned(), Intent::Pin(pinned));
                    self.stale = true;
                    return;
                };
                WorkspaceCommand::SetFamilyPinned(SetFamilyPinned {
                    thread: detail.thread.clone(),
                    pinned,
                    expected_family: family_identity(family),
                    expected_revision: family.pin_revision,
                })
            }
        };
        let press = control.and_then(|control| self.presses.send(thread, control));
        let tag = self.tag(Inflight::Command {
            thread: thread.to_owned(),
            model_choice,
            press,
        });
        self.outbox
            .push(Outgoing::Command(tag, Command::Workspace(command)));
    }

    fn refresh_after_thread_command(&mut self, thread: &str, model_choice: bool) {
        self.refetch_details.insert(thread.to_owned());
        if model_choice {
            self.refetch_model_choices.insert(thread.to_owned());
        }
        self.want_detail(thread);
        self.stale = true;
    }

    /// Whether `thread` or a member of `family` had a working run at the last pass.
    fn family_works(&self, thread: &str, family: &FamilyView) -> bool {
        self.working.contains(thread) || self.working_families.contains(&family.key)
    }

    /// Reads the detail and the family list again of a lane that was detached after its detail
    /// was read. A managed lane is a member of its lead's family; once detached it is a family
    /// of its own (ADR 0044 §10). Nothing but a workspace change refreshes a detail, so a
    /// detail that still names the lead's family keeps the row waiting on the lead's runs, and
    /// Archive stays hidden or is refused. The summary carries the detach (no lead), so it is
    /// the cue. Once per summary revision: a lane whose family the core really keeps elsewhere
    /// is not read again and again.
    fn reread_detached_lanes(&mut self, cache: &Cache) {
        for (id, summary) in &cache.threads {
            if !summary.lane || summary.lead_thread.is_some() {
                continue;
            }
            let Some(detail) = self.model.details.get(id) else {
                continue;
            };
            let in_flight = self
                .inflight
                .values()
                .any(|f| matches!(f, Inflight::Detail(t, _) if t == id));
            if detail.family.as_ref().is_none_or(|f| f.as_str() == id)
                || in_flight
                || self.detached_reread.get(id) == Some(&summary.revision)
            {
                continue;
            }
            self.refetch_details.insert(id.clone());
            // With no background sweep, queue this specific reread. If the
            // detail slots are full, don't consume this revision yet.
            if self.ask_detail(id, DETAILS_IN_FLIGHT) {
                self.detached_reread.insert(id.clone(), summary.revision);
                self.stale = true;
            }
        }
    }

    /// Asks for the family list again when the core said something changed.
    pub fn refresh_if_stale(&mut self) {
        if !self.stale || self.refreshing || self.listing_projects {
            return;
        }
        self.stale = false;
        self.refreshing = true;
        self.listing_projects = true;
        self.family_pages.clear();
        self.project_pages.clear();
        self.request_families(PageRequest::default());
        self.request_projects(PageRequest::default());
    }

    fn request_projects(&mut self, page: PageRequest) {
        self.request_projects_again(Attempt { page, retries: 0 });
    }

    fn request_projects_again(&mut self, attempt: Attempt) {
        let page = attempt.page.clone();
        let tag = self.tag(Inflight::Projects(attempt, self.project_list_generation));
        self.outbox.push(Outgoing::Query(
            tag,
            Query::Workspace(WorkspaceQuery::ListProjects(page)),
        ));
    }

    /// Notes which threads stopped running while another one was shown, as the
    /// embedded workbench does: a run that finished, failed or waits for the user is
    /// unread, a cancelled one is not. A thread that runs again, or is gone from the
    /// projection, is not unread any more.
    fn observe_threads(&mut self, cache: &Cache, selection: &Selection) {
        let selected = selection.thread.as_ref().map(ThreadId::as_str);
        let runs = tree::RunIndex::new(cache);
        self.working = runs
            .working_threads()
            .iter()
            .map(|&id| id.to_owned())
            .collect();
        self.working_families = self
            .working
            .iter()
            .filter_map(|id| cache.threads.get(id)?.tree.as_ref()?.family.clone())
            .collect();
        for id in cache.threads.keys() {
            let state = runs.run_state(id);
            let before = self.last_state.insert(id.clone(), state);
            match state {
                RunState::Running => {
                    self.unread.remove(id);
                }
                RunState::Settled | RunState::Failed
                    if before == Some(RunState::Running) && selected != Some(id.as_str()) =>
                {
                    self.unread.insert(id.clone());
                }
                _ => {}
            }
        }
        self.last_state
            .retain(|id, _| cache.threads.contains_key(id));
        self.unread.retain(|id| cache.threads.contains_key(id));
    }

    /// Threads whose finished work was not opened yet.
    pub fn unread(&self) -> &BTreeSet<String> {
        &self.unread
    }

    fn request_families(&mut self, page: PageRequest) {
        self.request_families_again(Attempt { page, retries: 0 });
    }

    fn request_families_again(&mut self, attempt: Attempt) {
        let page = attempt.page.clone();
        let tag = self.tag(Inflight::Families(attempt));
        self.outbox.push(Outgoing::Query(
            tag,
            Query::Workspace(WorkspaceQuery::ListFamilies(page)),
        ));
    }

    /// What is waiting to be sent, in order.
    pub fn take_outbox(&mut self) -> Vec<Outgoing> {
        std::mem::take(&mut self.outbox)
    }

    fn on_reply(&mut self, tag: u64, reply: FeatureReply) {
        let Some(what) = self.inflight.remove(&tag) else {
            self.resolved_reply(tag, reply);
            return;
        };
        if matches!(what, Inflight::Detail(..))
            && self
                .detail_generations
                .remove(&tag)
                .is_some_and(|generation| generation != self.detail_generation)
        {
            if let Inflight::Detail(thread, _) = &what
                && (self.intents.contains_key(thread) || self.presses.to_read().contains(thread))
            {
                self.want_detail(thread);
            }
            return;
        }
        if let Inflight::Projects(_, generation) = &what
            && *generation != self.project_list_generation
        {
            return;
        }
        if let Inflight::Skills(project, generation) = what {
            self.skills_answered(project, generation, reply);
            return;
        }
        if let Inflight::Search(epoch) = what {
            self.on_search_reply(epoch, reply);
            return;
        }
        if self.discord_form_reply(&what, &reply) {
            return;
        }
        match (what, reply) {
            (
                Inflight::Discord(project, generation),
                FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProjectDiscordStatus(
                    answer,
                )))),
            ) => self.discord_answered(&project, generation, Some(answer)),
            (
                Inflight::RoleProfile(project, generation),
                FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProjectRoleProfile(
                    answer,
                )))),
            ) => {
                if generation == self.role_profile_generation && answer.project.as_str() == project
                {
                    let state = answer
                        .view
                        .map_or(RoleProfileState::Unavailable, RoleProfileState::Ready);
                    self.role_profiles.insert(project, state);
                }
            }
            (
                Inflight::Models(project, generation),
                FeatureReply::Query(Ok(QueryReply::Settings(
                    workbench_protocol::namespaces::settings::SettingsReply::ModelChoices(catalog),
                ))),
            ) => {
                if generation == self.model_catalog_generation
                    && catalog.project.as_str() == project
                {
                    self.model_catalogs.insert(project, catalog);
                }
            }
            (
                Inflight::Families(_),
                FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Families(page)))),
            ) => {
                self.family_pages.extend(page.items);
                if let Some(cursor) = page.next_cursor {
                    // The list goes on: follow the cursor to the last page.
                    self.request_families(PageRequest {
                        cursor: Some(cursor),
                        ..PageRequest::default()
                    });
                    return;
                }
                self.refreshing = false;
                self.model.families = std::mem::take(&mut self.family_pages)
                    .into_iter()
                    .map(|f| (f.key.to_string(), f))
                    .collect();
                // What was learned about a thread before may be out of date. It stays
                // shown until the fresh read replaces it, so the tree keeps its shape
                // and a pinned or running family never looks archivable meanwhile.
                self.refetch_details = self.model.details.keys().cloned().collect();
                self.refetch_access = self.model.access.keys().cloned().collect();
                for project in self.refetch_access.clone() {
                    self.want_access(&project);
                }
            }
            (
                Inflight::Projects(_, _),
                FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Projects(page)))),
            ) => {
                self.project_pages.extend(page.items);
                if let Some(cursor) = page.next_cursor {
                    self.request_projects(PageRequest {
                        cursor: Some(cursor),
                        ..PageRequest::default()
                    });
                    return;
                }
                self.listing_projects = false;
                self.model.projects = Some(std::mem::take(&mut self.project_pages));
                self.request_layout();
            }
            (
                Inflight::Layout(generation, _),
                FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::ProjectLayout(view)))),
            ) => self.layout_read(generation, *view),
            (Inflight::LayoutCommand, FeatureReply::Command(Ok(reply))) => {
                let result = match reply.result.as_deref() {
                    Some(CommandResult::Workspace(result)) => Some(result),
                    _ => None,
                };
                self.layout_command_result(result);
            }
            (
                Inflight::Access(project, _),
                FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::ProjectAccess(
                    access,
                )))),
            ) => {
                self.refetch_access.remove(&project);
                self.model.access.insert(project.clone(), *access);
                if self.trust_intents.contains_key(&project) {
                    self.send_trust(&project);
                }
                if self.project_intents.contains_key(&project) {
                    self.send_project_intent(&project);
                }
            }
            (Inflight::ProjectCommand(project), FeatureReply::Command(Ok(reply))) => {
                match reply.result.as_deref() {
                    Some(CommandResult::Workspace(WorkspaceResult::Applied(applied))) => {
                        self.confirmation = Some(if applied.changed {
                            "the project settings were saved".into()
                        } else {
                            "the project already had these settings".into()
                        });
                    }
                    Some(CommandResult::Workspace(WorkspaceResult::Rejected(rejection))) => {
                        self.notice = Some(rejection_text(rejection));
                    }
                    _ => self.notice = Some("the core answered something unexpected".into()),
                }
                // What it was decided on is read again, applied or not.
                self.model.access.remove(&project);
                self.stale = true;
                self.want_access(&project);
            }
            (Inflight::RoleProfileCommand(project), FeatureReply::Command(Ok(reply))) => {
                let Some(CommandResult::Settings(SettingsResult::Operation(view))) =
                    reply.result.as_deref()
                else {
                    self.notice = Some("the core answered something unexpected".into());
                    return;
                };
                let id = view.operation.operation_id.as_str().to_owned();
                self.role_profile_ops.insert(id.clone(), project);
                if let Some(ended) = self.role_profile_ended.remove(&id) {
                    self.role_profile_ended(&ended);
                } else if view.operation.state.is_final() {
                    self.role_profile_ended(view);
                }
            }
            (Inflight::Register, FeatureReply::Command(Ok(reply))) => {
                match reply.result.as_deref() {
                    Some(CommandResult::Workspace(WorkspaceResult::Applied(applied))) => {
                        self.confirmation = Some(if applied.changed {
                            "the project was registered".into()
                        } else {
                            "the directory was already registered".into()
                        });
                        self.forms.register_name.clear();
                        self.forms.register_name_default = None;
                        self.open_new_chat = applied.project.clone();
                        self.forms.register_path.clear();
                        self.forms.choosing = folder_picker::Choosing::default();
                        if self.dialog == Some(Dialog::AddProject) {
                            self.dialog = None;
                        }
                        self.stale = true;
                    }
                    Some(CommandResult::Workspace(WorkspaceResult::Rejected(rejection))) => {
                        self.notice = Some(rejection_text(rejection));
                    }
                    _ => self.notice = Some("the core answered something unexpected".into()),
                }
            }
            (Inflight::TrustCommand(project), FeatureReply::Command(Ok(reply))) => {
                match reply.result.as_deref() {
                    Some(CommandResult::Workspace(WorkspaceResult::Applied(_))) => {
                        self.model.access.remove(&project);
                        self.stale = true;
                        self.want_access(&project);
                    }
                    Some(CommandResult::Workspace(WorkspaceResult::Rejected(rejection))) => {
                        self.notice = Some(rejection_text(rejection));
                        self.model.access.remove(&project);
                        self.stale = true;
                        self.want_access(&project);
                    }
                    _ => self.notice = Some("the core answered something unexpected".into()),
                }
            }
            (
                Inflight::NewDefaults(project, _),
                FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::NewThreadDefaults(
                    defaults,
                )))),
            ) => {
                if defaults.project.as_str() == project {
                    self.new_defaults.insert(project, defaults.sandbox_review);
                }
            }
            (
                Inflight::Detail(thread, _),
                FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::ThreadDetail(
                    detail,
                )))),
            ) => {
                if detail.thread.as_str() != thread {
                    return;
                }
                self.refetch_details.remove(&thread);
                self.refetch_model_choices.remove(&thread);
                self.presses.read(&detail);
                self.model.details.insert(thread.clone(), *detail);
                if self.intents.contains_key(&thread) {
                    self.send_intent(&thread);
                }
            }
            (
                Inflight::Command {
                    thread,
                    model_choice,
                    press,
                },
                FeatureReply::Command(Ok(reply)),
            ) => self.thread_command_answered(&thread, model_choice, press, &reply),
            // A press says what came of it beside its control, not in the sidebar's notice.
            (
                Inflight::Command {
                    thread,
                    model_choice,
                    press: Some(press),
                },
                FeatureReply::Command(Err(error)),
            ) => {
                if error.outcome_unknown {
                    self.presses.lost(tag, press);
                    self.refresh_after_thread_command(&thread, model_choice);
                } else {
                    self.presses.refused(&press, &error.message);
                }
            }
            (what, FeatureReply::Query(Err(error)) | FeatureReply::Command(Err(error))) => {
                self.failed(&what, &error);
            }
            _ => self.notice = Some("the core answered something unexpected".into()),
        }
    }

    fn thread_command_answered(
        &mut self,
        thread: &str,
        model_choice: bool,
        press: Option<presses::Sent>,
        reply: &workbench_protocol::commands::CommandReply,
    ) {
        let why = match reply.result.as_deref() {
            Some(CommandResult::Workspace(WorkspaceResult::Applied(_))) => {
                if let Some(press) = &press {
                    self.presses.applied(press);
                }
                self.refresh_after_thread_command(thread, model_choice);
                return;
            }
            Some(CommandResult::Workspace(WorkspaceResult::Rejected(rejection))) => {
                // Whatever it was decided on is not current any more.
                self.model.details.remove(thread);
                self.refresh_after_thread_command(thread, model_choice);
                rejection_text(rejection)
            }
            _ => "the core answered something unexpected".into(),
        };
        match &press {
            Some(press) => self.presses.refused(press, &why),
            None => self.notice = Some(why),
        }
    }

    /// The reply that follows a lost one, once the core said what became of the command.
    fn resolved_reply(&mut self, tag: u64, reply: FeatureReply) {
        let Some(press) = self.presses.resolved(tag) else {
            return;
        };
        let (thread, model_choice) = (press.thread().to_owned(), press.is_model());
        match reply {
            FeatureReply::Command(Ok(reply)) => {
                self.thread_command_answered(&thread, model_choice, Some(press), &reply);
            }
            FeatureReply::Command(Err(error)) if !error.outcome_unknown => {
                self.presses.refused(&press, &error.message);
            }
            _ => self.presses.lost(tag, press),
        }
    }

    /// A read the core refused as `Busy` is asked again by itself, as the same page of the
    /// same listing, a few times: the refusal says the sidebar is being saved and to read
    /// it again, so it is not an error to show. A command is never here: it is not sent
    /// again, and its refusal is shown.
    fn retry_busy_read(&mut self, what: &Inflight, error: &FeatureError) -> bool {
        if !busy_refusal(error) {
            return false;
        }
        match what {
            Inflight::Families(attempt) if attempt.retries < MAX_BUSY_RETRIES => {
                self.request_families_again(Attempt {
                    page: attempt.page.clone(),
                    retries: attempt.retries + 1,
                });
            }
            Inflight::Projects(attempt, _) if attempt.retries < MAX_BUSY_RETRIES => {
                self.request_projects_again(Attempt {
                    page: attempt.page.clone(),
                    retries: attempt.retries + 1,
                });
            }
            Inflight::Layout(generation, retries)
                if self.retry_layout_read(*generation, *retries) => {}
            Inflight::Access(project, retries) if *retries < MAX_BUSY_RETRIES => {
                self.ask_access(project, retries + 1);
            }
            Inflight::NewDefaults(project, retries) if *retries < MAX_BUSY_RETRIES => {
                self.ask_new_defaults_again(project, retries + 1);
            }
            Inflight::Detail(thread, retries) if *retries < MAX_BUSY_RETRIES => {
                self.ask_detail_again(thread, usize::MAX, retries + 1);
            }
            _ => return false,
        }
        true
    }

    fn failed(&mut self, what: &Inflight, error: &FeatureError) {
        if self.retry_busy_read(what, error) {
            return;
        }
        if self.discord_form_failed(what, error) {
            return;
        }
        match what {
            Inflight::Layout(generation, _) => {
                self.layout_read_failed(*generation, error);
                return;
            }
            Inflight::LayoutCommand => {
                self.layout_command_failed(error);
                return;
            }
            _ => {}
        }
        // A read that stayed Busy through every retry ends here: it is shown, and not
        // asked for again by a pass of the sidebar until the core reports a change.
        let gave_up = busy_refusal(error);
        let not_found = error.code == Some(workbench_protocol::errors::ErrorCode::NotFound);
        // The core refused the detail a press waits for. A read lost with the connection has
        // no code, and is asked again.
        if let Inflight::Detail(thread, _) = what
            && error.code.is_some()
        {
            self.presses.unreadable(thread, &error.message);
            if let Some(control) = self.intents.get(thread).and_then(presses::Presses::control) {
                self.intents.remove(thread);
                self.presses.not_sent(thread, control, Some(&error.message));
                if gave_up || not_found {
                    self.absent_details.insert(thread.clone());
                }
                return;
            }
        }
        if let Inflight::Detail(thread, _) = what
            && (gave_up || not_found)
        {
            self.absent_details.insert(thread.clone());
            // The thread list comes from the core's thread rows and the details from its
            // sidebar, so a listed thread may be one the sidebar does not hold. The sidebar
            // asks for every listed thread's detail by itself: that refusal is not about
            // anything the person did, and is not shown unless they asked for the thread.
            if !gave_up && !self.intents.contains_key(thread) {
                return;
            }
        }
        if let Inflight::NewDefaults(project, _) = what {
            self.absent_defaults.insert(project.clone());
        }
        if let Inflight::Discord(project, generation) = what {
            // Not asked again every frame: the card says it could not be read until the
            // settings are opened again or the core reports a change.
            self.discord_answered(project, *generation, None);
        }
        if let Inflight::RoleProfile(project, generation) = what
            && *generation == self.role_profile_generation
        {
            // Not asked again every frame: the dialog says it cannot be shown until it is
            // opened again.
            self.role_profiles
                .insert(project.clone(), RoleProfileState::Unavailable);
        }
        if let Inflight::Access(project, _) = what
            && (gave_up || not_found)
        {
            // A listed project can lack a sidebar record. Do not let its refusal
            // wake a frame that issues the same read again.
            self.absent_access.insert(project.clone());
            // What was asked for was never decided on a revision: it is dropped, not
            // sent by a later read the person did not ask for it with.
            self.trust_intents.remove(project);
            self.project_intents.remove(project);
        }
        if matches!(what, Inflight::Families(_)) {
            self.family_pages.clear();
            self.refreshing = false;
            // A change the core reported meanwhile stays asked for; a read that gave
            // up does not ask for itself again.
            if !gave_up {
                self.stale = true;
            }
        }
        if matches!(what, Inflight::Projects(_, _)) {
            // The last list (or the snapshot's) stays shown, and the next change the
            // core reports lists the projects again. Asking at once would relist the
            // families and reread every detail on each failure.
            self.project_pages.clear();
            self.listing_projects = false;
            // The layout is read all the same: what waits for it (an edit to confirm) must not
            // wait for a list that did not come.
            self.request_layout();
        }
        if error.outcome_unknown {
            // The command may have been applied: what it changed is read again,
            // and it is never sent again.
            match what {
                Inflight::ProjectCommand(project)
                | Inflight::TrustCommand(project)
                | Inflight::RoleProfileCommand(project) => {
                    let project = project.clone();
                    self.model.access.remove(&project);
                    self.stale = true;
                    self.want_access(&project);
                }
                Inflight::Command {
                    thread,
                    model_choice,
                    ..
                } => {
                    self.refresh_after_thread_command(thread, *model_choice);
                }
                Inflight::Register => self.stale = true,
                _ => {}
            }
        }
        self.notice = Some(if error.outcome_unknown {
            format!("not known whether it was applied: {}", error.message)
        } else {
            error.message.clone()
        });
    }
}

/// The core refused with `Busy` and said (or did not say otherwise) that the same request
/// may be sent again; a request whose outcome is unknown is never one.
fn busy_refusal(error: &FeatureError) -> bool {
    use workbench_protocol::errors::{ErrorCode, RetryAdvice};
    error.code == Some(ErrorCode::Busy)
        && !error.outcome_unknown
        && matches!(error.retry, None | Some(RetryAdvice::SameRequest))
}

fn rejection_text(rejection: &WorkspaceRejection) -> String {
    match rejection {
        WorkspaceRejection::Conflict { .. } => {
            "changed elsewhere meanwhile; look again and retry".into()
        }
        WorkspaceRejection::Tombstoned => "the conversation was deleted".into(),
        WorkspaceRejection::NotFound => "no longer exists".into(),
        WorkspaceRejection::FamilyChanged { reason } => reason.clone(),
        WorkspaceRejection::InvalidPath { reason }
        | WorkspaceRejection::Invalid { reason }
        | WorkspaceRejection::PermissionDenied { reason }
        | WorkspaceRejection::StorageFailed { reason } => reason.clone(),
        WorkspaceRejection::Busy => "another process is saving; try again".into(),
    }
}

impl Feature for WorkspaceFeature {
    fn id(&self) -> FeatureId {
        FeatureId::Workspace
    }

    fn title(&self) -> &'static str {
        "Workspace"
    }

    fn availability(&self) -> Availability {
        Availability::Implemented {
            required: &[Capability::Commands, Capability::Queries],
        }
    }

    fn reset(&mut self) {
        self.reminders.reset();
        self.presses.reset();
        self.model = SidebarModel::default();
        self.detail_generation += 1;
        self.detail_reset_tag = self.next_tag;
        self.absent_details.clear();
        self.model_catalogs.clear();
        self.model_catalog_generation += 1;
        self.forget_skills();
        self.refetch_details.clear();
        self.detached_reread.clear();
        self.refetch_model_choices.clear();
        self.refetch_access.clear();
        self.absent_access.clear();
        self.role_profile_ops.clear();
        self.role_profile_ended.clear();
        self.invalidate_role_profiles();
        // A revision is only comparable on the connection it was read on: a new core starts
        // again from a small number, so nothing of the old view is kept.
        self.discord.clear();
        self.discord_noticed.clear();
        self.discord_generation += 1;
        self.discord_form.reset();
        self.discord_pane.reset();
        // Replies can queue reads between frames. A command in this outbox has never left the
        // feature and stays; sent commands are never queued again. The queued reads of what the
        // sidebar shows are dropped below together with their tags, never one without the other,
        // or want_detail/want_access would wait forever for a request discarded here.
        self.refreshing = false;
        self.listing_projects = false;
        self.project_list_generation += 1;
        self.layout.reset();
        // A read of what the sidebar shows that was queued and not sent belongs to the cut that is
        // replaced: a page of the family or project list has a cursor that means nothing to the
        // new cut, and what carries a generation (details, catalogs, skills, the Discord status,
        // the role profile) was asked in one that this reset has just ended. Each goes with the
        // tag that stood for it, the pages read so far go too, and the passes after the install
        // ask again from the state (`stale` is set below). A read that is sent keeps its tag.
        self.family_pages.clear();
        self.project_pages.clear();
        let (inflight, generations, defaults) = (
            &mut self.inflight,
            &mut self.detail_generations,
            &mut self.new_defaults,
        );
        self.outbox.retain(|outgoing| {
            let Outgoing::Query(tag, _) = outgoing else {
                return true;
            };
            let display = inflight.get(tag).is_some_and(|what| {
                matches!(
                    what,
                    Inflight::Families(_)
                        | Inflight::Projects(_, _)
                        | Inflight::Layout(..)
                        | Inflight::Detail(..)
                        | Inflight::Access(..)
                        | Inflight::NewDefaults(..)
                        | Inflight::Models(..)
                        | Inflight::Skills(..)
                        | Inflight::RoleProfile(..)
                        | Inflight::Discord(..)
                )
            });
            if display {
                // The cached default of that project was to be refreshed by the dropped read.
                if let Some(Inflight::NewDefaults(project, _)) = inflight.remove(tag) {
                    defaults.remove(&project);
                }
                generations.remove(tag);
            }
            !display
        });
        // What a change waits for is read once more, as `ask` and `ask_trust` do.
        for thread in self.intents.keys().cloned().collect::<Vec<_>>() {
            self.want_detail(&thread);
        }
        for thread in self.presses.to_read() {
            self.want_detail(&thread);
        }
        let projects: BTreeSet<String> = self
            .trust_intents
            .keys()
            .chain(self.project_intents.keys())
            .cloned()
            .collect();
        for project in projects {
            self.want_access(&project);
        }
        // A new snapshot is not a run ending: what is unread stays, and states are
        // learned again from the snapshot.
        self.last_state.clear();
        // The tags in flight and the intent behind them stay. The search forgets its
        // request and starts again from the first page if the modal still holds it.
        self.search.reset();
        self.learning.reset();
        self.stale = true;
    }

    fn query_sending(&mut self, tag: u64) {
        // A read sees changes from before dispatch, not just before queueing.
        // A reset still invalidates requests queued for the previous snapshot.
        if tag > self.detail_reset_tag
            && let Some(generation) = self.detail_generations.get_mut(&tag)
        {
            *generation = self.detail_generation;
        }
    }

    fn event(&mut self, event: &UiEvent) {
        match event {
            UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }) => {
                self.reminders.changed(Some(&thread.id))
            }
            UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged { .. }) => {
                self.reminders.changed(None)
            }
            UiEvent::Conversation(
                workbench_protocol::conversation::ConversationEvent::ReminderChanged {
                    thread, ..
                },
            ) => self.reminders.reminder_changed(thread),
            _ => {}
        }
        if matches!(
            event,
            UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged { .. })
        ) {
            self.detail_generation += 1;
            self.absent_details.clear();
            self.absent_access.clear();
            self.absent_defaults.clear();
            let known: Vec<String> = self.new_defaults.keys().cloned().collect();
            for project in known {
                self.ask_new_defaults(&project);
            }
            self.refetch_details
                .extend(self.model.details.keys().cloned());
            self.stale = true;
        }
    }

    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        if self.reminders.owns(tag) {
            self.reminders.reply(tag, reply);
        } else if self.learning.owns(tag) {
            self.learning.reply(tag, reply);
        } else {
            self.on_reply(tag, reply);
        }
    }

    fn as_workspace(&self) -> Option<&WorkspaceFeature> {
        Some(self)
    }

    fn as_workspace_mut(&mut self) -> Option<&mut WorkspaceFeature> {
        Some(self)
    }

    fn selection_changed(&mut self, ctx: &mut FeatureContext<'_>) {
        if let Some(thread) = &ctx.selection().thread {
            self.unread.remove(thread.as_str());
        }
    }

    fn maintain(&mut self, ctx: &mut FeatureContext<'_>, _visibility: Visibility) {
        self.open_new_chat_once_listed(ctx);
        self.observe_threads(ctx.cache(), ctx.selection());
        self.sync_discord_cards(ctx.cache());
        self.presses.observe(ctx.cache());
        self.reminders.maintain(ctx, &mut self.next_tag);
    }

    fn disconnected(&mut self) {
        self.open_new_chat = None;
        self.reminders.reset();
        self.discord_form.disconnected();
    }

    fn render(&mut self, _ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        if !ctx.reads_held() {
            self.refresh_if_stale();
        }
        self.flush(ctx);
    }

    fn render_selector(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) -> bool {
        // What the sidebar reads by itself for what it shows (the lists, the selection's
        // catalogs and skills, the details and accesses of the rows) is worked out again from the
        // state once the cut is replaced; while it is, nothing is numbered or queued for it.
        if !ctx.reads_held() {
            self.read_for_display(ctx);
        }
        self.presses.observe(ctx.cache());
        let mut requests = Requests::default();
        self.ensure_role_profile();
        self.ensure_discord_form(ctx.cache());
        // The compact shell has its own selector. Do not lay out the invisible desktop tree.
        if ui.is_visible() || !crate::core_client::web_shell::compact(ui.ctx()) {
            self.draw_sidebar(ui, ctx, &mut requests);
        } else {
            use crate::core_client::web_shell::dom::suspend_line;
            if let Some(edit) = &mut self.renaming {
                suspend_line(
                    ui.ctx(),
                    THREAD_RENAME_FIELD,
                    &mut edit.text,
                    &mut self.focus_rename,
                );
            }
            if let Some(edit) = &mut self.layout.name_edit {
                suspend_line(
                    ui.ctx(),
                    CATEGORY_NAME_FIELD,
                    &mut edit.text,
                    &mut edit.focus,
                );
            }
            // There is no category header or drop target to return to on this screen.
            self.layout.confirm_delete = None;
            self.layout.slots.clear();
        }
        self.apply_layout_actions(crate::core_client::reads_held(ui.ctx()));
        if ui.is_visible() {
            // A modal is drawn over the whole window, so the hidden pass that only
            // collects requests must not draw one.
            let tool_sandbox = ctx.cache().tool_sandbox;
            self.draw_dialog(ui.ctx(), &mut requests, tool_sandbox);
        }
        let Requests {
            details,
            navigations,
            asks,
            trust,
            project,
            register,
            lanes,
            pull_requests,
            reminder_hover,
            learning,
            discord,
            discord_save: _,
            config_file,
            discord_pane,
            lane_slots: _,
        } = requests;
        if let Some(project) = discord_pane {
            self.open_discord_pane(&project);
            ctx.open_discord_pane();
        }
        for action in discord {
            self.discord_action(action);
        }
        if config_file {
            ctx.settings(super::settings::SettingsIntent::ConfigFile);
        }
        for (thread, root) in &learning {
            self.learning.want(thread, root);
        }
        self.learning.send(&mut self.next_tag, &mut self.outbox);
        if let Some(target) = reminder_hover {
            self.reminders.hover(target);
        }
        if let Some((name, path)) = register {
            self.register_project(&name, &path);
        }
        if crate::core_client::reads_held(ui.ctx()) {
            // A change decided on the cut that is being replaced is not recorded: the detail it
            // waits for would send it after the replacement.
            if !(asks.is_empty() && project.is_empty() && trust.is_empty()) {
                self.notice = Some(crate::core_client::NOT_SENT_SYNCING.into());
            }
        } else {
            for thread in details {
                self.want_detail(&thread);
            }
            for (project, intent) in project {
                self.ask_project(&project, intent);
            }
            if !asks.is_empty() {
                // This frame is drawn again, so that it shows the control as waiting.
                ui.ctx().request_discard("show the press on its control");
            }
            for (thread, intent) in asks {
                self.ask(&thread, intent);
            }
            for (project, trust) in trust {
                self.ask_trust(&project, trust);
            }
        }
        for navigation in navigations {
            ctx.navigate(navigation);
        }
        for intent in lanes {
            ctx.lane(intent);
        }
        for intent in pull_requests {
            ctx.pull_request(intent);
        }
        self.drive_search(ctx.cache());
        self.flush(ctx);
        true
    }
}

impl WorkspaceFeature {
    /// The reads the sidebar makes by itself for what it shows, from the state it is in.
    fn read_for_display(&mut self, ctx: &FeatureContext<'_>) {
        self.reread_detached_lanes(ctx.cache());
        self.refresh_if_stale();
        self.want_selection(ctx.selection(), ctx.cache());
        // An explicit operation can wait for a detail slot. Listing threads never needs one.
        for thread in self.intents.keys().cloned().collect::<Vec<_>>() {
            self.want_detail(&thread);
        }
        let projects: Vec<String> = self
            .model
            .project_list(ctx.cache())
            .iter()
            .map(|project| project.id.as_str().to_owned())
            .collect();
        for project in &projects {
            if !self.absent_access.contains(project) {
                self.want_access(project);
            }
            self.want_discord(project);
        }
    }

    fn flush(&mut self, ctx: &mut FeatureContext<'_>) {
        // While the cut is replaced a read is kept here, with its tag: the connection would
        // refuse it as a disconnection. The pass after the install sends it, or the reset drops
        // it when the lists are read again. A command is sent as before: it is refused and said so.
        let held = ctx.reads_held();
        let mut kept = Vec::new();
        for outgoing in self.take_outbox() {
            match outgoing {
                Outgoing::Command(tag, command) => ctx.command(tag, command),
                query @ Outgoing::Query(..) if held => kept.push(query),
                Outgoing::Query(tag, query) => ctx.query(tag, query),
            }
        }
        self.outbox.extend(kept);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::{
        commands::CommandReply,
        ids::RunId,
        namespaces::workspace::Applied,
        views::{Page, RunPhase, RunRole, RunSummary, ThreadState},
        wire::Revision,
    };

    pub(super) mod category_tests;
    pub(super) mod discord_form_tests;
    pub(super) mod discord_pane_tests;
    pub(super) mod discord_tests;
    pub(super) mod sync_hold_tests;

    fn thread(id: &str) -> ThreadId {
        ThreadId::new(id).unwrap()
    }

    fn detail(id: &str, revision: u64, family: &str) -> ThreadDetail {
        ThreadDetail {
            thread: thread(id),
            project: workbench_protocol::ids::ProjectId::new("p").unwrap(),
            title: id.into(),
            family: Some(thread(family)),
            parent_thread: None,
            lineage: None,
            root_run: None,
            active_root: None,
            model_choice: workbench_protocol::commands::ModelChoice::RoleDefault,
            chat_role: None,
            extra_read_dirs: Vec::new(),
            archived: false,
            pinned: false,
            revision: Revision(revision),
            sandbox_review: None,
        }
    }

    fn family(key: &str, archive: u64, pin: u64) -> FamilyView {
        FamilyView {
            key: thread(key),
            membership_epoch: 0,
            members: 1,
            archived: false,
            archived_at: None,
            archive_revision: Revision(archive),
            pinned: false,
            pin_revision: Revision(pin),
        }
    }

    fn families(items: Vec<FamilyView>) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Families(Page {
            items,
            next_cursor: None,
            snapshot_revision: Revision(1),
        }))))
    }

    fn detail_reply(detail: ThreadDetail) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::ThreadDetail(
            Box::new(detail),
        ))))
    }

    fn command_reply(result: WorkspaceResult) -> FeatureReply {
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Workspace(
            result,
        ))))
    }

    fn only_command(outbox: Vec<Outgoing>) -> (u64, WorkspaceCommand) {
        match outbox.as_slice() {
            [Outgoing::Command(tag, Command::Workspace(command))] => (*tag, command.clone()),
            other => panic!("{other:?}"),
        }
    }

    fn busy() -> FeatureError {
        FeatureError::new("the shared sidebar is being saved; read it again")
            .with_code(workbench_protocol::errors::ErrorCode::Busy)
            .with_retry(workbench_protocol::errors::RetryAdvice::SameRequest)
    }

    fn query_kinds(outbox: &[Outgoing]) -> Vec<(u64, &'static str)> {
        outbox
            .iter()
            .map(|out| match out {
                Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetProjectAccess(_))) => {
                    (*tag, "access")
                }
                Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListFamilies(_))) => {
                    (*tag, "families")
                }
                Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListProjects(_))) => {
                    (*tag, "projects")
                }
                Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetThreadDetail(_))) => {
                    (*tag, "detail")
                }
                Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetProjectLayout {})) => {
                    (*tag, "layout")
                }
                other => panic!("{other:?}"),
            })
            .collect()
    }

    // Given: a project whose settings were saved while the core still holds the sidebar
    // When: the reads that follow the save (access, families, projects, a detail) are
    //       refused as Busy and then answered
    // Then: each is asked again, no error is shown, the confirmation stays and the saved
    //       command is not sent again
    #[test]
    fn a_busy_read_after_saving_project_settings_is_read_again_without_an_error() {
        let mut feature = WorkspaceFeature::default();
        feature.want_detail("t1");
        let first_detail = query_kinds(&feature.take_outbox())[0].0;
        feature.on_reply(first_detail, detail_reply(detail("t1", 1, "t1")));
        feature.ask_project(
            "p",
            ProjectIntent::AddDirectory {
                path: "/data".into(),
                trust: TrustLevel::Approved,
            },
        );
        let outbox = feature.take_outbox();
        feature.on_reply(query_kinds(&outbox)[0].0, access_reply(9));
        let (tag, _) = only_command(feature.take_outbox());
        feature.on_reply(tag, command_reply(applied(true)));
        assert_eq!(
            feature.confirmation(),
            Some("the project settings were saved")
        );

        // The access read the save asks for, and the lists the change asks for.
        feature.refresh_if_stale();
        let first = feature.take_outbox();
        let kinds: Vec<_> = query_kinds(&first).iter().map(|(_, kind)| *kind).collect();
        assert_eq!(kinds, ["access", "families", "projects"]);
        for (tag, _) in query_kinds(&first) {
            feature.on_reply(tag, FeatureReply::Query(Err(busy())));
        }
        assert!(feature.notice().is_none(), "{:?}", feature.notice());
        assert_eq!(
            feature.confirmation(),
            Some("the project settings were saved")
        );
        let again = feature.take_outbox();
        let kinds: Vec<_> = query_kinds(&again).iter().map(|(_, kind)| *kind).collect();
        assert_eq!(kinds, ["access", "families", "projects"]);

        // A detail the lists made out of date is read again as well.
        feature.refetch_details.insert("t1".into());
        feature.want_detail("t1");
        let detail_tag = query_kinds(&feature.take_outbox())[0].0;
        feature.on_reply(detail_tag, FeatureReply::Query(Err(busy())));
        assert!(feature.notice().is_none());
        let detail_again = feature.take_outbox();
        assert_eq!(query_kinds(&detail_again)[0].1, "detail");

        // Answered, the reads settle and nothing was sent but reads.
        for (tag, kind) in query_kinds(&again) {
            let reply = match kind {
                "access" => access_reply(10),
                "families" => families(vec![family("t1", 1, 1)]),
                _ => {
                    FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Projects(Page {
                        items: Vec::new(),
                        next_cursor: None,
                        snapshot_revision: Revision(1),
                    }))))
                }
            };
            feature.on_reply(tag, reply);
        }
        feature.on_reply(
            query_kinds(&detail_again)[0].0,
            detail_reply(detail("t1", 2, "t1")),
        );
        assert!(feature.notice().is_none());
        assert!(
            feature
                .take_outbox()
                .iter()
                .all(|out| matches!(out, Outgoing::Query(..))),
            "no command is sent again"
        );
        assert_eq!(feature.model().access["p"].revision, Revision(10));
    }

    // Given: a read the core keeps refusing as Busy
    // When: it is asked again as often as allowed and refused once more
    // Then: the refusal is shown at last and nothing is asked again
    #[test]
    fn a_read_that_stays_busy_is_asked_again_a_few_times_and_then_shown() {
        let mut feature = WorkspaceFeature::default();
        feature.want_access("p");
        let mut tag = query_kinds(&feature.take_outbox())[0].0;
        for _ in 0..MAX_BUSY_RETRIES {
            feature.on_reply(tag, FeatureReply::Query(Err(busy())));
            assert!(feature.notice().is_none());
            let outbox = feature.take_outbox();
            assert_eq!(query_kinds(&outbox).len(), 1);
            tag = query_kinds(&outbox)[0].0;
        }
        feature.on_reply(tag, FeatureReply::Query(Err(busy())));
        assert_eq!(
            feature.notice(),
            Some("the shared sidebar is being saved; read it again")
        );
        assert!(feature.take_outbox().is_empty());
    }

    // Given: the second page of the family list refused as Busy
    // When: it is asked again
    // Then: it is the same page (the same cursor), the first page is kept, and the list
    //       is complete once that page is answered
    #[test]
    fn a_busy_later_page_is_asked_again_with_its_own_cursor() {
        let mut feature = WorkspaceFeature {
            stale: true,
            ..WorkspaceFeature::default()
        };
        feature.refresh_if_stale();
        let Outgoing::Query(first, Query::Workspace(WorkspaceQuery::ListFamilies(_))) =
            feature.take_outbox().remove(0)
        else {
            panic!("the families are listed")
        };
        let cursor = workbench_protocol::ids::PageCursor::new("next").unwrap();
        feature.on_reply(
            first,
            FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Families(Page {
                items: vec![family("a", 0, 0)],
                next_cursor: Some(cursor.clone()),
                snapshot_revision: Revision(1),
            })))),
        );
        let mut second = feature.take_outbox();
        for _ in 0..MAX_BUSY_RETRIES {
            let Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListFamilies(page))) =
                second.remove(0)
            else {
                panic!("the second page is asked for")
            };
            assert_eq!(page.cursor.as_ref(), Some(&cursor));
            feature.on_reply(tag, FeatureReply::Query(Err(busy())));
            assert!(feature.notice().is_none());
            second = feature.take_outbox();
        }
        let Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListFamilies(page))) =
            second.remove(0)
        else {
            panic!("the second page is asked for")
        };
        assert_eq!(page.cursor.as_ref(), Some(&cursor));
        feature.on_reply(tag, families(vec![family("b", 0, 0)]));
        assert_eq!(feature.model.families.len(), 2);
        assert!(feature.notice().is_none());
    }

    fn drain_asks(screen: &mut Screen) -> Vec<(u64, Query)> {
        let asks = screen
            .frame
            .actions
            .iter()
            .filter_map(|action| match &action.request {
                super::super::FeatureRequest::Query(query) => Some((action.tag, query.clone())),
                super::super::FeatureRequest::Command(_) => None,
            })
            .collect();
        screen.frame.actions.clear();
        asks
    }

    // Given: a sidebar whose reads (lists, access, detail) the core keeps refusing as Busy
    // When: every retry is used up and the sidebar is drawn again and again
    // Then: the refusal is shown and nothing is asked for again by drawing alone, until
    //       the core reports a change
    #[test]
    fn drawing_does_not_ask_again_for_reads_that_stayed_busy() {
        let mut harness = screen(true);
        harness
            .state_mut()
            .cache
            .threads
            .insert("t".into(), summary("t", ThreadState::Idle));
        harness.state_mut().feature.reset();
        for _ in 0..=MAX_BUSY_RETRIES {
            harness.run();
            let asks = drain_asks(harness.state_mut());
            assert!(!asks.is_empty());
            // The model catalog and skills reads are not the sidebar's: they stay unanswered.
            for (tag, _) in asks
                .into_iter()
                .filter(|(_, query)| matches!(query, Query::Workspace(_)))
            {
                harness
                    .state_mut()
                    .feature
                    .reply(tag, FeatureReply::Query(Err(busy())));
            }
        }
        assert!(harness.state().feature.notice().is_some());
        // The list that gave up is followed by one read of the layout (an edit waiting for it
        // must not wait for the list); that read is refused as well and ends the same way.
        for _ in 0..=MAX_BUSY_RETRIES {
            harness.run();
            for (tag, query) in drain_asks(harness.state_mut()) {
                assert!(matches!(
                    query,
                    Query::Workspace(WorkspaceQuery::GetProjectLayout {})
                ));
                harness
                    .state_mut()
                    .feature
                    .reply(tag, FeatureReply::Query(Err(busy())));
            }
        }
        for _ in 0..4 {
            harness.run();
            assert!(drain_asks(harness.state_mut()).is_empty());
        }

        harness
            .state_mut()
            .feature
            .event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
                revision: Revision(2),
            }));
        harness.run();
        assert!(!drain_asks(harness.state_mut()).is_empty());
    }

    // Given: the family list asked again after a Busy refusal
    // When: the core reports a change meanwhile and the last retry is refused as well
    // Then: the change is still asked for, so the lists are read again
    #[test]
    fn a_change_reported_while_the_family_list_is_retried_is_not_lost() {
        let mut feature = WorkspaceFeature::default();
        feature.reset();
        feature.refresh_if_stale();
        let outbox = feature.take_outbox();
        let mut families = None;
        let mut projects = None;
        for out in outbox {
            match out {
                Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListFamilies(_))) => {
                    families = Some(tag);
                }
                Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListProjects(_))) => {
                    projects = Some(tag);
                }
                other => panic!("{other:?}"),
            }
        }
        feature.on_reply(
            projects.unwrap(),
            FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Projects(Page {
                items: Vec::new(),
                next_cursor: None,
                snapshot_revision: Revision(1),
            })))),
        );
        // A listed project set is followed by the read of its layout.
        let asked: Vec<_> = query_kinds(&feature.take_outbox())
            .iter()
            .map(|(_, kind)| *kind)
            .collect();
        assert_eq!(asked, ["layout"]);
        let mut tag = families.unwrap();
        for retry in 0..=MAX_BUSY_RETRIES {
            if retry == 1 {
                feature.event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
                    revision: Revision(2),
                }));
            }
            feature.on_reply(tag, FeatureReply::Query(Err(busy())));
            let outbox = feature.take_outbox();
            if retry < MAX_BUSY_RETRIES {
                tag = query_kinds(&outbox)[0].0;
            } else {
                assert!(outbox.is_empty());
            }
        }
        feature.refresh_if_stale();
        let kinds: Vec<_> = query_kinds(&feature.take_outbox())
            .iter()
            .map(|(_, kind)| *kind)
            .collect();
        assert_eq!(kinds, ["families", "projects"]);
    }

    // Given: a project whose access stayed Busy through every retry, so its settings
    //        dialog shows no trust
    // When: the settings are opened again
    // Then: the access is read again, and drawing alone still asks for nothing
    #[test]
    fn opening_the_settings_reads_an_access_that_gave_up_again() {
        use egui_kittest::kittest::Queryable;
        let mut harness = screen(false);
        for _ in 0..=MAX_BUSY_RETRIES {
            harness.run();
            for (tag, _) in drain_asks(harness.state_mut())
                .into_iter()
                .filter(|(_, query)| {
                    matches!(query, Query::Workspace(WorkspaceQuery::GetProjectAccess(_)))
                })
            {
                harness
                    .state_mut()
                    .feature
                    .reply(tag, FeatureReply::Query(Err(busy())));
            }
        }
        for _ in 0..3 {
            harness.run();
            assert!(
                !drain_asks(harness.state_mut())
                    .iter()
                    .any(|(_, query)| matches!(
                        query,
                        Query::Workspace(WorkspaceQuery::GetProjectAccess(_))
                    ))
            );
        }
        harness.get_by_label("Project settings").click();
        harness.run();
        harness.run();
        let asked = drain_asks(harness.state_mut());
        assert!(
            asked.iter().any(|(_, query)| matches!(
                query,
                Query::Workspace(WorkspaceQuery::GetProjectAccess(target))
                    if target.project.as_str() == "p"
            )),
            "{asked:?}"
        );
    }

    #[test]
    fn missing_project_access_is_not_read_again_until_a_workspace_change_or_settings_open() {
        use egui_kittest::kittest::Queryable;
        use workbench_protocol::errors::{ErrorCode, RetryAdvice};

        let mut harness = screen(false);
        let take_access = |screen: &mut Screen| {
            drain_asks(screen)
                .into_iter()
                .filter_map(|(tag, query)| match query {
                    Query::Workspace(WorkspaceQuery::GetProjectAccess(target))
                        if target.project.as_str() == "p" =>
                    {
                        Some(tag)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let refuse_access = |screen: &mut Screen, tag| {
            screen.feature.reply(
                tag,
                FeatureReply::Query(Err(FeatureError::new("unknown project")
                    .with_code(ErrorCode::NotFound)
                    .with_retry(RetryAdvice::Never))),
            );
        };

        // A listed project can have no corresponding access record.
        harness.run();
        let tags = take_access(harness.state_mut());
        let [tag] = tags.as_slice() else {
            panic!("expected one initial access read, got {tags:?}");
        };
        refuse_access(harness.state_mut(), *tag);
        for _ in 0..3 {
            harness.run();
            assert!(take_access(harness.state_mut()).is_empty());
        }

        harness
            .state_mut()
            .feature
            .event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
                revision: Revision(2),
            }));
        harness.run();
        let tags = take_access(harness.state_mut());
        let [tag] = tags.as_slice() else {
            panic!("expected one access read after the workspace change, got {tags:?}");
        };
        refuse_access(harness.state_mut(), *tag);

        harness.get_by_label("Project settings").click();
        harness.run();
        harness.run();
        assert_eq!(take_access(harness.state_mut()).len(), 1);
    }

    // Given: a trust change and a rename waiting for an access that stayed Busy
    // When: the access is read again later, for another reason, and answered
    // Then: neither is sent, since the person did not ask for them with that read
    #[test]
    fn what_waited_for_an_access_that_gave_up_is_not_sent_by_a_later_read() {
        let mut feature = WorkspaceFeature::default();
        feature.ask_trust("p", TrustLevel::Approved);
        feature.ask_project("p", ProjectIntent::Rename("renamed".into()));
        let mut tag = query_kinds(&feature.take_outbox())[0].0;
        for _ in 0..=MAX_BUSY_RETRIES {
            feature.on_reply(tag, FeatureReply::Query(Err(busy())));
            if let Some((next, _)) = query_kinds(&feature.take_outbox()).first() {
                tag = *next;
            }
        }
        assert!(feature.notice().is_some());

        feature.absent_access.remove("p");
        feature.want_access("p");
        let tag = query_kinds(&feature.take_outbox())[0].0;
        feature.on_reply(tag, access_reply(9));
        assert!(
            feature
                .take_outbox()
                .iter()
                .all(|out| matches!(out, Outgoing::Query(..))),
            "no command is sent"
        );
    }

    // Given: a project command the core refused as Busy
    // When: the refusal arrives
    // Then: it is shown and the command is not sent again
    #[test]
    fn a_busy_command_is_shown_and_never_sent_again() {
        let mut feature = WorkspaceFeature::default();
        feature.ask_project("p", ProjectIntent::Rename("renamed".into()));
        let tag = query_kinds(&feature.take_outbox())[0].0;
        feature.on_reply(tag, access_reply(9));
        let (tag, _) = only_command(feature.take_outbox());
        feature.on_reply(tag, FeatureReply::Command(Err(busy())));
        assert_eq!(
            feature.notice(),
            Some("the shared sidebar is being saved; read it again")
        );
        assert!(
            feature
                .take_outbox()
                .iter()
                .all(|out| matches!(out, Outgoing::Query(..)))
        );
    }

    #[test]
    fn a_rename_is_sent_with_the_revision_the_core_reported() {
        let mut feature = WorkspaceFeature::default();
        feature.ask("t1", Intent::Rename("new".into()));
        let outbox = feature.take_outbox();
        let [Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetThreadDetail(target)))] =
            outbox.as_slice()
        else {
            panic!("{outbox:?}")
        };
        assert_eq!(target.thread, thread("t1"));
        feature.reply(*tag, detail_reply(detail("t1", 42, "t1")));
        let (_, command) = only_command(feature.take_outbox());
        let WorkspaceCommand::RenameThread(rename) = command else {
            panic!("{command:?}")
        };
        assert_eq!(
            (rename.title.as_str(), rename.expected_revision),
            ("new", Revision(42))
        );
    }

    #[test]
    fn trust_is_sent_with_the_revision_of_the_access_the_core_reported() {
        let mut feature = WorkspaceFeature::default();
        feature.ask_trust("p", TrustLevel::Approved);
        let outbox = feature.take_outbox();
        let [Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetProjectAccess(_)))] =
            outbox.as_slice()
        else {
            panic!("{outbox:?}")
        };
        let access = ProjectAccessView {
            project: workbench_protocol::ids::ProjectId::new("p").unwrap(),
            name: "p".into(),
            root: "/p".into(),
            trust: TrustLevel::Unapproved,
            allowed_directories: Vec::new(),
            revision: Revision(9),
        };
        feature.on_reply(
            *tag,
            FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::ProjectAccess(
                Box::new(access),
            )))),
        );
        let outbox = feature.take_outbox();
        let [Outgoing::Command(_, Command::Workspace(WorkspaceCommand::SetProjectTrust(c)))] =
            outbox.as_slice()
        else {
            panic!("{outbox:?}")
        };
        assert_eq!(c.trust, TrustLevel::Approved);
        assert_eq!(c.expected_revision, Revision(9));
    }

    // Given: a project whose access (with its role configuration at a revision) the core reported
    // When: `cheap` is selected, the core accepts it, and the operation ends first as a failure
    //       and then as a success (the end arriving before the reply is covered too)
    // Then: the command quotes the revision the project reported; the dialog is busy until the
    //       end; a failure shows the core's reason, a success confirms, and both read the
    //       project again
    #[test]
    fn selecting_a_role_configuration_quotes_the_reported_revision_and_ends_with_the_event() {
        use workbench_protocol::errors::ErrorCode;
        use workbench_protocol::ids::OperationId;
        use workbench_protocol::namespaces::settings::{
            ProjectRoleProfileReply, ProjectRoleProfileView, SettingsOperationKind,
            SettingsOperationView, SettingsResult, SettingsRevision,
        };
        use workbench_protocol::operation::{OperationState, OperationView};

        let revision = SettingsRevision::from_bytes(&[7; 32]);
        let role_reply = |view: ProjectRoleProfileView| {
            FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProjectRoleProfile(
                ProjectRoleProfileReply {
                    project: workbench_protocol::ids::ProjectId::new("p").unwrap(),
                    view: Some(view),
                },
            ))))
        };
        let view = ProjectRoleProfileView {
            selected: None,
            effective: "default".into(),
            problem: None,
            candidates: vec!["cheap".into()],
            revision: revision.clone(),
        };
        let operation = |id: &str, state| SettingsOperationView {
            route_append: None,
            operation: OperationView {
                operation_id: OperationId::new(id).unwrap(),
                state,
                revision: Revision(1),
                result: None,
            },
            kind: SettingsOperationKind::SetProjectRoleProfile,
            revision: None,
            message: Some("the project file changed".into()),
        };
        let sent = |feature: &mut WorkspaceFeature| {
            let outbox = feature.take_outbox();
            let [
                Outgoing::Command(
                    tag,
                    Command::Settings(SettingsCommand::SetProjectRoleProfile(c)),
                ),
            ] = outbox.as_slice()
            else {
                panic!("{outbox:?}")
            };
            (*tag, c.clone())
        };
        let accepted = |id: &str| {
            FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Settings(
                SettingsResult::Operation(operation(id, OperationState::Pending)),
            ))))
        };

        let mut feature = WorkspaceFeature::default();
        let project = workbench_protocol::ids::ProjectId::new("p").unwrap();
        feature.dialog = Some(Dialog::Settings(project));
        let read_role_profile = |feature: &mut WorkspaceFeature| {
            feature.ensure_role_profile();
            let outbox = feature.take_outbox();
            let [
                Outgoing::Query(tag, Query::Settings(SettingsQuery::GetProjectRoleProfile { .. })),
            ] = outbox.as_slice()
            else {
                panic!("{outbox:?}")
            };
            *tag
        };
        let tag = read_role_profile(&mut feature);
        assert!(
            feature.role_profile_state("p").is_none(),
            "nothing to choose yet"
        );
        feature.on_reply(tag, role_reply(view.clone()));
        feature.ask_project("p", ProjectIntent::SelectRoleProfile(Some("cheap".into())));
        let (tag, command) = sent(&mut feature);
        assert_eq!(command.profile.as_deref(), Some("cheap"));
        assert_eq!(command.expected_project_config_revision, revision);
        assert!(feature.role_profile_busy("p"), "waiting for the reply");
        feature.on_reply(tag, accepted(command.operation_id.as_str()));
        assert!(feature.role_profile_busy("p"), "waiting for the end");

        feature.role_profile_ended(&operation(
            command.operation_id.as_str(),
            OperationState::Failed {
                code: ErrorCode::StaleRevision,
            },
        ));
        assert!(!feature.role_profile_busy("p"));
        assert_eq!(feature.notice(), Some("the project file changed"));
        assert!(
            feature.role_profile_state("p").is_none(),
            "what was read is dropped, and the choice stays disabled until it is read again"
        );
        let tag = read_role_profile(&mut feature);
        feature.on_reply(tag, role_reply(view.clone()));

        // The end arrives before the reply that names the operation.
        feature.ask_project("p", ProjectIntent::SelectRoleProfile(None));
        let (tag, command) = sent(&mut feature);
        feature.role_profile_ended(&operation(
            command.operation_id.as_str(),
            OperationState::Ready,
        ));
        assert!(feature.role_profile_busy("p"), "the reply has not arrived");
        feature.on_reply(tag, accepted(command.operation_id.as_str()));
        assert!(!feature.role_profile_busy("p"));
        assert_eq!(
            feature.confirmation(),
            Some("the role configuration was saved")
        );
        assert_eq!(command.profile, None);
    }

    // Given: a project dialog that has read the project's role configuration
    // When: the user configuration changes (a New profile was created) and the dialog is drawn
    // Then: the dialog's project is read again, and the new candidate shows once answered;
    //       a reply to the earlier read is not used, and no other project is read
    #[test]
    fn a_profile_created_while_the_dialog_is_open_becomes_a_candidate() {
        use workbench_protocol::namespaces::settings::{
            ProjectRoleProfileReply, ProjectRoleProfileView, SettingsRevision,
        };
        let view = |candidates: &[&str]| ProjectRoleProfileView {
            selected: None,
            effective: "default".into(),
            problem: None,
            candidates: candidates.iter().map(|c| (*c).to_owned()).collect(),
            revision: SettingsRevision::from_bytes(&[7; 32]),
        };
        let reply = |view| {
            FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProjectRoleProfile(
                ProjectRoleProfileReply {
                    project: workbench_protocol::ids::ProjectId::new("p").unwrap(),
                    view: Some(view),
                },
            ))))
        };
        let mut feature = WorkspaceFeature::default();
        feature.ensure_role_profile();
        assert!(
            feature.take_outbox().is_empty(),
            "no dialog, nothing is read"
        );

        feature.dialog = Some(Dialog::Settings(
            workbench_protocol::ids::ProjectId::new("p").unwrap(),
        ));
        feature.ensure_role_profile();
        let outbox = feature.take_outbox();
        let [Outgoing::Query(first, Query::Settings(SettingsQuery::GetProjectRoleProfile { .. }))] =
            outbox.as_slice()
        else {
            panic!("{outbox:?}")
        };
        let first = *first;
        feature.ensure_role_profile();
        assert!(feature.take_outbox().is_empty(), "asked once while waiting");

        feature.invalidate_role_profiles();
        feature.on_reply(first, reply(view(&["cheap"])));
        assert!(
            feature.role_profile_state("p").is_none(),
            "the answer to the earlier read is not used"
        );
        feature.ensure_role_profile();
        let outbox = feature.take_outbox();
        let [Outgoing::Query(second, _)] = outbox.as_slice() else {
            panic!("{outbox:?}")
        };
        feature.on_reply(*second, reply(view(&["cheap", "made-now"])));
        let Some(RoleProfileState::Ready(shown)) = feature.role_profile_state("p") else {
            panic!("the role configuration was read")
        };
        assert_eq!(shown.candidates, ["cheap", "made-now"]);
    }

    // Given: a project dialog that has read its role configuration, through the feature set
    // When: the core's settings change (a New profile was saved) and the event is delivered
    // Then: the dialog's project is read again and the created profile is a candidate
    #[test]
    fn a_settings_change_event_makes_the_dialog_read_its_project_again() {
        use workbench_protocol::events::UiEvent;
        use workbench_protocol::namespaces::settings::{
            ProjectRoleProfileReply, ProjectRoleProfileView, SettingsEvent, SettingsRevision,
        };
        let view = |candidates: &[&str]| ProjectRoleProfileView {
            selected: None,
            effective: "default".into(),
            problem: None,
            candidates: candidates.iter().map(|c| (*c).to_owned()).collect(),
            revision: SettingsRevision::from_bytes(&[7; 32]),
        };
        let reply = |view| {
            FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ProjectRoleProfile(
                ProjectRoleProfileReply {
                    project: workbench_protocol::ids::ProjectId::new("p").unwrap(),
                    view: Some(view),
                },
            ))))
        };
        let mut features = super::super::Features::default();
        let workspace = features.workspace_mut().expect("the workspace feature");
        workspace.dialog = Some(Dialog::Settings(
            workbench_protocol::ids::ProjectId::new("p").unwrap(),
        ));
        workspace.ensure_role_profile();
        let outbox = workspace.take_outbox();
        let [Outgoing::Query(tag, _)] = outbox.as_slice() else {
            panic!("{outbox:?}")
        };
        workspace.on_reply(*tag, reply(view(&["cheap"])));

        features.event(&UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
            revision: SettingsRevision::from_bytes(&[9; 32]),
            applied_revision: None,
        }));
        let workspace = features.workspace_mut().expect("the workspace feature");
        assert!(workspace.role_profile_state("p").is_none());
        workspace.ensure_role_profile();
        let outbox = workspace.take_outbox();
        let [Outgoing::Query(tag, _)] = outbox.as_slice() else {
            panic!("{outbox:?}")
        };
        workspace.on_reply(*tag, reply(view(&["cheap", "made-now"])));
        let Some(RoleProfileState::Ready(shown)) = workspace.role_profile_state("p") else {
            panic!("the role configuration was read again")
        };
        assert_eq!(shown.candidates, ["cheap", "made-now"]);
    }

    fn access_reply(revision: u64) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::ProjectAccess(
            Box::new(ProjectAccessView {
                project: workbench_protocol::ids::ProjectId::new("p").unwrap(),
                name: "p".into(),
                root: "/p".into(),
                trust: TrustLevel::Unapproved,
                allowed_directories: Vec::new(),
                revision: Revision(revision),
            }),
        ))))
    }

    fn applied(changed: bool) -> WorkspaceResult {
        WorkspaceResult::Applied(Applied {
            revision: Revision(2),
            changed,
            project: None,
        })
    }

    // Given: the project forms of the sidebar
    // When: a project is registered and the core applies it, and then refuses another
    // Then: the command carries exactly the typed name and directory, the applied
    //       result is confirmed, and the refusal is shown with the core's reason
    #[test]
    fn registering_a_project_sends_its_name_and_directory_and_shows_the_outcome() {
        let mut feature = WorkspaceFeature::default();
        feature.register_project(" repo ", " /work/repo ");
        let (tag, command) = only_command(feature.take_outbox());
        let WorkspaceCommand::RegisterProject(register) = command else {
            panic!("a registration was expected");
        };
        assert_eq!(
            (register.name.as_str(), register.path.as_str()),
            ("repo", "/work/repo")
        );
        feature.on_reply(tag, command_reply(applied(true)));
        assert_eq!(feature.confirmation(), Some("the project was registered"));
        assert!(feature.notice().is_none());

        feature.register_project("again", "relative");
        let (tag, _) = only_command(feature.take_outbox());
        feature.on_reply(
            tag,
            command_reply(WorkspaceResult::Rejected(WorkspaceRejection::InvalidPath {
                reason: "the path is not absolute".into(),
            })),
        );
        assert_eq!(feature.notice(), Some("the path is not absolute"));
        assert!(feature.confirmation().is_none());
        assert!(feature.take_outbox().is_empty(), "nothing is sent twice");

        feature.register_project("", "/x");
        assert!(
            feature.take_outbox().is_empty(),
            "an empty name is not sent"
        );
        assert!(feature.notice().is_some());
    }

    // Given: a project whose access the core reported at revision 9
    // When: it is renamed, a directory is added and removed
    // Then: each command quotes revision 9; a refusal is shown with its reason and the
    //       access is read again; a lost reply is read back, not sent again
    #[test]
    fn project_rename_and_allowed_directories_quote_the_revision_and_show_the_outcome() {
        let mut feature = WorkspaceFeature::default();
        feature.ask_project("p", ProjectIntent::Rename("renamed".into()));
        let outbox = feature.take_outbox();
        let [Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetProjectAccess(_)))] =
            outbox.as_slice()
        else {
            panic!("{outbox:?}")
        };
        feature.on_reply(*tag, access_reply(9));
        let (tag, command) = only_command(feature.take_outbox());
        let WorkspaceCommand::RenameProject(rename) = command else {
            panic!("a rename was expected");
        };
        assert_eq!(
            (rename.name.as_str(), rename.expected_revision),
            ("renamed", Revision(9))
        );
        feature.on_reply(tag, command_reply(applied(true)));
        assert_eq!(
            feature.confirmation(),
            Some("the project settings were saved")
        );
        // The access is read again after the command, never patched.
        let outbox = feature.take_outbox();
        let [Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetProjectAccess(_)))] =
            outbox.as_slice()
        else {
            panic!("{outbox:?}")
        };
        feature.on_reply(*tag, access_reply(10));

        feature.ask_project(
            "p",
            ProjectIntent::AddDirectory {
                path: "/data".into(),
                trust: TrustLevel::Approved,
            },
        );
        let (tag, command) = only_command(feature.take_outbox());
        let WorkspaceCommand::UpdateAllowedDirectory(update) = command else {
            panic!("a directory update was expected");
        };
        assert_eq!(update.expected_revision, Revision(10));
        assert_eq!(
            update.action,
            AllowedDirectoryAction::Add {
                path: "/data".into(),
                trust: TrustLevel::Approved
            }
        );
        feature.on_reply(
            tag,
            command_reply(WorkspaceResult::Rejected(WorkspaceRejection::InvalidPath {
                reason: "the directory is nested in another".into(),
            })),
        );
        assert_eq!(feature.notice(), Some("the directory is nested in another"));
        assert!(feature.confirmation().is_none());
        let outbox = feature.take_outbox();
        let [Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetProjectAccess(_)))] =
            outbox.as_slice()
        else {
            panic!("{outbox:?}")
        };
        feature.on_reply(*tag, access_reply(11));

        feature.ask_project("p", ProjectIntent::RemoveDirectory("/data".into()));
        let (tag, command) = only_command(feature.take_outbox());
        assert!(matches!(
            command,
            WorkspaceCommand::UpdateAllowedDirectory(UpdateAllowedDirectory {
                action: AllowedDirectoryAction::Remove { .. },
                expected_revision: Revision(11),
                ..
            })
        ));
        feature.on_reply(
            tag,
            FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
        );
        assert!(feature.notice().unwrap().contains("not known"));
        let outbox = feature.take_outbox();
        assert!(
            matches!(
                outbox.as_slice(),
                [Outgoing::Query(
                    _,
                    Query::Workspace(WorkspaceQuery::GetProjectAccess(_))
                )]
            ),
            "the access is read back and nothing is sent again: {outbox:?}"
        );
    }

    #[test]
    fn what_is_known_is_not_asked_again_while_the_sidebar_draws() {
        let mut feature = WorkspaceFeature::default();
        feature.want_detail("t1");
        let tag = match feature.take_outbox().as_slice() {
            [Outgoing::Query(tag, _)] => *tag,
            other => panic!("{other:?}"),
        };
        feature.on_reply(tag, detail_reply(detail("t1", 1, "t1")));
        feature.want_detail("t1");
        assert!(feature.take_outbox().is_empty());
    }

    #[test]
    fn archive_and_pin_use_the_counters_of_the_family() {
        let mut feature = WorkspaceFeature {
            stale: true,
            ..WorkspaceFeature::default()
        };
        feature.refresh_if_stale();
        let Outgoing::Query(families_tag, _) = feature.take_outbox().remove(0) else {
            panic!()
        };
        feature.reply(families_tag, families(vec![family("root", 5, 7)]));
        feature.ask("fork", Intent::Archive(true));
        let Outgoing::Query(detail_tag, _) = feature.take_outbox().remove(0) else {
            panic!()
        };
        feature.reply(detail_tag, detail_reply(detail("fork", 1, "root")));
        let (_, command) = only_command(feature.take_outbox());
        let WorkspaceCommand::SetFamilyArchived(archive) = command else {
            panic!("{command:?}")
        };
        assert_eq!(archive.expected_revision, Revision(5));
        assert_eq!(archive.thread, thread("fork"));

        feature.ask("fork", Intent::Pin(true));
        let (_, command) = only_command(feature.take_outbox());
        let WorkspaceCommand::SetFamilyPinned(pin) = command else {
            panic!("{command:?}")
        };
        assert_eq!(pin.expected_revision, Revision(7));
    }

    #[test]
    fn every_page_of_the_family_list_is_read() {
        let mut feature = WorkspaceFeature {
            stale: true,
            ..WorkspaceFeature::default()
        };
        feature.refresh_if_stale();
        let Outgoing::Query(first, Query::Workspace(WorkspaceQuery::ListFamilies(page))) =
            feature.take_outbox().remove(0)
        else {
            panic!()
        };
        assert!(page.cursor.is_none());
        let cursor = workbench_protocol::ids::PageCursor::new("next").unwrap();
        feature.reply(
            first,
            FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Families(Page {
                items: (0..50).map(|n| family(&format!("a{n}"), 0, 0)).collect(),
                next_cursor: Some(cursor.clone()),
                snapshot_revision: Revision(1),
            })))),
        );
        // The first page does not settle the model: the next one is asked for.
        assert!(feature.model.families.is_empty());
        let Outgoing::Query(second, Query::Workspace(WorkspaceQuery::ListFamilies(page))) =
            feature.take_outbox().remove(0)
        else {
            panic!()
        };
        assert_eq!(page.cursor, Some(cursor));
        feature.reply(
            second,
            families((0..3).map(|n| family(&format!("b{n}"), 0, 0)).collect()),
        );
        assert_eq!(feature.model.families.len(), 53);
        assert!(feature.take_outbox().is_empty());
    }

    #[test]
    fn an_archived_family_is_restored_with_the_archive_counter_and_identity() {
        let mut feature = WorkspaceFeature::default();
        let mut view = family("root", 5, 7);
        view.membership_epoch = 3;
        view.archived = true;
        feature.model.families.insert("root".into(), view);
        let mut archived = detail("t1", 1, "root");
        archived.archived = true;
        feature.model.details.insert("t1".into(), archived);
        feature.ask("t1", Intent::Archive(false));
        let (_, command) = only_command(feature.take_outbox());
        let WorkspaceCommand::SetFamilyArchived(restore) = command else {
            panic!("{command:?}")
        };
        assert!(!restore.archived);
        assert_eq!(restore.expected_revision, Revision(5));
        assert_eq!(restore.expected_family.membership_epoch, 3);
        assert_eq!(restore.expected_family.key, thread("root"));
    }

    #[test]
    fn an_intent_survives_until_its_detail_is_known() {
        let mut feature = WorkspaceFeature::default();
        feature.intents.insert("t1".into(), Intent::Pin(true));
        feature.send_intent("t1");
        assert!(feature.take_outbox().is_empty());
        assert!(feature.intents.contains_key("t1"));
    }

    #[test]
    fn a_conflict_is_shown_and_refetched_and_never_retried_blindly() {
        let mut feature = WorkspaceFeature::default();
        feature
            .model
            .details
            .insert("t1".into(), detail("t1", 1, "t1"));
        feature.ask("t1", Intent::Rename("x".into()));
        let (tag, _) = only_command(feature.take_outbox());
        feature.reply(
            tag,
            command_reply(WorkspaceResult::Rejected(WorkspaceRejection::Conflict {
                expected: Revision(1),
                actual: Revision(2),
            })),
        );
        assert_eq!(
            feature.presses.view("t1", presses::Control::Rename).lines,
            ["Not renamed: changed elsewhere meanwhile; look again and retry"]
        );
        assert!(
            feature.model.details.is_empty(),
            "the stale decision basis is dropped"
        );
        assert!(
            matches!(
                feature.take_outbox().as_slice(),
                [Outgoing::Query(
                    _,
                    Query::Workspace(WorkspaceQuery::GetThreadDetail(_))
                )]
            ),
            "only a fresh read is sent, never the conflicted command"
        );
        feature.refresh_if_stale();
        assert!(matches!(
            feature.take_outbox().as_slice(),
            [
                Outgoing::Query(_, Query::Workspace(WorkspaceQuery::ListFamilies(_))),
                Outgoing::Query(_, Query::Workspace(WorkspaceQuery::ListProjects(_)))
            ]
        ));
    }

    fn project(id: &str, name: &str) -> ProjectSummary {
        ProjectSummary {
            id: workbench_protocol::ids::ProjectId::new(id).unwrap(),
            display_name: name.into(),
            thread_count: 0,
            revision: Revision(1),
        }
    }

    fn projects_page(items: Vec<ProjectSummary>, next: Option<&str>) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Projects(Page {
            items,
            next_cursor: next
                .map(|cursor| workbench_protocol::ids::PageCursor::new(cursor).unwrap()),
            snapshot_revision: Revision(1),
        }))))
    }

    /// The tag of the only `ListProjects` query in `outbox`, and the cursor it asks from.
    fn projects_query(outbox: &[Outgoing]) -> (u64, Option<String>) {
        let mut found = outbox.iter().filter_map(|outgoing| match outgoing {
            Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListProjects(page))) => {
                Some((*tag, page.cursor.as_ref().map(|c| c.as_str().to_owned())))
            }
            _ => None,
        });
        let query = found.next().expect("the projects are listed");
        assert!(found.next().is_none(), "listed once: {outbox:?}");
        query
    }

    fn names(feature: &WorkspaceFeature) -> Vec<String> {
        feature
            .model
            .projects
            .iter()
            .flatten()
            .map(|p| p.display_name.clone())
            .collect()
    }

    // Given: a sidebar that has not read anything yet
    // When: it refreshes and the core lists the projects over two pages, then says the
    //       workspace changed
    // Then: both pages make the list, and the change lists them again
    #[test]
    fn refresh_lists_projects_over_every_page_and_a_workspace_change_lists_them_again() {
        let mut feature = WorkspaceFeature {
            stale: true,
            ..WorkspaceFeature::default()
        };
        feature.refresh_if_stale();
        let (tag, cursor) = projects_query(&feature.take_outbox());
        assert!(cursor.is_none());
        feature.reply(tag, projects_page(vec![project("p1", "one")], Some("next")));
        assert!(
            feature.model.projects.is_none(),
            "a first page is not the list"
        );
        let (tag, cursor) = projects_query(&feature.take_outbox());
        assert_eq!(cursor.as_deref(), Some("next"));
        feature.reply(tag, projects_page(vec![project("p2", "two")], None));
        assert_eq!(names(&feature), ["one", "two"]);

        feature.event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
            revision: Revision(5),
        }));
        // The family listing of the first refresh is still unanswered.
        let families = feature
            .inflight
            .iter()
            .find_map(|(tag, what)| matches!(what, Inflight::Families(_)).then_some(*tag))
            .unwrap();
        feature.reply(families, families_reply_empty());
        feature.refresh_if_stale();
        let (tag, _) = projects_query(&feature.take_outbox());
        feature.reply(tag, projects_page(vec![project("p1", "renamed")], None));
        assert_eq!(names(&feature), ["renamed"]);
    }

    #[test]
    fn a_project_continuation_reply_from_before_reset_cannot_replace_the_new_listing() {
        let mut feature = WorkspaceFeature {
            stale: true,
            ..WorkspaceFeature::default()
        };
        feature.refresh_if_stale();
        let (first_page, _) = projects_query(&feature.take_outbox());
        feature.reply(
            first_page,
            projects_page(vec![project("old-first", "old first")], Some("old-next")),
        );
        let (old_continuation, old_cursor) = projects_query(&feature.take_outbox());
        assert_eq!(old_cursor.as_deref(), Some("old-next"));

        feature.reset();
        feature.refresh_if_stale();
        let (new_listing, new_cursor) = projects_query(&feature.take_outbox());
        assert!(
            new_cursor.is_none(),
            "the new listing starts at its first page"
        );

        feature.reply(
            old_continuation,
            projects_page(vec![project("old-last", "old last")], None),
        );
        assert!(
            feature.model.projects.is_none(),
            "the old continuation must not publish its partial listing"
        );
        assert!(
            feature.listing_projects,
            "the in-progress listing belongs to the post-reset request"
        );

        feature.reply(
            new_listing,
            projects_page(vec![project("new", "new")], None),
        );
        assert_eq!(names(&feature), ["new"]);
    }

    fn families_reply_empty() -> FeatureReply {
        families(Vec::new())
    }

    fn summary(id: &str, state: ThreadState) -> workbench_protocol::views::ThreadSummary {
        workbench_protocol::views::ThreadSummary {
            archived: false,
            pinned: false,
            tree: None,
            id: thread(id),
            project: workbench_protocol::ids::ProjectId::new("p").unwrap(),
            title: id.into(),
            state,
            lead_thread: None,
            branch_origin: None,
            lane: false,
            lane_delivery_scan_stalled: false,
            plan_progress: None,
            reminders: None,
            revision: Revision(1),
            updated_at: workbench_protocol::wire::UnixMillis(1),
        }
    }

    fn run(id: &str, thread_id: &str, phase: RunPhase) -> RunSummary {
        RunSummary {
            id: RunId::new(id).unwrap(),
            thread: thread(thread_id),
            parent_run: None,
            role: RunRole::Orchestrator,
            context: None,
            phase,
            waiting_kind: None,
            idle_compact_due_at: None,
            automatic_wake_failure: None,
            revision: Revision(1),
        }
    }

    /// Threads with one root run each, in the given phase. The summary says Running
    /// whenever the run has not ended, as the core's does.
    fn cache_with(phases: &[(&str, RunPhase)]) -> Cache {
        let mut cache = Cache::default();
        for &(id, phase) in phases {
            let state = match phase {
                RunPhase::Done | RunPhase::Cancelled => ThreadState::Idle,
                RunPhase::Failed => ThreadState::Failed,
                _ => ThreadState::Running,
            };
            cache.threads.insert(id.into(), summary(id, state));
            let root = format!("{id}-root");
            cache.runs.insert(root.clone(), run(&root, id, phase));
        }
        cache
    }

    fn showing(thread_id: Option<&str>) -> Selection {
        Selection {
            project: Some(workbench_protocol::ids::ProjectId::new("p").unwrap()),
            thread: thread_id.map(thread),
        }
    }

    /// One composition pass as the dock runs it for a feature whose tab is hidden.
    fn pass(feature: &mut WorkspaceFeature, cache: &Cache, selection: &Selection, changed: bool) {
        let mut frame = super::super::FeatureFrame::default();
        let mut data = super::super::DataInbox::default();
        let mut ctx = FeatureContext {
            feature: FeatureId::Workspace,
            view: super::super::FeatureView {
                reads_held: false,
                connected: true,
                capabilities: &[],
                cache,
                selection,
            },
            frame: &mut frame,
            data: &mut data,
        };
        if changed {
            feature.selection_changed(&mut ctx);
        }
        let hidden = Visibility {
            available: true,
            expanded: false,
            minimized: false,
        };
        feature.maintain(&mut ctx, hidden);
        // The composer's reminder summary of the shown thread is the one read a pass may ask
        // for; noting a thread unread sends nothing of its own.
        let reads: Vec<_> = frame
            .actions
            .iter()
            .map(|action| match &action.request {
                super::super::FeatureRequest::Query(
                    workbench_protocol::queries::Query::Conversation(
                        workbench_protocol::conversation::ConversationQuery::ListReminders(list),
                    ),
                ) => Some(&list.thread),
                _ => None,
            })
            .collect();
        assert!(
            reads.len() <= 1 && reads.iter().all(|read| *read == selection.thread.as_ref()),
            "noting unread sends nothing: {:?}",
            frame.actions
        );
    }

    // Given: two running threads while "a" is shown
    // When: both stop, then "b" is opened, then "b" runs and stops while it is shown
    // Then: only "b" becomes unread, opening it clears that, and stopping while shown
    //       leaves it read
    #[test]
    fn a_thread_that_stops_while_another_is_shown_is_unread_until_it_is_opened() {
        let mut feature = WorkspaceFeature::default();
        let running = cache_with(&[("a", RunPhase::Running), ("b", RunPhase::Running)]);
        let stopped = cache_with(&[("a", RunPhase::Done), ("b", RunPhase::Done)]);
        pass(&mut feature, &running, &showing(Some("a")), true);
        pass(&mut feature, &stopped, &showing(Some("a")), false);
        assert_eq!(feature.unread().iter().collect::<Vec<_>>(), ["b"]);

        pass(&mut feature, &stopped, &showing(Some("b")), true);
        assert!(feature.unread().is_empty());

        let b_runs = cache_with(&[("a", RunPhase::Done), ("b", RunPhase::Running)]);
        pass(&mut feature, &b_runs, &showing(Some("b")), false);
        pass(&mut feature, &stopped, &showing(Some("b")), false);
        assert!(feature.unread().is_empty());
    }

    // Given: three running threads while none of them is shown
    // When: one finishes its turn and waits for the user (the core's summary still says
    //       Running), one fails and one is cancelled
    // Then: the first two are unread and the cancelled one is not, as in the embedded
    //       workbench
    #[test]
    fn a_finished_turn_and_a_failure_are_unread_but_a_cancelled_run_is_not() {
        let mut feature = WorkspaceFeature::default();
        let selection = showing(Some("other"));
        pass(
            &mut feature,
            &cache_with(&[
                ("turn", RunPhase::Running),
                ("fail", RunPhase::Running),
                ("stop", RunPhase::Running),
            ]),
            &selection,
            true,
        );
        let ended = cache_with(&[
            ("turn", RunPhase::WaitingForUser),
            ("fail", RunPhase::Failed),
            ("stop", RunPhase::Cancelled),
        ]);
        assert_eq!(ended.threads["turn"].state, ThreadState::Running);
        pass(&mut feature, &ended, &selection, false);
        assert_eq!(
            feature.unread().iter().collect::<Vec<_>>(),
            ["fail", "turn"]
        );
    }

    // Given: a thread whose root run was stopped while a subagent of it runs on
    // When: the subagent finishes while another thread is shown
    // Then: the thread stays stopped and is not unread
    #[test]
    fn a_stopped_root_is_not_unread_when_its_subagents_finish() {
        let mut feature = WorkspaceFeature::default();
        let selection = showing(Some("other"));
        let mut cache = cache_with(&[("t", RunPhase::Cancelled)]);
        let mut subagent = run("sub", "t", RunPhase::Running);
        subagent.parent_run = Some(RunId::new("t-root").unwrap());
        cache.runs.insert("sub".into(), subagent.clone());
        pass(&mut feature, &cache, &selection, true);
        subagent.phase = RunPhase::Done;
        cache.runs.insert("sub".into(), subagent);
        pass(&mut feature, &cache, &selection, false);
        assert!(feature.unread().is_empty());
    }

    // Given: an unread thread and a running one
    // When: a new snapshot replaces the projection with both idle
    // Then: the unread thread stays unread and the snapshot invents no other
    #[test]
    fn a_reset_keeps_what_is_unread_and_invents_nothing() {
        let mut feature = WorkspaceFeature::default();
        let selection = showing(None);
        pass(
            &mut feature,
            &cache_with(&[("a", RunPhase::Running), ("b", RunPhase::Running)]),
            &selection,
            true,
        );
        pass(
            &mut feature,
            &cache_with(&[("a", RunPhase::Done), ("b", RunPhase::Running)]),
            &selection,
            false,
        );
        feature.reset();
        pass(
            &mut feature,
            &cache_with(&[("a", RunPhase::Done), ("b", RunPhase::Done)]),
            &selection,
            false,
        );
        assert_eq!(feature.unread().iter().collect::<Vec<_>>(), ["a"]);
    }

    struct Screen {
        feature: WorkspaceFeature,
        cache: Cache,
        selection: Selection,
        frame: super::super::FeatureFrame,
        data: super::super::DataInbox,
        invisible: bool,
    }

    fn draw(ui: &mut egui::Ui, screen: &mut Screen) {
        let Screen {
            feature,
            cache,
            selection,
            frame,
            data,
            invisible,
        } = screen;
        let mut ctx = FeatureContext {
            feature: FeatureId::Workspace,
            view: super::super::FeatureView {
                reads_held: false,
                connected: true,
                capabilities: &[],
                cache,
                selection,
            },
            frame,
            data,
        };
        if *invisible {
            let mut hidden = ui.new_child(egui::UiBuilder::new().invisible());
            feature.render_selector(&mut hidden, &mut ctx);
        } else {
            feature.render_selector(ui, &mut ctx);
        }
    }

    fn screen(invisible: bool) -> egui_kittest::Harness<'static, Screen> {
        let mut cache = Cache::default();
        cache.projects.insert("p".into(), project("p", "evorch"));
        egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(480.0, 640.0))
            .build_ui_state(
                draw,
                Screen {
                    feature: WorkspaceFeature::default(),
                    cache,
                    selection: showing(None),
                    frame: super::super::FeatureFrame::default(),
                    data: super::super::DataInbox::default(),
                    invisible,
                },
            )
    }

    fn registrations(screen: &Screen) -> Vec<(String, String)> {
        screen
            .frame
            .actions
            .iter()
            .filter_map(|action| match &action.request {
                super::super::FeatureRequest::Command(Command::Workspace(
                    WorkspaceCommand::RegisterProject(register),
                )) => Some((register.name.clone(), register.path.clone())),
                _ => None,
            })
            .collect()
    }

    // Given: the Projects tab
    // When: "Add project" on the toolbar is clicked and the modal is filled in and confirmed
    // Then: the core is asked to register exactly the typed name and directory
    #[test]
    fn the_toolbar_add_dialog_registers_the_typed_project() {
        use egui_kittest::kittest::Queryable;
        let mut harness = screen(false);
        harness.run();
        harness.get_by_label("Add project").click();
        harness.run();
        assert!(harness.query_by_label("New project").is_some());
        for (label, text) in [("Project name", "repo"), ("Project path", "/work/repo")] {
            harness.get_by_label(label).focus();
            harness.run();
            harness.get_by_label(label).type_text(text);
            harness.run();
        }
        harness.get_by_label("Add").click();
        harness.run();
        assert_eq!(
            registrations(harness.state()),
            [("repo".to_owned(), "/work/repo".to_owned())]
        );
    }

    // Given: the New project modal
    // When: the path is typed with a leading `~` and confirmed
    // Then: the core is asked for the home directory's path while the field still shows `~`
    #[test]
    fn a_tilde_path_is_sent_as_the_home_directory_and_shown_as_typed() {
        use egui_kittest::kittest::Queryable;
        let mut harness = screen(false);
        harness.state_mut().feature.host.home = Some("/home/u".into());
        harness.state_mut().feature.dialog = Some(Dialog::AddProject);
        harness.run();
        for (label, text) in [("Project name", "repo"), ("Project path", "~/src/repo")] {
            harness.get_by_label(label).focus();
            harness.run();
            harness.get_by_label(label).type_text(text);
            harness.run();
        }
        if let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") {
            let mut path = std::path::PathBuf::from(path);
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            path.set_file_name(format!("{stem}-new-project.png"));
            crate::theme::install(&harness.ctx);
            harness.run();
            harness.render().unwrap().save(path).unwrap();
        }
        harness.get_by_label("Add").click();
        harness.run();
        assert_eq!(
            registrations(harness.state()),
            [("repo".to_owned(), "/home/u/src/repo".to_owned())]
        );
        assert_eq!(
            harness.get_by_label("Project path").value().as_deref(),
            Some("~/src/repo")
        );
    }

    /// A chooser that answers at once with a fixed folder, or with a cancel.
    struct Answers(Option<std::path::PathBuf>);

    impl folder_picker::FolderPicker for Answers {
        fn pick(&self, done: Box<dyn FnOnce(Option<std::path::PathBuf>) + Send>) {
            done(self.0.clone());
        }
    }

    fn choose_with(answer: Option<&str>, typed: &str) -> Option<String> {
        use egui_kittest::kittest::Queryable;
        let mut harness = screen(false);
        harness.state_mut().feature.host.picker =
            std::sync::Arc::new(Answers(answer.map(Into::into)));
        harness.state_mut().feature.dialog = Some(Dialog::AddProject);
        harness.run();
        harness.get_by_label("Project path").focus();
        harness.run();
        harness.get_by_label("Project path").type_text(typed);
        harness.run();
        harness.get_by_label("Select folder").click();
        harness.run();
        harness.get_by_label("Project path").value()
    }

    // Given: the New project modal with a path typed in, and a folder chooser
    // When: the Select folder button is pressed and the chooser picks a folder, or is cancelled
    // Then: the picked folder replaces the path; a cancel leaves it as it was
    #[test]
    fn the_select_folder_button_fills_the_path_and_a_cancel_keeps_it() {
        assert_eq!(
            choose_with(Some("/picked/dir"), "/typed").as_deref(),
            Some("/picked/dir")
        );
        assert_eq!(choose_with(None, "/typed").as_deref(), Some("/typed"));
    }

    fn pick_folder(harness: &mut egui_kittest::Harness<'static, Screen>, folder: &str) {
        use egui_kittest::kittest::Queryable;
        harness.state_mut().feature.host.picker = std::sync::Arc::new(Answers(Some(folder.into())));
        harness.get_by_label("Select folder").click();
        harness.run();
    }

    fn name_field(harness: &egui_kittest::Harness<'static, Screen>) -> Option<String> {
        use egui_kittest::kittest::Queryable;
        harness.get_by_label("Project name").value()
    }

    // Given: the New project modal
    // When: a folder is picked
    // Then: the project name shows the folder's name and the path the folder, a name the person
    //       changed stays through a later pick, and an untouched default follows the later pick
    #[test]
    fn a_picked_folder_names_the_project_until_the_name_is_changed() {
        use egui_kittest::kittest::Queryable;
        let mut harness = screen(false);
        harness.state_mut().feature.dialog = Some(Dialog::AddProject);
        harness.run();
        assert_eq!(name_field(&harness).as_deref(), Some(""));

        pick_folder(&mut harness, "/work/my-repo");
        assert_eq!(name_field(&harness).as_deref(), Some("my-repo"));
        if std::env::var_os("EVORCH_CORE_CLIENT_CAPTURE").is_some() {
            crate::theme::install(&harness.ctx);
            harness.run();
            let mut path =
                std::path::PathBuf::from(std::env::var("EVORCH_CORE_CLIENT_CAPTURE").unwrap());
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            path.set_file_name(format!("{stem}-new-project-picked.png"));
            harness.render().unwrap().save(path).unwrap();
        }
        assert_eq!(
            harness.get_by_label("Project path").value().as_deref(),
            Some("/work/my-repo")
        );

        pick_folder(&mut harness, "/work/other-repo");
        assert_eq!(
            name_field(&harness).as_deref(),
            Some("other-repo"),
            "a default the person did not touch follows the folder"
        );

        harness.get_by_label("Project name").focus();
        harness.run();
        harness.get_by_label("Project name").type_text("-renamed");
        harness.run();
        assert_eq!(name_field(&harness).as_deref(), Some("other-repo-renamed"));
        pick_folder(&mut harness, "/work/third");
        assert_eq!(
            name_field(&harness).as_deref(),
            Some("other-repo-renamed"),
            "an edited name is kept"
        );

        harness.get_by_label("Add").click();
        harness.run();
        assert_eq!(
            registrations(harness.state()),
            [("other-repo-renamed".to_owned(), "/work/third".to_owned())]
        );
    }

    /// What the workspace feature navigates to in a pass over `cache`.
    fn navigations_of(feature: &mut WorkspaceFeature, cache: &Cache) -> Vec<Navigation> {
        let mut frame = super::super::FeatureFrame::default();
        let mut data = super::super::DataInbox::default();
        let selection = showing(None);
        let mut ctx = FeatureContext {
            feature: FeatureId::Workspace,
            view: super::super::FeatureView {
                reads_held: false,
                connected: true,
                capabilities: &[],
                cache,
                selection: &selection,
            },
            frame: &mut frame,
            data: &mut data,
        };
        feature.maintain(
            &mut ctx,
            Visibility {
                available: true,
                expanded: false,
                minimized: false,
            },
        );
        frame.navigation
    }

    // Given: a folder picked in the New project modal and the project created from it
    // When: the core applies the registration and the sidebar lists the new project
    // Then: a new chat for that project opens once, and the modal closes
    #[test]
    fn a_created_project_opens_a_new_chat_once_it_is_listed() {
        use egui_kittest::kittest::Queryable;
        let mut harness = screen(false);
        harness.state_mut().feature.dialog = Some(Dialog::AddProject);
        harness.run();
        pick_folder(&mut harness, "/work/my-repo");
        harness.get_by_label("Add").click();
        harness.run();
        let (tag, name, path) = harness
            .state()
            .frame
            .actions
            .iter()
            .find_map(|action| match &action.request {
                super::super::FeatureRequest::Command(Command::Workspace(
                    WorkspaceCommand::RegisterProject(register),
                )) => Some((action.tag, register.name.clone(), register.path.clone())),
                _ => None,
            })
            .expect("the registration was sent");
        assert_eq!((name.as_str(), path.as_str()), ("my-repo", "/work/my-repo"));

        let created = ProjectId::new("project-1").unwrap();
        harness.state_mut().feature.reply(
            tag,
            command_reply(WorkspaceResult::Applied(Applied {
                revision: Revision(1),
                changed: true,
                project: Some(created.clone()),
            })),
        );
        harness.run();
        assert!(
            harness.query_by_label("New project").is_none(),
            "the modal closed"
        );

        let mut cache = Cache::default();
        let state = harness.state_mut();
        assert!(
            navigations_of(&mut state.feature, &cache).is_empty(),
            "the chat of a project the sidebar does not list yet is not opened"
        );
        cache
            .projects
            .insert("project-1".into(), project("project-1", "my-repo"));
        assert_eq!(
            navigations_of(&mut state.feature, &cache),
            [Navigation::NewConversation(created)]
        );
        assert!(
            navigations_of(&mut state.feature, &cache).is_empty(),
            "the chat is opened once"
        );
    }

    // Given: a registration the core refused, and one that named no project
    // When: the answers arrive and the sidebar lists projects
    // Then: no chat opens
    #[test]
    fn a_refused_registration_opens_no_chat() {
        let mut feature = WorkspaceFeature::default();
        let mut cache = Cache::default();
        cache.projects.insert("p".into(), project("p", "evorch"));
        feature.register_project("repo", "/work/repo");
        let (tag, _) = only_command(feature.take_outbox());
        feature.on_reply(
            tag,
            command_reply(WorkspaceResult::Rejected(WorkspaceRejection::InvalidPath {
                reason: "the path is not absolute".into(),
            })),
        );
        feature.register_project("repo", "/work/repo");
        let (tag, _) = only_command(feature.take_outbox());
        feature.on_reply(tag, command_reply(applied(false)));
        assert!(navigations_of(&mut feature, &cache).is_empty());
    }

    // Given: a folder chooser that has not answered yet
    // When: the Select folder button is pressed again
    // Then: no second chooser opens until the first answers
    #[test]
    fn a_second_chooser_does_not_open_while_one_is_pending() {
        use egui_kittest::kittest::Queryable;
        type Done = Box<dyn FnOnce(Option<std::path::PathBuf>) + Send>;
        #[derive(Default)]
        struct Held(std::sync::Mutex<Vec<Done>>);
        impl folder_picker::FolderPicker for std::sync::Arc<Held> {
            fn pick(&self, done: Done) {
                self.0.lock().unwrap().push(done);
            }
        }
        let held = std::sync::Arc::new(Held::default());
        let mut harness = screen(false);
        harness.state_mut().feature.host.picker = std::sync::Arc::new(held.clone());
        harness.state_mut().feature.dialog = Some(Dialog::AddProject);
        harness.run();
        harness.get_by_label("Select folder").click();
        harness.run();
        harness.get_by_label("Select folder").click();
        harness.run();
        assert_eq!(held.0.lock().unwrap().len(), 1);
        let done = held.0.lock().unwrap().pop().unwrap();
        done(Some("/late".into()));
        harness.run();
        assert_eq!(
            harness.get_by_label("Project path").value().as_deref(),
            Some("/late")
        );
    }

    // Given: a modal the user opened
    // When: the sidebar is drawn on a pass that only collects its requests
    // Then: the modal is not drawn; on a visible pass it is
    #[test]
    fn modals_are_not_drawn_on_an_invisible_ui() {
        use egui_kittest::kittest::Queryable;
        let mut harness = screen(true);
        harness.state_mut().feature.dialog = Some(Dialog::AddProject);
        harness.run();
        assert!(harness.query_by_label("New project").is_none());
        harness.state_mut().invisible = false;
        harness.run();
        assert!(harness.query_by_label("New project").is_some());
    }

    #[test]
    fn listing_many_threads_does_not_read_their_details() {
        for invisible in [false, true] {
            let mut harness = screen(invisible);
            for n in 0..2000 {
                let id = format!("t{n:04}");
                harness
                    .state_mut()
                    .cache
                    .threads
                    .insert(id.clone(), summary(&id, ThreadState::Idle));
            }
            harness.run();
            assert!(detail_asks(harness.state_mut()).is_empty());
            harness.state_mut().selection = showing(Some("t1999"));
            harness.run();
            let asks = detail_asks(harness.state_mut());
            assert_eq!(
                asks.iter().map(|(_, id)| id.as_str()).collect::<Vec<_>>(),
                ["t1999"]
            );
        }
    }

    #[test]
    fn a_selection_has_a_slot_even_with_explicit_details_queued() {
        let mut harness = screen(true);
        for n in 0..DETAILS_IN_FLIGHT {
            harness.state_mut().feature.want_detail(&format!("t{n}"));
        }
        harness
            .state_mut()
            .cache
            .threads
            .insert("selected".into(), summary("selected", ThreadState::Idle));
        harness.state_mut().selection = showing(Some("selected"));
        harness.run();
        let asks = detail_asks(harness.state_mut());
        assert_eq!(asks.len(), DETAILS_IN_FLIGHT + 1);
        assert!(asks.iter().any(|(_, id)| id == "selected"));
    }

    #[test]
    #[ignore = "manual native startup measurement; no performance assertion"]
    fn measure_native_selector_startup() {
        use workbench_protocol::handshake::ProtocolVersion;
        let mut harness = screen(false);
        let protocol = ProtocolVersion::CURRENT.0;
        let count = 2000;
        for n in 0..count {
            let id = format!("t{n:04}");
            let mut item = serde_json::to_value(summary(&id, ThreadState::Idle)).unwrap();
            if protocol >= 56 {
                item["archived"] = (n % 2 == 1).into();
                item["tree"] = serde_json::json!({"family": id});
            }
            harness
                .state_mut()
                .cache
                .threads
                .insert(id, serde_json::from_value(item).unwrap());
        }
        let start = std::time::Instant::now();
        let mut details = 0;
        let mut passes = 0;
        loop {
            harness.run();
            passes += 1;
            let asks = detail_asks(harness.state_mut());
            if asks.is_empty() {
                break;
            }
            details += asks.len();
            for (tag, id) in asks {
                let mut reply = detail(&id, 1, &id);
                reply.archived = id[1..].parse::<usize>().unwrap() % 2 == 1;
                harness.state_mut().feature.reply(tag, detail_reply(reply));
            }
            assert!(
                passes <= count,
                "a fixture reply did not settle the workspace read"
            );
        }
        eprintln!(
            "native selector: PV={protocol}, threads={count}, details={details}, passes={passes}, settle_ms={:.2}",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }

    fn detail_asks(screen: &mut Screen) -> Vec<(u64, String)> {
        let asks = screen
            .frame
            .actions
            .iter()
            .filter_map(|action| match &action.request {
                super::super::FeatureRequest::Query(Query::Workspace(
                    WorkspaceQuery::GetThreadDetail(target),
                )) => Some((action.tag, target.thread.as_str().to_owned())),
                _ => None,
            })
            .collect();
        screen.frame.actions.clear();
        asks
    }

    fn not_found() -> FeatureReply {
        FeatureReply::Query(Err(FeatureError {
            code: Some(workbench_protocol::errors::ErrorCode::NotFound),
            ..FeatureError::new("unknown thread")
        }))
    }

    // Given: a thread the core answered NotFound for
    // When: the sidebar is drawn again and again, then the core reports a change
    // Then: it is not asked for again until the change
    #[test]
    fn a_thread_the_core_does_not_know_is_not_asked_for_every_pass() {
        let mut harness = screen(true);
        harness
            .state_mut()
            .cache
            .threads
            .insert("gone".into(), summary("gone", ThreadState::Idle));
        harness.state_mut().selection = showing(Some("gone"));
        harness.run();
        let asked = detail_asks(harness.state_mut());
        let [(tag, id)] = asked.as_slice() else {
            panic!("{asked:?}")
        };
        assert_eq!(id, "gone");
        harness.state_mut().feature.reply(*tag, not_found());

        for _ in 0..3 {
            harness.run();
            assert_eq!(detail_asks(harness.state_mut()), []);
        }

        harness
            .state_mut()
            .feature
            .event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
                revision: Revision(2),
            }));
        harness.run();
        assert_eq!(
            detail_asks(harness.state_mut())
                .into_iter()
                .map(|(_, id)| id)
                .collect::<Vec<_>>(),
            ["gone"]
        );
    }

    // Given: a project dialog open and a listed thread the core's sidebar does not hold
    // When: the background detail read of that thread is answered NotFound, and the person
    //       then asks to register a project
    // Then: nothing is shown for the background read, so it cannot be mistaken for the
    //       outcome of the registration, and the registration is still sent
    #[test]
    fn a_background_detail_not_found_is_not_shown_as_a_project_failure() {
        let mut harness = screen(true);
        harness
            .state_mut()
            .cache
            .threads
            .insert("gone".into(), summary("gone", ThreadState::Idle));
        harness.state_mut().selection = showing(Some("gone"));
        harness.state_mut().feature.dialog = Some(Dialog::AddProject);
        harness.run();
        let asked = detail_asks(harness.state_mut());
        let [(tag, id)] = asked.as_slice() else {
            panic!("{asked:?}")
        };
        assert_eq!(id, "gone");
        harness.state_mut().feature.reply(*tag, not_found());
        harness.run();

        let feature = &mut harness.state_mut().feature;
        assert_eq!(feature.notice(), None);
        feature.register_project("demo", "/work/demo");
        assert!(matches!(
            feature.take_outbox().as_slice(),
            [Outgoing::Command(
                _,
                Command::Workspace(WorkspaceCommand::RegisterProject(_))
            )]
        ));
    }

    // Given: the person asked to rename a thread, whose detail the core answers NotFound
    // When: the answer arrives
    // Then: the refusal is shown, since the request was theirs
    #[test]
    fn a_requested_thread_whose_detail_is_not_found_is_shown() {
        let mut feature = WorkspaceFeature::default();
        feature.ask("gone", Intent::Rename("x".into()));
        let reads = feature.take_outbox();
        let [Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetThreadDetail(_)))] =
            reads.as_slice()
        else {
            panic!("{reads:?}")
        };
        feature.reply(*tag, not_found());
        let press = feature.presses.view("gone", presses::Control::Rename);
        assert_eq!(press.lines, ["Not renamed: unknown thread"]);
        assert_eq!(press.progress, None);
        assert!(feature.intents.is_empty(), "it is not sent by a later read");
    }

    fn list_families(feature: &mut WorkspaceFeature, items: Vec<FamilyView>) {
        feature.stale = true;
        feature.refresh_if_stale();
        let tag = feature
            .take_outbox()
            .into_iter()
            .find_map(|outgoing| match outgoing {
                Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListFamilies(_))) => {
                    Some(tag)
                }
                _ => None,
            })
            .expect("the families are listed");
        feature.reply(tag, families(items));
    }

    fn detail_queries(outbox: &[Outgoing]) -> Vec<(u64, String)> {
        outbox
            .iter()
            .filter_map(|outgoing| match outgoing {
                Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetThreadDetail(target))) => {
                    Some((*tag, target.thread.as_str().to_owned()))
                }
                _ => None,
            })
            .collect()
    }

    // Given: a pinned thread whose detail was read
    // When: the core reports a change, the families are listed again, and the user asks
    //       to archive the thread before its detail is read again
    // Then: the old detail stays shown, the fresh one is read for the ask (the sidebar's
    //       own pass reads it in turn), nothing is decided on the old one, and the pinned
    //       family is not archived
    #[test]
    fn a_family_refresh_keeps_details_shown_and_never_archives_a_pinned_family() {
        let mut feature = WorkspaceFeature::default();
        feature.model.details.insert(
            "t1".into(),
            ThreadDetail {
                pinned: true,
                ..detail("t1", 1, "t1")
            },
        );
        list_families(&mut feature, vec![family("t1", 5, 7)]);
        assert!(feature.model.pinned("t1"), "the pin stays shown meanwhile");
        assert!(
            detail_queries(&feature.take_outbox()).is_empty(),
            "a refetch waits for the sidebar's round"
        );

        feature.ask("t1", Intent::Archive(true));
        let reads = detail_queries(&feature.take_outbox());
        let [(tag, id)] = reads.as_slice() else {
            panic!("{reads:?}")
        };
        assert_eq!(id, "t1");
        feature.reply(
            *tag,
            detail_reply(ThreadDetail {
                pinned: true,
                ..detail("t1", 2, "t1")
            }),
        );
        assert!(feature.take_outbox().is_empty(), "a pinned family stays");
        assert!(feature.intents.is_empty(), "the refused click is dropped");
    }

    // Given: a family whose fork runs
    // When: archiving its root is asked, then again once the run ended
    // Then: the first is ignored and the second is sent
    #[test]
    fn a_family_with_a_working_lane_is_not_archived_even_without_its_detail() {
        let mut feature = WorkspaceFeature::default();
        feature
            .model
            .families
            .insert("root".into(), family("root", 5, 7));
        feature
            .model
            .details
            .insert("root".into(), detail("root", 1, "root"));
        let selection = showing(None);
        let mut cache = cache_with(&[("root", RunPhase::Done), ("lane", RunPhase::Running)]);
        let lane = cache.threads.get_mut("lane").unwrap();
        lane.lane = true;
        lane.lead_thread = Some(thread("root"));
        lane.tree = Some(Box::new(workbench_protocol::views::ThreadTreeSummary {
            family: Some(thread("root")),
            ..Default::default()
        }));
        pass(&mut feature, &cache, &selection, true);
        feature.ask("root", Intent::Archive(true));
        assert!(!feature.model.details.contains_key("lane"));
        assert!(feature.take_outbox().is_empty());

        cache.runs.get_mut("lane-root").unwrap().phase = RunPhase::Done;
        pass(&mut feature, &cache, &selection, false);
        feature.ask("root", Intent::Archive(true));
        let (_, command) = only_command(feature.take_outbox());
        assert!(matches!(command, WorkspaceCommand::SetFamilyArchived(a) if a.archived));
    }

    #[test]
    fn detaching_a_running_lane_releases_the_former_lead_even_with_stale_detail() {
        let mut feature = WorkspaceFeature::default();
        feature
            .model
            .families
            .insert("root".into(), family("root", 5, 7));
        for id in ["root", "lane"] {
            feature
                .model
                .details
                .insert(id.into(), detail(id, 1, "root"));
        }
        let selection = showing(None);
        let mut cache = cache_with(&[("root", RunPhase::Done), ("lane", RunPhase::Running)]);
        let mut lane = cache.threads["lane"].clone();
        lane.lane = true;
        lane.lead_thread = Some(thread("root"));
        lane.tree = Some(Box::new(workbench_protocol::views::ThreadTreeSummary {
            family: Some(thread("root")),
            ..Default::default()
        }));
        cache.snapshot(workbench_protocol::events::SnapshotItem::Thread(
            lane.clone(),
        ));
        pass(&mut feature, &cache, &selection, true);
        feature.ask("root", Intent::Archive(true));
        assert!(feature.take_outbox().is_empty());

        lane.lead_thread = None;
        lane.tree.as_mut().unwrap().family = Some(thread("lane"));
        let cursor = workbench_protocol::events::EventCursor {
            core_epoch: workbench_protocol::wire::InstanceEpoch(1),
            sequence: workbench_protocol::wire::Sequence(0),
        };
        cache.at(cursor);
        assert!(cache.event(workbench_protocol::events::EventEnvelope {
            subscription_id: workbench_protocol::ids::SubscriptionId::new("sub").unwrap(),
            cursor: workbench_protocol::events::EventCursor {
                sequence: workbench_protocol::wire::Sequence(1),
                ..cursor
            },
            caused_by_request_id: None,
            event: UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread: lane }),
        }));
        pass(&mut feature, &cache, &selection, false);
        assert_eq!(feature.model.details["lane"].family, Some(thread("root")));
        feature.ask("root", Intent::Archive(true));
        let (_, command) = only_command(feature.take_outbox());
        assert!(matches!(command, WorkspaceCommand::SetFamilyArchived(a)
            if a.archived && a.thread == thread("root")));
    }

    // Given: a refresh whose project listing fails
    // When: the family listing completes
    // Then: nothing is listed again until the core reports a change, and the snapshot's
    //       projects stay shown
    #[test]
    fn a_failed_project_listing_waits_for_the_next_change() {
        let mut feature = WorkspaceFeature {
            stale: true,
            ..WorkspaceFeature::default()
        };
        feature.refresh_if_stale();
        let outbox = feature.take_outbox();
        let (projects, _) = projects_query(&outbox);
        let Some(Outgoing::Query(families_tag, _)) = outbox.first() else {
            panic!("{outbox:?}")
        };
        feature.reply(
            projects,
            FeatureReply::Query(Err(FeatureError::new("storage failed"))),
        );
        feature.reply(*families_tag, families_reply_empty());
        feature.refresh_if_stale();
        // Nothing is listed again, but the layout is read (M4: an edit waiting for it must not wait
        // for the list that did not come).
        let outbox = feature.take_outbox();
        let asked = query_kinds(&outbox);
        assert_eq!(
            asked.iter().map(|(_, kind)| *kind).collect::<Vec<_>>(),
            ["layout"],
            "no relist loop"
        );
        feature.reply(
            asked[0].0,
            FeatureReply::Query(Err(FeatureError::new("storage failed"))),
        );
        assert!(feature.settled() && feature.model.projects.is_none());

        feature.event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
            revision: Revision(2),
        }));
        feature.refresh_if_stale();
        projects_query(&feature.take_outbox());
    }

    #[test]
    fn an_applied_command_and_a_core_event_both_ask_for_a_fresh_read() {
        let mut feature = WorkspaceFeature::default();
        feature
            .model
            .details
            .insert("t1".into(), detail("t1", 1, "t1"));
        feature.ask("t1", Intent::Rename("x".into()));
        let (tag, _) = only_command(feature.take_outbox());
        feature.reply(
            tag,
            command_reply(WorkspaceResult::Applied(Applied {
                revision: Revision(2),
                changed: true,
                project: None,
            })),
        );
        assert!(feature.stale, "an applied command asks for a fresh read");
        feature.stale = false;
        feature.event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
            revision: Revision(3),
        }));
        assert!(feature.stale && !feature.settled());
    }

    #[test]
    fn a_reset_drops_what_came_from_the_core_but_not_what_a_tag_stands_for() {
        let mut feature = WorkspaceFeature::default();
        feature
            .model
            .details
            .insert("t1".into(), detail("t1", 1, "t1"));
        feature
            .model
            .families
            .insert("t1".into(), family("t1", 0, 0));
        feature.ask("t2", Intent::Rename("n".into()));
        let tag = match feature.take_outbox().remove(0) {
            Outgoing::Query(tag, _) => tag,
            other => panic!("{other:?}"),
        };
        feature.reset();
        assert!(feature.model.details.is_empty() && feature.model.families.is_empty());
        feature.reply(tag, detail_reply(detail("t2", 9, "t2")));
        let reads = feature.take_outbox();
        let [Outgoing::Query(fresh, Query::Workspace(WorkspaceQuery::GetThreadDetail(_)))] =
            reads.as_slice()
        else {
            panic!("{reads:?}")
        };
        assert!(feature.model.details.is_empty());
        feature.reply(*fresh, detail_reply(detail("t2", 10, "t2")));
        let (_, command) = only_command(feature.take_outbox());
        assert!(
            matches!(command, WorkspaceCommand::RenameThread(r) if r.expected_revision == Revision(10))
        );
    }

    #[test]
    fn reconnect_between_a_family_reply_and_the_next_frame_does_not_lose_reads() {
        let mut feature = WorkspaceFeature::default();
        feature
            .model
            .details
            .insert("t1".into(), detail("t1", 1, "t1"));
        feature.want_access("p1");
        let access_tag = match feature.take_outbox().remove(0) {
            Outgoing::Query(tag, _) => tag,
            other => panic!("{other:?}"),
        };
        feature.reply(
            access_tag,
            FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::ProjectAccess(
                Box::new(ProjectAccessView {
                    project: workbench_protocol::ids::ProjectId::new("p1").unwrap(),
                    name: "repo".into(),
                    root: "/repo".into(),
                    trust: TrustLevel::Approved,
                    allowed_directories: vec![],
                    revision: Revision(1),
                }),
            )))),
        );
        feature.stale = true;
        feature.refresh_if_stale();
        let tag = match feature.take_outbox().remove(0) {
            Outgoing::Query(tag, _) => tag,
            other => panic!("{other:?}"),
        };
        // The family reply queues detail/access reads for the next frame.
        feature.reply(tag, families(vec![family("t1", 0, 0)]));
        feature.reset(); // A reconnect snapshot arrives before that frame.
        feature.want_detail("t1");
        feature.want_access("p1");
        let reads = feature.take_outbox();
        assert_eq!(
            reads.len(),
            2,
            "every pending read must still be sent: {reads:?}"
        );
        assert!(reads.iter().any(|r| matches!(
            r,
            Outgoing::Query(_, Query::Workspace(WorkspaceQuery::GetThreadDetail(_)))
        )));
        assert!(reads.iter().any(|r| matches!(
            r,
            Outgoing::Query(_, Query::Workspace(WorkspaceQuery::GetProjectAccess(_)))
        )));
    }

    #[test]
    fn a_reset_keeps_an_unsent_command_once_without_replaying_a_sent_one() {
        let mut feature = WorkspaceFeature::default();
        feature
            .model
            .details
            .insert("t1".into(), detail("t1", 1, "t1"));
        feature.ask("t1", Intent::Rename("new title".into()));
        feature.reset();
        feature.reset();
        let (_, command) = only_command(feature.take_outbox());
        assert!(matches!(command, WorkspaceCommand::RenameThread(r) if r.title == "new title"));
        feature.reset();
        assert!(feature.take_outbox().is_empty());
    }

    #[test]
    fn renaming_the_thread_does_not_block_its_composer() {
        let mut feature = WorkspaceFeature::default();
        feature.ask("t1", Intent::Rename("new title".into()));
        assert!(!feature.model_choice_pending("t1"));

        let reads = feature.take_outbox();
        let [Outgoing::Query(read_tag, Query::Workspace(WorkspaceQuery::GetThreadDetail(_)))] =
            reads.as_slice()
        else {
            panic!("{reads:?}");
        };
        feature.on_reply(*read_tag, detail_reply(detail("t1", 1, "t1")));
        let (tag, command) = only_command(feature.take_outbox());
        assert!(matches!(command, WorkspaceCommand::RenameThread(_)));
        assert!(!feature.model_choice_pending("t1"));

        feature.on_reply(
            tag,
            FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
        );
        assert_eq!(
            feature.presses.view("t1", presses::Control::Rename).lines,
            ["Rename unconfirmed… Reading the latest state."]
        );
        assert!(!feature.model_choice_pending("t1"));
        assert!(matches!(
            feature.take_outbox().as_slice(),
            [Outgoing::Query(
                _,
                Query::Workspace(WorkspaceQuery::GetThreadDetail(_))
            )]
        ));
    }

    // Given: a rename whose reply was lost, and the connection replaced
    // When: the core then says the command was refused
    // Then: the thread is read again, the refusal is told and nothing is sent twice
    #[test]
    fn a_lost_press_is_reread_after_a_reset_and_takes_the_resolved_reply() {
        let mut feature = WorkspaceFeature::default();
        feature
            .model
            .details
            .insert("t1".into(), detail("t1", 1, "t1"));
        feature.ask("t1", Intent::Rename("x".into()));
        let (tag, _) = only_command(feature.take_outbox());
        feature.reply(
            tag,
            FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
        );
        let [Outgoing::Query(read, _)] = feature.take_outbox()[..] else {
            panic!("the thread is read");
        };
        feature.reply(
            read,
            FeatureReply::Query(Err(FeatureError::new("disconnected"))),
        );

        feature.reset();
        assert!(matches!(
            feature.take_outbox().as_slice(),
            [Outgoing::Query(
                _,
                Query::Workspace(WorkspaceQuery::GetThreadDetail(_))
            )]
        ));
        feature.reply(tag, FeatureReply::Command(Err(FeatureError::new("busy"))));

        let press = feature.presses.view("t1", presses::Control::Rename);
        assert_eq!(press.lines, ["Not renamed: busy"]);
        assert_eq!(press.progress, None);
        assert!(
            !feature
                .take_outbox()
                .iter()
                .any(|outgoing| matches!(outgoing, Outgoing::Command(..)))
        );
    }

    // Given: a pin waiting for its thread's detail
    // When: the thread is renamed before the detail arrives
    // Then: the pin is told as not sent, and only the rename leaves
    #[test]
    fn a_change_replaced_before_it_was_sent_is_told() {
        let mut feature = WorkspaceFeature::default();
        feature.ask("t1", Intent::Pin(true));
        feature.ask("t1", Intent::Rename("x".into()));

        let pin = feature.presses.view("t1", presses::Control::Pin);
        assert_eq!(pin.progress, None);
        assert_eq!(pin.lines, ["Not pinned: the request was not sent"]);
        let rename = feature.presses.view("t1", presses::Control::Rename);
        assert_eq!(rename.progress, Some("Renaming…"));

        let [Outgoing::Query(tag, _)] = feature.take_outbox()[..] else {
            panic!("one detail read");
        };
        feature.reply(tag, detail_reply(detail("t1", 1, "t1")));
        let (_, command) = only_command(feature.take_outbox());
        assert!(matches!(command, WorkspaceCommand::RenameThread(_)));
    }

    #[test]
    fn model_choice_saves_with_revision_and_waits_for_a_fresh_authoritative_detail() {
        use workbench_protocol::commands::{ModelChoice, ModelPreference};
        let choice = ModelChoice::Explicit(ModelPreference {
            profile: "work".into(),
            model: None,
            reasoning_effort: Some("custom".into()),
            daybreak: Default::default(),
            speed: Default::default(),
        });
        for outcome in ["applied", "conflict", "unknown"] {
            let mut feature = WorkspaceFeature::default();
            feature.ask("t1", Intent::ModelChoice(choice.clone()));
            assert!(feature.model_choice_pending("t1"));
            assert!(!feature.model_choice_pending("t2"));
            let reads = feature.take_outbox();
            let [Outgoing::Query(read_tag, Query::Workspace(WorkspaceQuery::GetThreadDetail(_)))] =
                reads.as_slice()
            else {
                panic!("{reads:?}")
            };
            feature.on_reply(*read_tag, detail_reply(detail("t1", 1, "t1")));
            assert!(feature.model_choice_pending("t1"));
            let (tag, command) = only_command(feature.take_outbox());
            let WorkspaceCommand::SetThreadModelChoice(command) = command else {
                panic!()
            };
            assert_eq!(command.choice, choice);
            assert_eq!(command.expected_revision, Revision(1));
            let reply = match outcome {
                "applied" => command_reply(WorkspaceResult::Applied(
                    workbench_protocol::namespaces::workspace::Applied {
                        revision: Revision(2),
                        changed: true,
                        project: None,
                    },
                )),
                "conflict" => {
                    command_reply(WorkspaceResult::Rejected(WorkspaceRejection::Conflict {
                        expected: Revision(1),
                        actual: Revision(2),
                    }))
                }
                _ => FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
            };
            feature.on_reply(tag, reply);
            assert!(feature.model_choice_pending("t1"));
            let reads = feature.take_outbox();
            let [Outgoing::Query(read_tag, Query::Workspace(WorkspaceQuery::GetThreadDetail(_)))] =
                reads.as_slice()
            else {
                panic!("{reads:?}")
            };
            let mut current = detail("t1", 2, "t1");
            current.model_choice = choice.clone();
            feature.on_reply(*read_tag, detail_reply(current));
            assert!(!feature.model_choice_pending("t1"));
            assert_eq!(feature.model.details["t1"].model_choice, choice);
            assert!(feature.take_outbox().is_empty());
        }
    }

    // Given: a cached model catalog in the workspace feature of `Features`
    // When: a settings snapshot change or a finished model reload arrives (the
    //       latter with the user settings revision unchanged)
    // Then: the catalog is dropped and an answer requested before is ignored;
    //       a finished save does not drop it
    #[test]
    fn settings_events_invalidate_the_model_catalog_through_features() {
        use crate::core_client::features::Features;
        use workbench_protocol::ids::{OperationId, ProjectId};
        use workbench_protocol::namespaces::settings::{
            ProjectModelChoices, RoleModelChoice, SettingsEvent, SettingsOperationKind,
            SettingsOperationView, SettingsReply, SettingsRevision,
        };
        use workbench_protocol::operation::{OperationState, OperationView};
        let operation = |kind, state| {
            UiEvent::Settings(SettingsEvent::SettingsOperationCompleted {
                operation: SettingsOperationView {
                    route_append: None,
                    operation: OperationView {
                        operation_id: OperationId::new("op-1").unwrap(),
                        state,
                        revision: Revision(1),
                        result: None,
                    },
                    kind,
                    revision: None,
                    message: None,
                },
            })
        };
        let role = RoleModelChoice {
            model: "m".into(),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        };
        let project = ProjectId::new("p").unwrap();
        let catalog = ProjectModelChoices {
            project: project.clone(),
            profiles: Vec::new(),
            worker: role.clone(),
            orchestrator: role,
        };
        let revision = SettingsRevision::new("a".repeat(64)).unwrap();
        let events = [
            UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
                revision: revision.clone(),
                applied_revision: Some(revision),
            }),
            operation(SettingsOperationKind::ReloadModels, OperationState::Ready),
        ];
        for event in &events {
            let mut features = Features::default();
            let workspace = features.workspace_mut().unwrap();
            workspace.model_catalogs.insert("p".into(), catalog.clone());
            workspace.model_catalogs.remove("p");
            workspace.want_model_catalog(&project);
            let stale_tag = match workspace.take_outbox().as_slice() {
                [Outgoing::Query(tag, _)] => *tag,
                other => panic!("{other:?}"),
            };
            workspace.model_catalogs.insert("p".into(), catalog.clone());
            features.event(event);
            let workspace = features.workspace_mut().unwrap();
            assert!(workspace.model_catalog("p").is_none(), "{event:?}");
            workspace.on_reply(
                stale_tag,
                FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ModelChoices(
                    catalog.clone(),
                )))),
            );
            assert!(workspace.model_catalog("p").is_none(), "{event:?}");
        }
        let mut features = Features::default();
        let workspace = features.workspace_mut().unwrap();
        workspace.model_catalogs.insert("p".into(), catalog);
        features.event(&operation(
            SettingsOperationKind::SaveDocument,
            OperationState::Ready,
        ));
        assert!(features.workspace().unwrap().model_catalog("p").is_some());
    }

    #[test]
    fn old_detail_and_catalog_results_cannot_overwrite_reconnected_state() {
        use workbench_protocol::ids::ProjectId;
        use workbench_protocol::namespaces::settings::{
            ProjectModelChoices, RoleModelChoice, SettingsReply,
        };
        let mut feature = WorkspaceFeature::default();
        feature.want_detail("t1");
        let old_detail = match feature.take_outbox().as_slice() {
            [Outgoing::Query(tag, _)] => *tag,
            other => panic!("{other:?}"),
        };
        let project = ProjectId::new("p").unwrap();
        feature.want_model_catalog(&project);
        let old_catalog = match feature.take_outbox().as_slice() {
            [Outgoing::Query(tag, _)] => *tag,
            other => panic!("{other:?}"),
        };
        feature.reset();
        feature
            .model
            .details
            .insert("t1".into(), detail("t1", 5, "t1"));
        feature.on_reply(old_detail, detail_reply(detail("t1", 1, "t1")));
        assert_eq!(feature.model.details["t1"].revision, Revision(5));
        let role = RoleModelChoice {
            model: "old".into(),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        };
        feature.on_reply(
            old_catalog,
            FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::ModelChoices(
                ProjectModelChoices {
                    project,
                    profiles: Vec::new(),
                    worker: role.clone(),
                    orchestrator: role,
                },
            )))),
        );
        assert!(feature.model_catalog("p").is_none());
    }

    fn review(
        mode: workbench_protocol::namespaces::settings::SandboxEscalationMode,
        origin: workbench_protocol::namespaces::workspace::ThreadReviewOrigin,
    ) -> ThreadSandboxReview {
        ThreadSandboxReview {
            value: workbench_protocol::namespaces::settings::SandboxEscalationFeature {
                mode,
                escalate_to_user_on_deny: false,
            },
            origin,
        }
    }

    fn read_detail(feature: &mut WorkspaceFeature, detail: ThreadDetail) {
        feature.refetch_details.insert(detail.thread.to_string());
        feature.model.details.remove(detail.thread.as_str());
        feature.want_detail(detail.thread.as_str());
        let tag = query_kinds(&feature.take_outbox())[0].0;
        feature.on_reply(tag, detail_reply(detail));
    }

    // Given: a choice decided on a thread that had no setting of its own
    // When: the detail moved to a newer revision for another reason (a title), or the setting
    //       the choice was decided on is no longer the one held
    // Then: the first is sent on the newest revision; the second is not sent at all, the
    //       person is told to choose again, and the detail is read again
    #[test]
    fn a_sandbox_review_choice_is_sent_only_while_the_setting_it_was_decided_on_still_holds() {
        use workbench_protocol::namespaces::settings::SandboxEscalationFeature;
        use workbench_protocol::namespaces::settings::SandboxEscalationMode::{Off, Yolo};
        use workbench_protocol::namespaces::workspace::ThreadReviewOrigin::{Explicit, Inherited};
        let chosen = Some(SandboxEscalationFeature {
            mode: Yolo,
            escalate_to_user_on_deny: false,
        });
        let mut feature = WorkspaceFeature::default();
        read_detail(&mut feature, detail("t1", 1, "t1"));
        read_detail(&mut feature, detail("t1", 5, "t1"));
        feature.ask(
            "t1",
            Intent::SandboxReview {
                value: chosen,
                seen: None,
            },
        );
        let (_, command) = only_command(feature.take_outbox());
        let WorkspaceCommand::SetThreadSandboxReview(set) = command else {
            panic!("a review choice was expected");
        };
        assert_eq!((set.expected_revision, set.value), (Revision(5), chosen));

        let mut other = detail("t1", 6, "t1");
        other.sandbox_review = Some(review(Off, Explicit));
        read_detail(&mut feature, other);
        feature.ask(
            "t1",
            Intent::SandboxReview {
                value: chosen,
                seen: None,
            },
        );
        assert!(
            feature
                .notice()
                .is_some_and(|text| text.contains("changed elsewhere"))
        );
        let outbox = feature.take_outbox();
        let [Outgoing::Query(fresh, Query::Workspace(WorkspaceQuery::GetThreadDetail(_)))] =
            outbox.as_slice()
        else {
            panic!("only a fresh read follows: {outbox:?}");
        };
        let fresh = *fresh;

        let mut carried = detail("t1", 7, "t1");
        carried.sandbox_review = Some(review(Yolo, Inherited));
        feature.on_reply(fresh, detail_reply(carried.clone()));
        feature.ask(
            "t1",
            Intent::SandboxReview {
                value: None,
                seen: carried.sandbox_review,
            },
        );
        let (_, command) = only_command(feature.take_outbox());
        let WorkspaceCommand::SetThreadSandboxReview(set) = command else {
            panic!("a reset was expected");
        };
        assert_eq!((set.expected_revision, set.value), (Revision(7), None));
    }

    // Given: the default of the next new thread asked for while the sidebar is being saved
    // When: the core answers Busy, again, and then with the default
    // Then: the read is asked again by itself and the default is known, not given up on
    #[test]
    fn a_busy_read_of_the_next_thread_default_is_asked_again() {
        use workbench_protocol::namespaces::workspace::NewThreadDefaults;
        let mut feature = WorkspaceFeature::default();
        feature.ask_new_defaults("p");
        for _ in 0..2 {
            let outbox = feature.take_outbox();
            let [Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetNewThreadDefaults(_)))] =
                outbox.as_slice()
            else {
                panic!("one read was expected: {outbox:?}");
            };
            feature.on_reply(*tag, FeatureReply::Query(Err(busy())));
            assert_eq!(feature.new_thread_default("p"), None);
        }
        let outbox = feature.take_outbox();
        let [Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetNewThreadDefaults(_)))] =
            outbox.as_slice()
        else {
            panic!("a third read was expected: {outbox:?}");
        };
        feature.on_reply(
            *tag,
            FeatureReply::Query(Ok(QueryReply::Workspace(
                WorkspaceReply::NewThreadDefaults(NewThreadDefaults {
                    project: workbench_protocol::ids::ProjectId::new("p").unwrap(),
                    sandbox_review: None,
                }),
            ))),
        );
        assert_eq!(feature.new_thread_default("p"), Some(None));
    }

    // Given: the default of the next new thread read for a project
    // When: the core says something changed
    // Then: the old value stays shown while it is read again, and a failed read is not
    //       repeated until the core says something changes again
    #[test]
    fn the_next_thread_default_is_read_once_and_again_after_a_change() {
        use workbench_protocol::namespaces::workspace::NewThreadDefaults;
        let mut feature = WorkspaceFeature::default();
        assert_eq!(feature.new_thread_default("p"), None);
        feature.ask_new_defaults("p");
        feature.ask_new_defaults("p");
        let outbox = feature.take_outbox();
        let [Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetNewThreadDefaults(_)))] =
            outbox.as_slice()
        else {
            panic!("one read was expected: {outbox:?}");
        };
        feature.on_reply(
            *tag,
            FeatureReply::Query(Ok(QueryReply::Workspace(
                WorkspaceReply::NewThreadDefaults(NewThreadDefaults {
                    project: workbench_protocol::ids::ProjectId::new("p").unwrap(),
                    sandbox_review: None,
                }),
            ))),
        );
        assert_eq!(feature.new_thread_default("p"), Some(None));
        feature.event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
            revision: Revision(2),
        }));
        assert_eq!(feature.new_thread_default("p"), Some(None));
        let outbox = feature.take_outbox();
        assert!(
            outbox.iter().any(|out| matches!(
                out,
                Outgoing::Query(_, Query::Workspace(WorkspaceQuery::GetNewThreadDefaults(_)))
            )),
            "{outbox:?}"
        );
    }

    /// The reads the sidebar makes by itself for what it shows, as one drawn frame asks them.
    fn display_reads(feature: &mut WorkspaceFeature, cache: &Cache) -> Vec<Outgoing> {
        let selection = showing(None);
        let mut frame = super::super::FeatureFrame::default();
        let mut data = super::super::DataInbox::default();
        let ctx = FeatureContext {
            feature: FeatureId::Workspace,
            view: super::super::FeatureView {
                reads_held: false,
                connected: true,
                capabilities: &[],
                cache,
                selection: &selection,
            },
            frame: &mut frame,
            data: &mut data,
        };
        feature.read_for_display(&ctx);
        feature.take_outbox()
    }

    fn lane_detail_tags(reads: &[Outgoing]) -> Vec<u64> {
        reads
            .iter()
            .filter_map(|read| match read {
                Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetThreadDetail(target)))
                    if target.thread.as_str() == "lane" =>
                {
                    Some(*tag)
                }
                _ => None,
            })
            .collect()
    }

    fn lists_families(reads: &[Outgoing]) -> bool {
        reads.iter().any(|read| {
            matches!(
                read,
                Outgoing::Query(_, Query::Workspace(WorkspaceQuery::ListFamilies(_)))
            )
        })
    }

    /// A lane its lead manages (detail read: the lead's family), then the host's summary of it
    /// after a detach: no lead, a new revision. The host never sets a lane thread's parent.
    fn managed_lane_then_detached() -> (WorkspaceFeature, Cache) {
        let mut feature = WorkspaceFeature::default();
        let mut cache = cache_with(&[("lead", RunPhase::Running), ("lane", RunPhase::Failed)]);
        let lane = cache.threads.get_mut("lane").unwrap();
        lane.lane = true;
        lane.lead_thread = Some(thread("lead"));
        feature
            .model
            .details
            .insert("lane".into(), detail("lane", 1, "lead"));
        assert!(
            lane_detail_tags(&display_reads(&mut feature, &cache)).is_empty(),
            "a managed lane's detail is current"
        );
        let lane = cache.threads.get_mut("lane").unwrap();
        lane.lead_thread = None;
        lane.revision = Revision(2);
        (feature, cache)
    }

    // Given: a lane whose detail was read while its lead managed it, so it names the lead's
    //        family, which works
    // When: the lead detaches the lane (its summary has no lead any more)
    // Then: the detail and the family list are read again, so the row is no longer held by the
    //       lead's runs and can be archived; the fresh detail (the lane's own family) ends it
    #[test]
    fn a_lane_detached_after_its_detail_was_read_is_read_again() {
        let (mut feature, cache) = managed_lane_then_detached();
        let reads = display_reads(&mut feature, &cache);
        let [tag] = lane_detail_tags(&reads)[..] else {
            panic!("the stale detail is read again once: {reads:?}");
        };
        assert!(lists_families(&reads), "the family list is read again");
        feature.on_reply(tag, detail_reply(detail("lane", 2, "lane")));
        let reads = display_reads(&mut feature, &cache);
        assert!(lane_detail_tags(&reads).is_empty(), "{reads:?}");
    }

    // Given: a detached lane whose fresh detail still names another family
    // When: the sidebar is drawn again with the same summary
    // Then: it is not read again and again; a newer summary of the lane reads it once more
    #[test]
    fn a_detached_lane_whose_family_stays_elsewhere_is_read_once_per_summary() {
        let (mut feature, mut cache) = managed_lane_then_detached();
        let [tag] = lane_detail_tags(&display_reads(&mut feature, &cache))[..] else {
            panic!("the stale detail is read again");
        };
        feature.on_reply(tag, detail_reply(detail("lane", 2, "lead")));
        assert!(lane_detail_tags(&display_reads(&mut feature, &cache)).is_empty());
        cache.threads.get_mut("lane").unwrap().revision = Revision(3);
        assert_eq!(
            lane_detail_tags(&display_reads(&mut feature, &cache)).len(),
            1
        );
    }

    #[test]
    fn a_detached_lane_waits_for_a_free_detail_slot() {
        let (mut feature, cache) = managed_lane_then_detached();
        for n in 0..DETAILS_IN_FLIGHT {
            feature.want_detail(&format!("t{n}"));
        }
        let tag = query_kinds(&feature.take_outbox())[0].0;
        assert!(lane_detail_tags(&display_reads(&mut feature, &cache)).is_empty());
        feature.on_reply(tag, detail_reply(detail("t0", 1, "t0")));
        assert_eq!(
            lane_detail_tags(&display_reads(&mut feature, &cache)).len(),
            1
        );
    }
}

#[cfg(test)]
mod skills_tests {
    use super::*;
    use workbench_protocol::ids::ProjectId;
    use workbench_protocol::namespaces::workspace::SkillSummary;

    fn project(id: &str) -> ProjectId {
        ProjectId::new(id).unwrap()
    }

    fn skills(names: &[&str]) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Skills(
            names
                .iter()
                .map(|name| SkillSummary {
                    name: (*name).into(),
                    description: String::new(),
                })
                .collect(),
        ))))
    }

    fn asked(feature: &mut WorkspaceFeature) -> Vec<(u64, String)> {
        feature
            .take_outbox()
            .into_iter()
            .filter_map(|outgoing| match outgoing {
                Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListSkills(target))) => {
                    Some((tag, target.project.to_string()))
                }
                _ => None,
            })
            .collect()
    }

    fn names(feature: &WorkspaceFeature, project: &str) -> Option<Vec<String>> {
        match feature.skills(project)? {
            ProjectSkills::Ready(list) => Some(list.iter().map(|s| s.name.clone()).collect()),
            ProjectSkills::Failed => None,
        }
    }

    // Given: two projects, each with its own list
    // Then: each list is kept per project, and a project asked for twice is asked once
    #[test]
    fn skills_are_kept_per_project_and_asked_once_while_on_their_way() {
        let mut feature = WorkspaceFeature::default();
        feature.want_skills(&project("a"));
        feature.want_skills(&project("a"));
        feature.want_skills(&project("b"));
        let asked = asked(&mut feature);
        assert_eq!(
            asked.iter().map(|(_, p)| p.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert!(feature.skills_fetching("a"));
        feature.on_reply(asked[0].0, skills(&["x"]));
        feature.on_reply(asked[1].0, skills(&["y", "z"]));
        assert_eq!(names(&feature, "a"), Some(vec!["x".into()]));
        assert_eq!(names(&feature, "b"), Some(vec!["y".into(), "z".into()]));
        assert!(!feature.skills_fetching("a"));
        // A known list is not asked for again by the selection, only by a refresh.
        feature.want_skills(&project("a"));
        assert!(asked_none(&mut feature));
    }

    fn asked_none(feature: &mut WorkspaceFeature) -> bool {
        asked(feature).is_empty()
    }

    // Given: a held list
    // When: it is refreshed
    // Then: the held list stays in use until the answer replaces it, and a second
    //       refresh while one is on its way asks nothing
    #[test]
    fn a_refresh_keeps_the_held_list_until_it_is_answered() {
        let mut feature = WorkspaceFeature::default();
        feature.want_skills(&project("a"));
        let first = asked(&mut feature)[0].0;
        feature.on_reply(first, skills(&["old"]));
        feature.refresh_skills(&project("a"));
        feature.refresh_skills(&project("a"));
        let refresh = asked(&mut feature);
        assert_eq!(refresh.len(), 1);
        assert_eq!(names(&feature, "a"), Some(vec!["old".into()]));
        assert!(feature.skills_fetching("a"));
        feature.on_reply(refresh[0].0, skills(&["new"]));
        assert_eq!(names(&feature, "a"), Some(vec!["new".into()]));
    }

    // Given: an error and a reply of another kind
    // Then: the project is marked failed without a sidebar notice, replacing the list held
    #[test]
    fn a_failed_answer_marks_the_project_failed_quietly() {
        let mut feature = WorkspaceFeature::default();
        feature.want_skills(&project("a"));
        let first = asked(&mut feature)[0].0;
        feature.on_reply(first, skills(&["old"]));
        feature.refresh_skills(&project("a"));
        let refresh = asked(&mut feature)[0].0;
        feature.on_reply(
            refresh,
            FeatureReply::Query(Err(FeatureError::new("unsupported"))),
        );
        assert_eq!(feature.skills("a"), Some(&ProjectSkills::Failed));
        assert_eq!(feature.notice(), None);
    }

    // Given: a list and a request on its way
    // When: the connection is replaced
    // Then: the list is gone and the late answer of the old connection is dropped
    #[test]
    fn a_new_connection_forgets_the_lists_and_drops_late_answers() {
        let mut feature = WorkspaceFeature::default();
        feature.want_skills(&project("a"));
        let first = asked(&mut feature)[0].0;
        feature.on_reply(first, skills(&["old"]));
        feature.refresh_skills(&project("a"));
        let late = asked(&mut feature)[0].0;
        feature.reset();
        assert_eq!(feature.skills("a"), None);
        assert!(!feature.skills_fetching("a"));
        feature.on_reply(late, skills(&["stale"]));
        assert_eq!(feature.skills("a"), None);
        // The new connection asks again, and its answer is kept.
        feature.want_skills(&project("a"));
        let fresh = asked(&mut feature)[0].0;
        feature.on_reply(fresh, skills(&["fresh"]));
        assert_eq!(names(&feature, "a"), Some(vec!["fresh".into()]));
    }
}
