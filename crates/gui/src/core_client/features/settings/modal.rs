//! The Routing and Agent Roles sections of Model Settings: drafts seeded from the core's view of
//! one role profile, saved with a typed command that quotes the revision the draft was made
//! from: every unsaved route of the profile in one command (all are saved, or none), one role
//! at a time for Agent Roles.
//!
//! The screen reads no file and parses no TOML. A routing save sends every route with unsaved
//! edits, whichever card is open or shown (a rename included: the core moves the bindings that
//! name it); an Agent Roles save sends the selected role, and the edits of the other roles stay
//! drafts, neither saved nor discarded. While a save is pending, no view is adopted. Only the
//! first read asked after Ready can confirm the save, and only by matching its revision.
//! Otherwise the user must read the current settings to review what was saved before saving again.
use super::generated_routes::{Generation, GenerationAction};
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
        AddGeneratedRoutes, BindingSettingsView, BindingValue, CategoryBinding, CreateRoleProfile,
        DeleteRoleProfile, DeleteRoute, GeneratedRoutePreview, RouteEdit, SaveRoleBinding,
        SaveRouting, SettingsCommand, SettingsProblem, SettingsRevision, SettingsSnapshot,
    },
};

pub(super) const STALE_DRAFT: &str =
    "The settings were changed elsewhere. This draft is checked against them when they arrive.";
pub(super) const PROFILE_GONE: &str = "This role profile was removed elsewhere, so these edits cannot be saved. Discard them to continue.";
const SYNCING: &str = "Waiting for the saved settings";
pub(super) const UNCONFIRMED: &str = "Save not confirmed. The settings may have changed after saving. Re-read settings and check what was saved.";

pub(super) struct Seeded<M> {
    pub model: M,
    pub bindings: Bindings,
}

/// A route of a routing save: saved under `name`, which it had as `key` in the draft.
/// `moved_refs`: it was a saved route renamed, so the file's bindings that named it were
/// renamed with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SavedRoute {
    pub key: String,
    pub name: String,
    pub moved_refs: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ModalJob {
    /// Every route with unsaved edits, saved in one write.
    Routes(Vec<SavedRoute>),
    RouteDeleted(String),
    /// The role at this address in the settings file.
    Role(&'static str),
    Created(String),
    Deleted(String),
    /// Routes added from the models.dev proposals; how many.
    Generated(usize),
}

impl ModalJob {
    pub(super) fn notice(&self) -> String {
        match self {
            Self::Routes(routes) => match routes.as_slice() {
                [route] => format!("Route '{}' saved. Applied to the running core.", route.name),
                routes => format!(
                    "{} routes saved. Applied to the running core.",
                    routes.len()
                ),
            },
            Self::RouteDeleted(name) => {
                format!("Route '{name}' deleted. Applied to the running core.")
            }
            Self::Role(address) => {
                let label = ROLES
                    .iter()
                    .find(|role| role.address == *address)
                    .map_or(*address, |role| role.label);
                format!("{label} saved. Applied to the running core.")
            }
            Self::Created(name) => {
                format!("Role profile '{name}' created. Applied to the running core.")
            }
            Self::Deleted(name) => {
                format!("Role profile '{name}' deleted. Applied to the running core.")
            }
            Self::Generated(1) => {
                "1 route added from models.dev. Applied to the running core.".into()
            }
            Self::Generated(count) => {
                format!("{count} routes added from models.dev. Applied to the running core.")
            }
        }
    }
}

/// What a save asks of the core, before it has an operation id.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum ModalCommand {
    SaveRouting {
        profile: String,
        edits: Vec<RouteEdit>,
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
    AddGenerated {
        prepare_id: OperationId,
        names: Vec<String>,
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
            ModalCommand::SaveRouting { profile, edits } => {
                SettingsCommand::SaveRouting(SaveRouting {
                    operation_id,
                    expected_revision,
                    profile,
                    edits,
                })
            }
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
            ModalCommand::AddGenerated { prepare_id, names } => {
                SettingsCommand::AddGeneratedRoutes(AddGeneratedRoutes {
                    operation_id,
                    prepare_id,
                    expected_revision,
                    names,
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
    purpose: ViewPurpose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewPurpose {
    Follow,
    Confirm,
    Review,
}

impl ViewRequest {
    fn profile_name(&self) -> &str {
        self.profile.as_deref().unwrap_or(DEFAULT_ROLE_PROFILE)
    }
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
    /// The models.dev proposals, shown in place of the route cards.
    generation: Option<Generation>,
    origin: Option<Origin>,
    unavailable: Option<Unavailable>,
    /// The revision of the last snapshot seen.
    known: Option<SettingsRevision>,
    /// A view that is needed and not yet asked for.
    wanted: Option<Option<String>>,
    /// A view was asked for and has not answered.
    in_flight: Option<ViewPurpose>,
    /// The profile the screens are to be reseeded with once its view arrives.
    reseed_to: Option<Option<String>>,
    /// The save that worked, until the view that follows it is in.
    awaiting: Option<Awaiting>,
    /// A finished confirmation attempt, pending the user's review (not another confirmation).
    unconfirmed: bool,
    review_refresh: Option<OperationId>,
    /// Why the last re-read of an unconfirmed save did not end the review: the refresh was
    /// refused or lost, or the view that followed it could not be read.
    review_failure: Option<String>,
}

/// A save the core accepted: what it was, and the revision of the file it wrote, which the view
/// that follows is checked against before the saved item stops being a draft.
struct Awaiting {
    job: ModalJob,
    wrote: Option<SettingsRevision>,
    /// The text that says the save was written but not applied; the confirmation shows it
    /// instead of the notice of a save that applied.
    unapplied: Option<String>,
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
            generation: None,
            origin: None,
            unavailable: None,
            known: None,
            wanted: None,
            in_flight: None,
            reseed_to: None,
            awaiting: None,
            unconfirmed: false,
            review_refresh: None,
            review_failure: None,
        }
    }

    pub(super) fn dirty(&self) -> bool {
        !self.unsaved_routes().is_empty()
            || self
                .roles
                .as_ref()
                .is_some_and(|roles| !roles.model.dirty_roles().is_empty())
    }

    /// The routes with unsaved edits, wherever their cards are and whatever the filter shows: the
    /// routes that differ from the saved ones, and the route whose name field holds a name not yet
    /// accepted (an edit that is not in the draft until it is). Each is listed once.
    fn unsaved_routes(&self) -> Vec<String> {
        let Some(routing) = &self.routing else {
            return Vec::new();
        };
        let mut keys = routing.model.dirty_routes();
        if let Some(key) = self.routing_ui.typed_rename()
            && !keys.iter().any(|name| name == key)
        {
            keys.push(key.to_owned());
        }
        keys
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
        if self.in_flight.is_some() {
            return None;
        }
        if self.wanted.is_none()
            && self.tab != SettingsTab::Providers
            && self.tab != SettingsTab::Compaction
            && self.routing.is_none()
            && self.unavailable.is_none()
        {
            self.wanted = Some(None);
        }
        let profile = self.wanted.take()?;
        let purpose = if self.awaiting.is_some() {
            ViewPurpose::Confirm
        } else if self.needs_review() {
            ViewPurpose::Review
        } else {
            ViewPurpose::Follow
        };
        self.in_flight = Some(purpose);
        Some(ViewRequest { profile, purpose })
    }

    /// A reconnect drops what was asked. It ends a confirmation attempt; an
    /// ordinary read can be reissued.
    pub(super) fn view_lost(&mut self) {
        if let Some(generation) = &mut self.generation {
            generation.reconnected();
        }
        let lost = self.in_flight.take();
        if let Some(awaiting) = self.awaiting.take() {
            self.unconfirm(awaiting.job, None);
            return;
        }
        if lost.is_some()
            && self.wanted.is_none()
            && (!self.needs_review() || lost == Some(ViewPurpose::Review))
        {
            self.want_current();
        }
    }

    fn want_current(&mut self) {
        self.wanted = self.reseed_to.clone().or_else(|| {
            self.session_profile()
                .map(|profile| query_profile(&profile))
        });
    }

    /// The core's answer to a [`ViewRequest`]. Returns the final notice for a
    /// confirmation attempt (empty when the modal instead shows the review warning).
    pub(super) fn view_arrived(
        &mut self,
        request: &ViewRequest,
        result: Result<BindingSettingsView, ViewError>,
        save_pending: bool,
    ) -> Option<String> {
        self.in_flight = None;
        if save_pending {
            // Do not even rebase unrelated drafts: a rename can change their references,
            // and a newly created route can look like a conflict with its own draft.
            self.wanted.get_or_insert_with(|| request.profile.clone());
            return None;
        }
        if request.purpose == ViewPurpose::Confirm
            && let Some(awaiting) = self.awaiting.take()
        {
            let bindings = result
                .ok()
                .filter(|view| view.problem.is_none() && view.profile == request.profile_name())
                .map(Bindings::new);
            if let Some(bindings) = bindings
                .as_ref()
                .filter(|view| awaiting.wrote.as_ref() == Some(view.revision()))
            {
                if self.reseed_to.take().is_some() {
                    self.reseed(bindings);
                } else {
                    self.adopt(Some(&awaiting.job), bindings.clone());
                }
                return Some(awaiting.unapplied.unwrap_or_else(|| awaiting.job.notice()));
            }
            self.unconfirm(awaiting.job, bindings);
            return Some(String::new());
        }
        // Only a read issued after Ready can settle the save, even if a read
        // from before Ready happens to carry the same revision.
        if self.awaiting.is_some() || self.wanted.is_some() {
            return None;
        }
        if self.needs_review() {
            if request.purpose == ViewPurpose::Review {
                self.review(request, result);
            }
            return None;
        }
        match result {
            Ok(view) => self.accept(request, view),
            Err(error) => self.refused(&error),
        }
        None
    }

    pub(super) fn save_lost(&mut self, job: ModalJob) {
        self.unconfirm(job, None);
    }

    fn unconfirm(&mut self, job: ModalJob, bindings: Option<Bindings>) {
        self.reseed_to = None;
        self.wanted = None;
        self.retain_unconfirmed(&job);
        self.generation = None;
        if let Some(bindings) = bindings
            && self.session_profile().as_deref() == Some(bindings.profile())
        {
            // Ordinary rebase only: not a save confirmation and no draft reference moves.
            self.adopt(None, bindings);
        }
        self.review_failure = None;
        self.unconfirmed = true;
    }

    fn retain_unconfirmed(&mut self, job: &ModalJob) {
        match job {
            ModalJob::Routes(saved) => {
                if let Some(routing) = &mut self.routing {
                    for route in saved {
                        routing.model.retain_unconfirmed(&route.key);
                    }
                }
            }
            ModalJob::RouteDeleted(key) => {
                if let Some(routing) = &mut self.routing {
                    routing.model.retain_unconfirmed(key);
                }
            }
            ModalJob::Role(address) => {
                if let Some(roles) = &mut self.roles {
                    roles.model.retain_unconfirmed(address);
                }
            }
            ModalJob::Created(_) | ModalJob::Deleted(_) | ModalJob::Generated(_) => {}
        }
    }

    pub(super) fn needs_review(&self) -> bool {
        self.unconfirmed
    }

    pub(super) fn can_reread(&self) -> bool {
        self.needs_review()
            && self.review_refresh.is_none()
            && self.in_flight.is_none()
            && self.wanted.is_none()
    }

    pub(super) fn refresh_started(&mut self, id: OperationId) {
        self.review_refresh = Some(id);
        self.review_failure = None;
    }

    /// The refresh asked for by a re-read ended: `failure` is why it did not work (`None`: it did).
    pub(super) fn refresh_ended(&mut self, id: &OperationId, failure: Option<String>) {
        if self.review_refresh.as_ref() != Some(id) {
            return;
        }
        self.review_refresh = None;
        match failure {
            None => self.want_current(),
            Some(reason) => self.review_failure = Some(reason),
        }
    }

    /// What the footer says while a save is unconfirmed: the warning, led by why the last
    /// re-read did not settle it, if it did not.
    pub(super) fn review_notice(&self) -> String {
        match &self.review_failure {
            Some(reason) => format!("Re-read failed: {reason} {UNCONFIRMED}"),
            None => UNCONFIRMED.to_owned(),
        }
    }

    /// The user re-read the current view, not the old save. A readable view
    /// allows editing again, leaving any conflicting drafts to Discard.
    fn review(&mut self, request: &ViewRequest, result: Result<BindingSettingsView, ViewError>) {
        match result {
            Ok(view) if view.problem.is_none() && view.profile == request.profile_name() => {
                let bindings = Bindings::new(view);
                if self.session_profile().as_deref() == Some(bindings.profile()) {
                    self.adopt(None, bindings);
                    self.unconfirmed = false;
                    self.review_failure = None;
                } else if !self.dirty() && request.profile.is_none() {
                    self.reseed(&bindings);
                    self.unconfirmed = false;
                    self.review_failure = None;
                } else {
                    self.review_failure = Some(
                        "The settings read belong to another profile than the one shown."
                            .to_owned(),
                    );
                }
            }
            Ok(view) => {
                self.review_failure = Some(match view.problem {
                    Some(problem) => super::problem_label(problem).to_owned(),
                    None => "The settings read belong to another profile than the one asked for."
                        .to_owned(),
                });
            }
            Err(error) if error.code == Some(ErrorCode::NotFound) && request.profile.is_some() => {
                if self.dirty() {
                    self.refused(&error);
                } else {
                    // The old profile is gone; show the default once it can be read.
                    self.wanted = Some(None);
                }
            }
            Err(error) => self.review_failure = Some(error.message),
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
            self.unreadable(&view.revision, problem);
            return;
        }
        let bindings = Bindings::new(view);
        if self.reseed_to.take().is_some() || self.routing.is_none() {
            self.unavailable = None;
            self.reseed(&bindings);
            return;
        }
        if self.session_profile().as_deref() != Some(bindings.profile()) {
            // A view of a profile the screens do not show (they were reseeded since).
            self.want_current();
            return;
        }
        self.adopt(None, bindings);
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
        self.generation = None;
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
        if !self.needs_review() && (routing_moved || roles_moved) {
            self.want_current();
        }
    }

    /// A draft already rebased past the revision `save` quoted has been checked against the
    /// newer file, and is left as it is.
    pub(super) fn stale(&mut self, save: &ModalSave) {
        let quoted = |held: &Bindings| held.revision() == &save.expected_revision;
        match &save.job {
            ModalJob::Routes(_) | ModalJob::RouteDeleted(_) => {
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
            ModalJob::Created(_) | ModalJob::Deleted(_) | ModalJob::Generated(_) => {}
        }
    }

    /// A save reached Ready: the screens hold still until the first read asked after it.
    /// `wrote`: the revision of the file the save wrote, when the core said which.
    pub(super) fn saved(
        &mut self,
        job: &ModalJob,
        wrote: Option<SettingsRevision>,
        unapplied: Option<String>,
    ) {
        match job {
            ModalJob::Created(name) => self.reseed_to = Some(query_profile(name)),
            ModalJob::Deleted(_) => self.reseed_to = Some(None),
            ModalJob::Generated(_) => self.generation = None,
            ModalJob::Routes(_) | ModalJob::RouteDeleted(_) | ModalJob::Role(_) => {}
        }
        self.awaiting = Some(Awaiting {
            job: job.clone(),
            wrote,
            unapplied,
        });
        self.want_current();
    }

    fn adopt(&mut self, job: Option<&ModalJob>, bindings: Bindings) {
        let mut renames = BTreeMap::new();
        if let Some(routing) = &mut self.routing {
            let mut saved: Vec<(&str, &str)> = Vec::new();
            match job {
                Some(ModalJob::Routes(routes)) => {
                    for route in routes {
                        if route.moved_refs {
                            renames.insert(route.key.clone(), route.name.clone());
                        }
                        saved.push((route.key.as_str(), route.name.as_str()));
                    }
                }
                Some(ModalJob::RouteDeleted(key)) => {
                    routing.model.discard_route(key);
                    routing.model.routes.remove(key);
                    routing.model.base_routes.remove(key);
                }
                _ => {}
            }
            bindings.adopt_routing(
                &mut routing.model,
                &saved,
                self.routing_ui.typed_rename_with_value(),
            );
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
        if let Some(ModalJob::Routes(saved)) = job
            && self.tab == SettingsTab::Routing
            && self
                .origin
                .as_ref()
                .is_some_and(|origin| saved.iter().any(|route| route.key == origin.route))
            && let Some(origin) = self.origin.take()
        {
            self.tab = SettingsTab::AgentRoles;
            if let Some(roles) = &mut self.roles {
                roles.model.selected = Some(origin.role);
            }
        }
    }

    pub(super) fn body(
        &mut self,
        ui: &mut egui::Ui,
        busy: bool,
        height: f32,
        details: &crate::panes::core_model_picker::ModelDetails,
    ) -> Option<ModalSave> {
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
        let editable = !self.needs_review();
        match self.tab {
            SettingsTab::Providers | SettingsTab::Compaction => None,
            SettingsTab::Routing if self.generation.is_some() => {
                // Agent roles can add a route to the draft while the proposals are open.
                let editable = editable && self.unsaved_routes().is_empty();
                let action = ui
                    .add_enabled_ui(!busy, |ui| {
                        let revision = self.routing.as_ref()?.bindings.revision();
                        self.generation
                            .as_mut()?
                            .show(ui, revision, editable, height)
                    })
                    .inner?;
                match action {
                    GenerationAction::Close => {
                        self.generation = None;
                        None
                    }
                    GenerationAction::Again => {
                        self.generate();
                        None
                    }
                    GenerationAction::Add {
                        prepare_id,
                        revision,
                        names,
                    } => self.add_generated(prepare_id, revision, names),
                }
            }
            SettingsTab::Routing => {
                let routing = self.routing.as_mut()?;
                let action = ui
                    .add_enabled_ui(!busy, |ui| {
                        routing_body(
                            ui,
                            &mut routing.model,
                            &mut self.routing_ui,
                            height,
                            details,
                            editable,
                        )
                    })
                    .inner?;
                match action {
                    RouteAction::Delete(key) => self.delete_route(&key),
                    RouteAction::Generate => {
                        self.generate();
                        None
                    }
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
                            editable,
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

    /// Opens the models.dev proposals for the profile the Routing section shows.
    fn generate(&mut self) {
        self.generation = self.routing.as_ref().map(|routing| {
            Generation::new(
                query_profile(routing.bindings.profile()),
                routing.bindings.revision().clone(),
            )
        });
    }

    fn add_generated(
        &mut self,
        prepare_id: OperationId,
        expected_revision: SettingsRevision,
        names: Vec<String>,
    ) -> Option<ModalSave> {
        if self.syncing() || self.needs_review() || !self.unsaved_routes().is_empty() {
            return None;
        }
        Some(ModalSave {
            job: ModalJob::Generated(names.len()),
            command: ModalCommand::AddGenerated { prepare_id, names },
            expected_revision,
        })
    }

    /// The command that prepares the proposals just asked for.
    pub(super) fn generation_command(
        &mut self,
        operation_id: OperationId,
    ) -> Option<SettingsCommand> {
        self.generation.as_mut()?.command(operation_id)
    }

    pub(super) fn generation_ended(&mut self, id: &OperationId, failure: Option<String>) {
        if let Some(generation) = &mut self.generation {
            generation.ended(id, failure);
        }
    }

    pub(super) fn take_generation_read(&mut self) -> Option<OperationId> {
        self.generation.as_mut()?.take_read()
    }

    pub(super) fn generation_arrived(
        &mut self,
        id: &OperationId,
        result: Result<GeneratedRoutePreview, String>,
    ) {
        if let Some(generation) = &mut self.generation {
            generation.arrived(id, result);
        }
    }

    /// The profile control of the Model Settings header. It follows the section: Routing and
    /// Agent Roles edit the same profile (a change reseeds both), and Providers shows it muted,
    /// since a provider does not belong to a profile.
    pub(super) fn header_profile(&mut self, ui: &mut egui::Ui, busy: bool) -> Option<ModalSave> {
        let locked = self.dirty() || self.syncing() || self.needs_review();
        let fallback = self.session_profile();
        let picker = match self.tab {
            SettingsTab::Routing => self
                .routing
                .as_mut()
                .map(|seeded| &mut seeded.model.profiles),
            SettingsTab::AgentRoles => self.roles.as_mut().map(|seeded| &mut seeded.model.profiles),
            SettingsTab::Providers | SettingsTab::Compaction => None,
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
            SettingsTab::Providers | SettingsTab::Compaction => None,
            SettingsTab::Routing => {
                let model = &self.routing.as_ref()?.model;
                let unsaved = self.unsaved_routes();
                let any = !unsaved.is_empty();
                let blocked = model.conflict.is_some()
                    || unsaved.iter().any(|key| model.conflicted.contains(key));
                let syncing = self.syncing();
                let summary = match unsaved.len() {
                    0 => None,
                    1 => Some("1 route unsaved".to_owned()),
                    count => Some(format!("{count} routes unsaved")),
                };
                Some(FooterState {
                    save_label: "Save routing",
                    can_save: any && !blocked && !syncing && !self.needs_review(),
                    can_discard: any && !syncing,
                    why_not: (any && self.needs_review())
                        .then_some(UNCONFIRMED)
                        .or((any && syncing).then_some(SYNCING))
                        .or((any && blocked).then_some(
                            "Changed elsewhere: discard all unsaved routes to use the saved ones",
                        )),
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
                    can_save: selected_dirty && !blocked && !syncing && !self.needs_review(),
                    can_discard: selected_dirty && !syncing,
                    why_not: (selected_dirty && self.needs_review())
                        .then_some(UNCONFIRMED)
                        .or((selected_dirty && syncing).then_some(SYNCING))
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

    /// Discards the unsaved edits of the open section: every unsaved route in Routing, wherever
    /// its card is, or the selected role in Agent Roles.
    ///
    /// While a save waits for the view that holds it the screens are not touched: what is
    /// shown as unsaved is then still the value the save wrote, and discarding it would bring
    /// back an older one as a new edit.
    pub(super) fn discard_edits(&mut self) {
        if self.syncing() {
            return;
        }
        match self.tab {
            SettingsTab::Routing => {
                let unsaved = self.unsaved_routes();
                if let Some(routing) = &mut self.routing {
                    routing.model.discard_routes(&unsaved);
                }
                self.routing_ui.reset_edits();
            }
            SettingsTab::AgentRoles => {
                if let Some(roles) = &mut self.roles
                    && let Some(role) = roles.model.selected.and_then(role_named)
                {
                    roles.model.discard_role(role);
                    self.roles_ui.stop_editing();
                }
            }
            SettingsTab::Providers | SettingsTab::Compaction => {}
        }
    }

    /// The save of the open section: every unsaved route in Routing, or the selected role in
    /// Agent Roles.
    pub(super) fn save_edits(&mut self) -> Option<ModalSave> {
        match self.tab {
            SettingsTab::Routing => self.save_routes(),
            SettingsTab::AgentRoles => self.save_role(),
            SettingsTab::Providers | SettingsTab::Compaction => None,
        }
    }

    /// Every route with unsaved edits as one save, or nothing: a route that cannot be saved,
    /// one changed elsewhere, or a name that is not acceptable stops the whole save and keeps
    /// every draft.
    fn save_routes(&mut self) -> Option<ModalSave> {
        if self.syncing() || self.needs_review() {
            return None;
        }
        let unsaved = self.unsaved_routes();
        let routing = self.routing.as_mut()?;
        if unsaved.is_empty()
            || routing.model.conflict.is_some()
            || unsaved
                .iter()
                .any(|key| routing.model.conflicted.contains(key))
        {
            return None;
        }
        if let Some(key) = self.routing_ui.renaming_key().map(str::to_owned)
            && let Err(error) = self.routing_ui.commit_name(&mut routing.model, &key)
        {
            routing.model.validation_error = Some(format!("{error} (route '{key}')"));
            return None;
        }
        let mut edits = Vec::new();
        let mut saved = Vec::new();
        for key in routing.model.dirty_routes() {
            match routing.model.validated_route(&key) {
                Ok((name, candidates)) => {
                    let existing = !routing.model.route_is_new(&key);
                    edits.push(RouteEdit {
                        original_name: existing.then(|| key.clone()),
                        name: name.clone(),
                        candidates: candidates.iter().map(|c| c.to_wire()).collect(),
                    });
                    saved.push(SavedRoute {
                        moved_refs: existing && name != key,
                        key,
                        name,
                    });
                }
                Err(error) => {
                    routing.model.validation_error = Some(error);
                    return None;
                }
            }
        }
        if edits.is_empty() {
            return None;
        }
        routing.model.validation_error = None;
        Some(ModalSave {
            command: ModalCommand::SaveRouting {
                profile: routing.bindings.profile().to_owned(),
                edits,
            },
            job: ModalJob::Routes(saved),
            expected_revision: routing.bindings.revision().clone(),
        })
    }

    fn save_role(&mut self) -> Option<ModalSave> {
        if self.roles_stale.is_some() || self.syncing() || self.needs_review() {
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

    pub(super) fn delete_route(&mut self, key: &str) -> Option<ModalSave> {
        if self.syncing() || self.needs_review() {
            return None;
        }
        let routing = self.routing.as_mut()?;
        if routing.model.route_is_unconfirmed(key) {
            return None;
        }
        if routing.model.route_is_new(key) {
            // Not saved: there is nothing in the file to delete.
            routing.model.discard_route(key);
            self.routing_ui.stop_editing(key);
            return None;
        }
        if routing.model.conflict.is_some() {
            return None;
        }
        routing.model.validation_error = None;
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
