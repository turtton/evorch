//! The Routing and Agent Roles sections of Model Settings: drafts seeded from the core's view of
//! one role profile, saved one route or one role at a time with a typed command that quotes the
//! revision the draft was made from.
//!
//! The screen reads no file and parses no TOML. A save sends only the selected route (a rename
//! included: the core moves the bindings that name it) or the selected role: the edits of the
//! others stay drafts, neither saved nor discarded. A view of another revision (this client's own
//! save, or another writer's) is taken in by `adopt`: a route or role without edits follows the
//! view, and one with edits is kept as drafted unless the view changed that very route or role
//! under it, which is flagged and is not saved over the newer one.
//!
//! A view is asked for when nothing is seeded yet, when a snapshot of another revision arrives,
//! and after a save or a profile change. Edits and saves are held while the view that follows a
//! save or a profile change is awaited, so no command quotes a revision this client has just
//! replaced, and a view that arrives after a newer need arose is dropped, never adopted.
use super::roles::{RolesAction, RolesUi, roles_body};
use super::routing::{RouteAction, RoutingUi, routing_body};
use crate::model::bindings::Bindings;
use crate::model::role_profiles::{DEFAULT_ROLE_PROFILE, RoleProfileAction, RoleProfilePicker};
use crate::model::role_settings::{ROLES, RoleInfo, RoleSettingsModel};
use crate::model::routing_settings::RoutingSettingsModel;
use crate::panes::role_profiles::role_profile_header;
use crate::panes::settings::{SettingsTab, unavailable_tab};
use std::collections::BTreeMap;
use workbench_protocol::{
    errors::ErrorCode,
    ids::OperationId,
    namespaces::settings::{
        BindingSettingsView, BindingValue, CategoryBinding, CreateRoleProfile, DeleteRoleProfile,
        DeleteRoute, RouteCandidate, SaveRoleBinding, SaveRoute, SettingsCommand, SettingsProblem,
        SettingsRevision, SettingsSnapshot,
    },
};

pub(super) const STALE_DRAFT: &str =
    "The settings were changed elsewhere. This draft is checked against them when they arrive.";
pub(super) const PROFILE_GONE: &str = "This role profile was removed elsewhere, so these edits cannot be saved. Discard them to continue.";
const SYNCING: &str = "Waiting for the saved settings";

pub(super) struct Seeded<M> {
    pub model: M,
    pub bindings: Bindings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ModalJob {
    /// A route saved under `name`, which it had as `key` in the draft. `moved_refs`: it was a
    /// saved route renamed, so the file's bindings that named it were renamed with it.
    Route {
        key: String,
        name: String,
        moved_refs: bool,
    },
    RouteDeleted(String),
    /// The role at this address in the settings file.
    Role(&'static str),
    Created(String),
    Deleted(String),
}

impl ModalJob {
    pub(super) fn notice(&self) -> String {
        match self {
            Self::Route { name, .. } => {
                format!("Route '{name}' saved. Reload models to apply it.")
            }
            Self::RouteDeleted(name) => {
                format!("Route '{name}' deleted. Reload models to apply it.")
            }
            Self::Role(address) => {
                let label = ROLES
                    .iter()
                    .find(|role| role.address == *address)
                    .map_or(*address, |role| role.label);
                format!("{label} saved. Reload models to apply it.")
            }
            Self::Created(name) => {
                format!("Role profile '{name}' created. Reload models to apply it.")
            }
            Self::Deleted(name) => {
                format!("Role profile '{name}' deleted. Reload models to apply it.")
            }
        }
    }
}

/// What a save asks of the core, before it has an operation id.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum ModalCommand {
    SaveRoute {
        profile: String,
        original_name: Option<String>,
        name: String,
        candidates: Vec<RouteCandidate>,
    },
    DeleteRoute {
        profile: String,
        name: String,
    },
    SaveRole {
        profile: String,
        role: String,
        binding: BindingValue,
        categories: Vec<CategoryBinding>,
    },
    CreateProfile {
        source: String,
        name: String,
    },
    DeleteProfile {
        name: String,
    },
}

#[derive(Clone)]
pub(super) struct ModalSave {
    pub job: ModalJob,
    pub command: ModalCommand,
    pub expected_revision: SettingsRevision,
}

impl ModalSave {
    pub(super) fn command(&self, operation_id: OperationId) -> SettingsCommand {
        let expected_revision = self.expected_revision.clone();
        match self.command.clone() {
            ModalCommand::SaveRoute {
                profile,
                original_name,
                name,
                candidates,
            } => SettingsCommand::SaveRoute(SaveRoute {
                operation_id,
                expected_revision,
                profile,
                original_name,
                name,
                candidates,
            }),
            ModalCommand::DeleteRoute { profile, name } => {
                SettingsCommand::DeleteRoute(DeleteRoute {
                    operation_id,
                    expected_revision,
                    profile,
                    name,
                })
            }
            ModalCommand::SaveRole {
                profile,
                role,
                binding,
                categories,
            } => SettingsCommand::SaveRoleBinding(Box::new(SaveRoleBinding {
                operation_id,
                expected_revision,
                profile,
                role,
                binding,
                categories,
            })),
            ModalCommand::CreateProfile { source, name } => {
                SettingsCommand::CreateRoleProfile(CreateRoleProfile {
                    operation_id,
                    expected_revision,
                    source,
                    name,
                })
            }
            ModalCommand::DeleteProfile { name } => {
                SettingsCommand::DeleteRoleProfile(DeleteRoleProfile {
                    operation_id,
                    expected_revision,
                    name,
                })
            }
        }
    }
}

/// What the footer of Model Settings shows for the Routing and Agent Roles sections.
pub(super) struct FooterState {
    pub save_label: &'static str,
    /// What the selected route or role has unsaved, and what the others have.
    pub summary: Option<String>,
    pub can_save: bool,
    pub can_discard: bool,
    /// Why Save is off while something is unsaved.
    pub why_not: Option<&'static str>,
}

/// Why nothing could be seeded, kept until a snapshot of another revision arrives.
struct Unavailable {
    at: Option<SettingsRevision>,
    reason: String,
}

/// The role a route was created for, to return to once the route is saved.
struct Origin {
    role: &'static str,
    route: String,
}

/// A read of one profile's view, asked of the core by the feature. `profile`: `None` is the
/// default profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ViewRequest {
    pub profile: Option<String>,
}

/// Why a view was not read.
#[derive(Debug, Clone)]
pub(super) struct ViewError {
    pub code: Option<ErrorCode>,
    pub message: String,
}

pub(super) struct Modal {
    pub tab: SettingsTab,
    pub routing: Option<Seeded<RoutingSettingsModel>>,
    pub roles: Option<Seeded<RoleSettingsModel>>,
    /// Set while a save of a role waits for the newer snapshot it was refused against.
    roles_stale: Option<String>,
    routing_ui: RoutingUi,
    roles_ui: RolesUi,
    origin: Option<Origin>,
    unavailable: Option<Unavailable>,
    /// The revision of the last snapshot seen.
    known: Option<SettingsRevision>,
    /// A view that is needed and not yet asked for.
    wanted: Option<Option<String>>,
    /// A view was asked for and has not answered.
    in_flight: bool,
    /// The profile the screens are to be reseeded with once its view arrives.
    reseed_to: Option<Option<String>>,
    /// The save that worked, until the view that follows it is in.
    awaiting: Option<Awaiting>,
}

/// A save the core accepted: what it was, and the revision of the file it wrote, which the view
/// that follows is checked against before the saved item stops being a draft.
struct Awaiting {
    job: ModalJob,
    wrote: Option<SettingsRevision>,
}

fn query_profile(name: &str) -> Option<String> {
    (name != DEFAULT_ROLE_PROFILE).then(|| name.to_owned())
}

fn role_named(address: &str) -> Option<&'static RoleInfo> {
    ROLES.iter().find(|role| role.address == address)
}

impl Modal {
    pub(super) fn new(tab: SettingsTab) -> Self {
        Self {
            tab,
            routing: None,
            roles: None,
            roles_stale: None,
            routing_ui: RoutingUi::default(),
            roles_ui: RolesUi::default(),
            origin: None,
            unavailable: None,
            known: None,
            wanted: None,
            in_flight: false,
            reseed_to: None,
            awaiting: None,
        }
    }

    pub(super) fn dirty(&self) -> bool {
        self.routing
            .as_ref()
            .is_some_and(|routing| !routing.model.dirty_routes().is_empty())
            || self.routing_ui.typed_rename().is_some()
            || self
                .roles
                .as_ref()
                .is_some_and(|roles| !roles.model.dirty_roles().is_empty())
    }

    /// Whether the view that follows a save or a profile change is still awaited.
    fn syncing(&self) -> bool {
        self.awaiting.is_some() || self.reseed_to.is_some()
    }

    fn session_profile(&self) -> Option<String> {
        self.routing
            .as_ref()
            .map(|routing| routing.bindings.profile().to_owned())
            .or_else(|| {
                self.roles
                    .as_ref()
                    .map(|roles| roles.bindings.profile().to_owned())
            })
    }

    pub(super) fn select(&mut self, tab: SettingsTab) {
        self.origin = None;
        self.tab = tab;
    }

    /// The view to ask the core for now, if one is needed and none is on its way.
    pub(super) fn next_view_request(&mut self) -> Option<ViewRequest> {
        if self.in_flight {
            return None;
        }
        if self.wanted.is_none()
            && self.tab != SettingsTab::Providers
            && self.routing.is_none()
            && self.unavailable.is_none()
        {
            self.wanted = Some(None);
        }
        let profile = self.wanted.take()?;
        self.in_flight = true;
        Some(ViewRequest { profile })
    }

    /// A reconnect drops what was asked: the view is asked for again.
    pub(super) fn view_lost(&mut self) {
        if self.in_flight {
            self.in_flight = false;
            if self.wanted.is_none() {
                self.wanted = self.reseed_to.clone().or_else(|| {
                    self.session_profile()
                        .map(|profile| query_profile(&profile))
                });
            }
        }
    }

    fn want_current(&mut self) {
        self.wanted = self.reseed_to.clone().or_else(|| {
            self.session_profile()
                .map(|profile| query_profile(&profile))
        });
    }

    /// The core's answer to a [`ViewRequest`]. An answer that arrives after a newer need arose
    /// is dropped: that need is asked for next.
    pub(super) fn view_arrived(
        &mut self,
        request: &ViewRequest,
        result: Result<BindingSettingsView, ViewError>,
    ) {
        self.in_flight = false;
        if self.wanted.is_some() {
            return;
        }
        match result {
            Ok(view) => self.accept(request, view),
            Err(error) => self.refused(&error),
        }
    }

    fn accept(&mut self, request: &ViewRequest, view: BindingSettingsView) {
        if let Some(target) = &self.reseed_to
            && *target != request.profile
        {
            // Not the profile this change waits for: ask for that one.
            self.wanted = Some(target.clone());
            return;
        }
        if let Some(problem) = view.problem {
            self.reseed_to = None;
            self.awaiting = None;
            self.unreadable(&view.revision, problem);
            return;
        }
        let bindings = Bindings::new(view);
        if self.reseed_to.take().is_some() || self.routing.is_none() {
            self.awaiting = None;
            self.unavailable = None;
            self.reseed(&bindings);
            return;
        }
        if self.session_profile().as_deref() != Some(bindings.profile()) {
            // A view of a profile the screens do not show (they were reseeded since): the save
            // still waits for the view of its own profile.
            self.want_current();
            return;
        }
        let awaiting = self.awaiting.take();
        // The saved item stops being a draft only when the view holds what was sent: it is the
        // file the save wrote, or another revision that has the same value. A view of a file
        // someone else changed since leaves the draft, which is then compared with that file
        // like any other draft and shown as changed elsewhere when it differs.
        let confirmed = awaiting
            .as_ref()
            .filter(|awaiting| self.confirms(awaiting, &bindings))
            .map(|awaiting| &awaiting.job);
        self.adopt(confirmed, bindings);
    }

    /// The file cannot be edited here: nothing is seeded, or the screens keep their drafts
    /// without a file to check them against.
    fn unreadable(&mut self, revision: &SettingsRevision, problem: SettingsProblem) {
        let reason = super::problem_label(problem).to_owned();
        if self.routing.is_none() || !self.dirty() {
            self.routing = None;
            self.roles = None;
            self.roles_stale = None;
            self.unavailable = Some(Unavailable {
                at: Some(revision.clone()),
                reason,
            });
            return;
        }
        if let Some(routing) = &mut self.routing {
            routing.model.conflict = Some(reason.clone());
        }
        self.roles_stale = Some(reason);
    }

    fn refused(&mut self, error: &ViewError) {
        let reseeding = self.reseed_to.take().is_some();
        let awaiting = self.awaiting.take();
        if self.routing.is_none() {
            self.unavailable = Some(Unavailable {
                at: self.known.clone(),
                reason: error.message.clone(),
            });
            return;
        }
        if error.code == Some(ErrorCode::NotFound) && !reseeding {
            // The profile the screens show is gone from the file.
            if self.dirty() {
                if let Some(routing) = &mut self.routing {
                    routing.model.conflict = Some(PROFILE_GONE.to_owned());
                }
                self.roles_stale = Some(PROFILE_GONE.to_owned());
            } else {
                self.routing = None;
                self.roles = None;
                self.roles_stale = None;
                self.wanted = Some(None);
            }
            return;
        }
        if awaiting.is_some() {
            // The write is in the file but its view is not here: the drafts wait for a view of
            // the next snapshot instead of being saved over a revision they cannot quote.
            if let Some(routing) = &mut self.routing {
                routing.model.conflict = Some(STALE_DRAFT.to_owned());
            }
            self.roles_stale = Some(STALE_DRAFT.to_owned());
        }
        if let Some(routing) = &mut self.routing {
            routing.model.validation_error = Some(error.message.clone());
        }
        if let Some(roles) = &mut self.roles {
            roles.model.error = Some(error.message.clone());
        }
    }

    /// Seeds both screens from `bindings`, which replaces what they drafted.
    fn reseed(&mut self, bindings: &Bindings) {
        let selected = self.roles.as_ref().and_then(|roles| roles.model.selected);
        self.routing = Some(Seeded {
            model: bindings.seed_routing(),
            bindings: bindings.clone(),
        });
        let mut model = bindings.seed_roles();
        model.selected = selected.or(Some(ROLES[0].address));
        self.roles = Some(Seeded {
            model,
            bindings: bindings.clone(),
        });
        self.routing_ui.reset_edits();
        self.roles_stale = None;
        self.origin = None;
    }

    /// A snapshot: another revision than the views the screens hold asks for a new view.
    pub(super) fn follow(&mut self, snapshot: &SettingsSnapshot) {
        self.known = Some(snapshot.revision.clone());
        if self
            .unavailable
            .as_ref()
            .is_some_and(|unavailable| unavailable.at.as_ref() != Some(&snapshot.revision))
        {
            self.unavailable = None;
        }
        let moved = |held: &Bindings| held.revision() != &snapshot.revision;
        let routing_moved = self.routing.as_ref().is_some_and(|r| moved(&r.bindings));
        let roles_moved = self.roles.as_ref().is_some_and(|r| moved(&r.bindings));
        if routing_moved || roles_moved {
            self.want_current();
        }
    }

    /// A draft already rebased past the revision `save` quoted has been checked against the
    /// newer file, and is left as it is.
    pub(super) fn stale(&mut self, save: &ModalSave) {
        let quoted = |held: &Bindings| held.revision() == &save.expected_revision;
        match &save.job {
            ModalJob::Route { .. } | ModalJob::RouteDeleted(_) => {
                if let Some(routing) = &mut self.routing
                    && quoted(&routing.bindings)
                {
                    routing.model.conflict = Some(STALE_DRAFT.to_owned());
                }
            }
            ModalJob::Role(_) => {
                if self
                    .roles
                    .as_ref()
                    .is_some_and(|roles| quoted(&roles.bindings))
                {
                    self.roles_stale = Some(STALE_DRAFT.to_owned());
                }
            }
            ModalJob::Created(_) | ModalJob::Deleted(_) => {}
        }
    }

    /// A save worked: the screens hold still until the view that holds it is in.
    /// `wrote`: the revision of the file the save wrote, when the core said which.
    pub(super) fn saved(&mut self, job: &ModalJob, wrote: Option<SettingsRevision>) {
        match job {
            ModalJob::Created(name) => self.reseed_to = Some(query_profile(name)),
            ModalJob::Deleted(_) => self.reseed_to = Some(None),
            ModalJob::Route { .. } | ModalJob::RouteDeleted(_) | ModalJob::Role(_) => {}
        }
        self.awaiting = Some(Awaiting {
            job: job.clone(),
            wrote,
        });
        self.want_current();
    }

    /// Whether `bindings` holds the item `awaiting` saved. The screens do not change while a
    /// save waits, so the draft is what was sent.
    fn confirms(&self, awaiting: &Awaiting, bindings: &Bindings) -> bool {
        if awaiting.wrote.as_ref() == Some(bindings.revision()) {
            return true;
        }
        match &awaiting.job {
            ModalJob::Route { key, name, .. } => self
                .routing
                .as_ref()
                .is_some_and(|routing| bindings.holds_route(&routing.model, key, name)),
            ModalJob::RouteDeleted(key) => !bindings.has_route(key),
            ModalJob::Role(address) => self
                .roles
                .as_ref()
                .is_some_and(|roles| bindings.holds_role(&roles.model, address)),
            ModalJob::Created(_) | ModalJob::Deleted(_) => true,
        }
    }

    fn adopt(&mut self, job: Option<&ModalJob>, bindings: Bindings) {
        let mut renames = BTreeMap::new();
        if let Some(routing) = &mut self.routing {
            let saved = match job {
                Some(ModalJob::Route {
                    key,
                    name,
                    moved_refs,
                }) => {
                    if *moved_refs {
                        renames.insert(key.clone(), name.clone());
                    }
                    Some((key.as_str(), name.as_str()))
                }
                Some(ModalJob::RouteDeleted(key)) => {
                    routing.model.routes.remove(key);
                    routing.model.route_name_edits.remove(key);
                    routing.model.base_routes.remove(key);
                    None
                }
                _ => None,
            };
            bindings.adopt_routing(&mut routing.model, saved);
            routing.bindings = bindings.clone();
        }
        if let Some(roles) = &mut self.roles {
            let saved = match job {
                Some(ModalJob::Role(address)) => Some(*address),
                _ => None,
            };
            bindings.adopt_roles(&mut roles.model, &renames, saved);
            roles.bindings = bindings;
            self.roles_stale = None;
        }
        if let Some(ModalJob::Route { key, .. }) = job
            && self.tab == SettingsTab::Routing
            && self
                .origin
                .as_ref()
                .is_some_and(|origin| origin.route == *key)
            && let Some(origin) = self.origin.take()
        {
            self.tab = SettingsTab::AgentRoles;
            if let Some(roles) = &mut self.roles {
                roles.model.selected = Some(origin.role);
            }
        }
    }

    pub(super) fn body(&mut self, ui: &mut egui::Ui, busy: bool, height: f32) -> Option<ModalSave> {
        if self.tab != SettingsTab::Providers && self.routing.is_none() {
            match &self.unavailable {
                Some(unavailable) => unavailable_tab(ui, Some(&unavailable.reason)),
                None => {
                    ui.label("Loading settings…");
                }
            }
            return None;
        }
        let busy = busy || self.syncing();
        match self.tab {
            SettingsTab::Providers => None,
            SettingsTab::Routing => {
                let routing = self.routing.as_mut()?;
                let action = ui
                    .add_enabled_ui(!busy, |ui| {
                        routing_body(ui, &mut routing.model, &mut self.routing_ui, height)
                    })
                    .inner?;
                match action {
                    RouteAction::Delete(key) => self.delete_route(&key),
                }
            }
            SettingsTab::AgentRoles => {
                let roles = self.roles.as_mut()?;
                let action = ui
                    .add_enabled_ui(!busy, |ui| {
                        roles_body(
                            ui,
                            &mut roles.model,
                            &mut self.roles_ui,
                            self.roles_stale.as_deref(),
                            height,
                        )
                    })
                    .inner?;
                match action {
                    RolesAction::CreateRoute(logical) => {
                        self.create_route(&logical);
                        None
                    }
                }
            }
        }
    }

    /// The profile control of the Model Settings header. It follows the section: Routing and
    /// Agent Roles edit the same profile (a change reseeds both), and Providers shows it muted,
    /// since a provider does not belong to a profile.
    pub(super) fn header_profile(&mut self, ui: &mut egui::Ui, busy: bool) -> Option<ModalSave> {
        let locked = self.dirty() || self.syncing();
        let fallback = self.session_profile();
        let picker = match self.tab {
            SettingsTab::Routing => self
                .routing
                .as_mut()
                .map(|seeded| &mut seeded.model.profiles),
            SettingsTab::AgentRoles => self.roles.as_mut().map(|seeded| &mut seeded.model.profiles),
            SettingsTab::Providers => None,
        };
        let action = match picker {
            Some(picker) => role_profile_header(ui, picker, !busy, locked),
            None => {
                let mut shown = RoleProfilePicker::default();
                if let Some(profile) = fallback {
                    shown.names = vec![profile.clone()];
                    shown.selected = profile;
                }
                role_profile_header(ui, &mut shown, false, false);
                None
            }
        };
        self.profile(action?, locked)
    }

    /// What the footer shows and offers for the open section, or `None` where it has nothing
    /// to save (Providers, or a section not seeded).
    pub(super) fn footer_state(&self) -> Option<FooterState> {
        match self.tab {
            SettingsTab::Providers => None,
            SettingsTab::Routing => {
                let model = &self.routing.as_ref()?.model;
                let mut dirty = model.dirty_routes();
                let selected = model.selected.as_deref();
                // A name typed but not yet accepted is an unsaved edit of its route too.
                let typing = self.routing_ui.typed_rename();
                if let Some(key) = typing
                    && !dirty.iter().any(|name| name == key)
                {
                    dirty.push(key.to_owned());
                }
                let selected_dirty =
                    selected.is_some_and(|key| model.route_is_dirty(key) || typing == Some(key));
                let blocked = model.conflict.is_some()
                    || selected.is_some_and(|key| model.conflicted.contains(key));
                let others = dirty.len() - usize::from(selected_dirty);
                let summary = summary(
                    selected_dirty
                        .then(|| selected.map(|key| model.shown_name(key).to_owned()))
                        .flatten(),
                    others,
                    "route",
                );
                let syncing = self.syncing();
                Some(FooterState {
                    save_label: "Save routing",
                    can_save: selected_dirty && !blocked && !syncing,
                    can_discard: selected_dirty && !syncing,
                    why_not: (selected_dirty && syncing)
                        .then_some(SYNCING)
                        .or((selected_dirty && blocked).then_some(
                            "Changed elsewhere: discard these edits to use the saved route",
                        ))
                        .or_else(|| {
                            (!selected_dirty && others > 0)
                                .then_some("Open a route with unsaved changes to save it")
                        }),
                    summary,
                })
            }
            SettingsTab::AgentRoles => {
                let model = &self.roles.as_ref()?.model;
                let dirty = model.dirty_roles();
                let selected = model.selected.and_then(role_named);
                let selected_dirty = selected.is_some_and(|role| model.role_is_dirty(role));
                let blocked = self.roles_stale.is_some()
                    || selected.is_some_and(|role| model.conflicted.contains(role.address));
                let others = dirty.len() - usize::from(selected_dirty);
                let summary = summary(
                    selected_dirty
                        .then(|| selected.map(|role| role.label.to_owned()))
                        .flatten(),
                    others,
                    "role",
                );
                let syncing = self.syncing();
                Some(FooterState {
                    save_label: "Save role",
                    can_save: selected_dirty && !blocked && !syncing,
                    can_discard: selected_dirty && !syncing,
                    why_not: (selected_dirty && syncing)
                        .then_some(SYNCING)
                        .or((selected_dirty && blocked).then_some(
                            "Changed elsewhere: discard these edits to use the saved role",
                        ))
                        .or_else(|| {
                            (!selected_dirty && others > 0)
                                .then_some("Select a role with unsaved changes to save it")
                        }),
                    summary,
                })
            }
        }
    }

    /// Discards the edits of the selected route or role, and of nothing else.
    ///
    /// While a save waits for the view that holds it the screens are not touched: what is
    /// shown as unsaved is then still the value the save wrote, and discarding it would bring
    /// back an older one as a new edit.
    pub(super) fn discard_selected(&mut self) {
        if self.syncing() {
            return;
        }
        match self.tab {
            SettingsTab::Routing => {
                if let Some(routing) = &mut self.routing
                    && let Some(key) = routing.model.selected.clone()
                {
                    routing.model.discard_route(&key);
                    self.routing_ui.stop_editing(&key);
                }
            }
            SettingsTab::AgentRoles => {
                if let Some(roles) = &mut self.roles
                    && let Some(role) = roles.model.selected.and_then(role_named)
                {
                    roles.model.discard_role(role);
                    self.roles_ui.stop_editing();
                }
            }
            SettingsTab::Providers => {}
        }
    }

    /// The save of the selected route or role.
    pub(super) fn save_selected(&mut self) -> Option<ModalSave> {
        match self.tab {
            SettingsTab::Routing => self.save_route(),
            SettingsTab::AgentRoles => self.save_role(),
            SettingsTab::Providers => None,
        }
    }

    fn save_route(&mut self) -> Option<ModalSave> {
        if self.syncing() {
            return None;
        }
        let routing = self.routing.as_mut()?;
        let key = routing.model.selected.clone()?;
        if routing.model.conflict.is_some() || routing.model.conflicted.contains(&key) {
            return None;
        }
        if let Err(error) = self.routing_ui.commit_name(&mut routing.model, &key) {
            routing.model.validation_error = Some(error);
            return None;
        }
        if !routing.model.route_is_dirty(&key) {
            return None;
        }
        match routing.model.validated_route(&key) {
            Ok((name, candidates)) => {
                routing.model.validation_error = None;
                let saved = !routing.model.route_is_new(&key);
                let moved_refs = name != key && saved;
                Some(ModalSave {
                    command: ModalCommand::SaveRoute {
                        profile: routing.bindings.profile().to_owned(),
                        original_name: saved.then(|| key.clone()),
                        name: name.clone(),
                        candidates: candidates.iter().map(|c| c.to_wire()).collect(),
                    },
                    job: ModalJob::Route {
                        key,
                        name,
                        moved_refs,
                    },
                    expected_revision: routing.bindings.revision().clone(),
                })
            }
            Err(error) => {
                routing.model.validation_error = Some(error);
                None
            }
        }
    }

    fn save_role(&mut self) -> Option<ModalSave> {
        if self.roles_stale.is_some() || self.syncing() {
            return None;
        }
        let roles = self.roles.as_mut()?;
        let role = roles.model.selected.and_then(role_named)?;
        if roles.model.conflicted.contains(role.address) || !roles.model.role_is_dirty(role) {
            return None;
        }
        match roles.model.validate_role(role) {
            Ok(()) => {
                roles.model.error = None;
                let (binding, categories) = roles.model.role_wire(role);
                Some(ModalSave {
                    job: ModalJob::Role(role.address),
                    command: ModalCommand::SaveRole {
                        profile: roles.bindings.profile().to_owned(),
                        role: role.address.to_owned(),
                        binding,
                        categories,
                    },
                    expected_revision: roles.bindings.revision().clone(),
                })
            }
            Err(error) => {
                roles.model.error = Some(error);
                None
            }
        }
    }

    fn delete_route(&mut self, key: &str) -> Option<ModalSave> {
        if self.syncing() {
            return None;
        }
        let routing = self.routing.as_mut()?;
        if routing.model.conflict.is_some() {
            return None;
        }
        routing.model.validation_error = None;
        if routing.model.route_is_new(key) {
            // Not saved: there is nothing in the file to delete.
            routing.model.routes.remove(key);
            routing.model.route_name_edits.remove(key);
            if routing.model.selected.as_deref() == Some(key) {
                routing.model.selected = None;
            }
            self.routing_ui.stop_editing(key);
            return None;
        }
        Some(ModalSave {
            job: ModalJob::RouteDeleted(key.to_owned()),
            command: ModalCommand::DeleteRoute {
                profile: routing.bindings.profile().to_owned(),
                name: key.to_owned(),
            },
            expected_revision: routing.bindings.revision().clone(),
        })
    }

    /// Opens Routing on the route a role's binding asks for, to be saved there; saving it
    /// returns to the role.
    fn create_route(&mut self, logical: &str) {
        let Some(roles) = &self.roles else {
            return;
        };
        let agents = roles.model.agents.clone();
        let role = roles.model.selected;
        if self.routing.is_none() {
            self.routing = Some(Seeded {
                model: roles.bindings.seed_routing(),
                bindings: roles.bindings.clone(),
            });
        }
        self.tab = SettingsTab::Routing;
        self.origin = role.map(|role| Origin {
            role,
            route: logical.to_owned(),
        });
        if let Some(routing) = &mut self.routing {
            routing.model.add_prefill_route(logical, &agents);
            routing.model.selected = Some(logical.to_owned());
            self.routing_ui.rename_new(logical);
        }
    }

    fn profile(&mut self, action: RoleProfileAction, locked: bool) -> Option<ModalSave> {
        if locked {
            return None;
        }
        let (bindings, picker) = match (self.tab, &self.routing, &self.roles) {
            (SettingsTab::Routing, Some(seeded), _) => (&seeded.bindings, &seeded.model.profiles),
            (_, _, Some(seeded)) => (&seeded.bindings, &seeded.model.profiles),
            _ => return None,
        };
        let result = match &action {
            RoleProfileAction::Select(name) => {
                let target = query_profile(name);
                self.reseed_to = Some(target.clone());
                self.wanted = Some(target);
                return None;
            }
            RoleProfileAction::Create(name) => picker.validate_new_name(name).map(|name| {
                (
                    ModalJob::Created(name.clone()),
                    ModalCommand::CreateProfile {
                        source: bindings.profile().to_owned(),
                        name,
                    },
                )
            }),
            RoleProfileAction::Delete(name) => Ok((
                ModalJob::Deleted(name.clone()),
                ModalCommand::DeleteProfile { name: name.clone() },
            )),
        };
        let expected_revision = bindings.revision().clone();
        match result {
            Ok((job, command)) => Some(ModalSave {
                job,
                command,
                expected_revision,
            }),
            Err(error) => {
                match (self.tab, &mut self.routing, &mut self.roles) {
                    (SettingsTab::Routing, Some(routing), _) => {
                        routing.model.validation_error = Some(error);
                    }
                    (_, _, Some(roles)) => roles.model.error = Some(error),
                    _ => {}
                }
                None
            }
        }
    }
}

/// "Unsaved routing changes (worker)" with a note of how many others are unsaved too.
fn summary(selected: Option<String>, others: usize, noun: &str) -> Option<String> {
    let plural = if others == 1 { "" } else { "s" };
    match (selected, others) {
        (None, 0) => None,
        (Some(name), 0) => Some(format!("Unsaved changes: {name}")),
        (Some(name), others) => Some(format!(
            "Unsaved changes: {name} (+{others} other {noun}{plural})"
        )),
        (None, others) => Some(format!("{others} other {noun}{plural} unsaved")),
    }
}
