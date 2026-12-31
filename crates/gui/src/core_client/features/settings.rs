//! Desktop feature of the `settings` area: the configuration as the core holds
//! it, the legacy settings modal (Providers, Routing, Agent roles) on top of it,
//! an editor for the whole document, and the reload that makes the running core
//! follow a save.
//!
//! The screen never writes a file. It sends commands that quote the revision
//! the draft was made from, so a save over a newer file is refused by the core
//! (`stale_revision`) and the draft is kept. *Saved* and *applied* are shown
//! apart: a save changes nothing a run already sent, and only
//! `reload_models` makes the requests that follow (of a running conversation
//! too) use it.
//!
//! As in the other areas an event only says something changed; the snapshot or
//! the operation is then asked for again, and so is every operation whose end
//! was not seen (after a reconnect, or when a reply was lost).
use std::collections::{BTreeMap, BTreeSet};

use super::auth::{self as auth_controller, AuthFeature};
use super::reshown::{Reshown, Shown};
use super::{Availability, Feature, FeatureContext, FeatureId, FeatureReply, Visibility};
use crate::model::provider_defaults::new_provider_defaults;
use crate::panes::provider_widgets::provider_kind_label;
pub use crate::panes::settings::SettingsTab;
use crate::theme::{
    icons,
    text::{medium, muted},
    tokens::*,
    widgets::{accessible, primary_button, soft_frame},
};
use workbench_protocol::{
    commands::{Command, CommandResult},
    errors::ErrorCode,
    events::UiEvent,
    handshake::Capability,
    ids::OperationId,
    namespaces::settings::{
        DeleteProvider, ProviderView, RefreshSettings, ReloadModels, SaveDocument, SaveProvider,
        SettingsCommand, SettingsEvent, SettingsOperationKind, SettingsOperationView,
        SettingsProblem, SettingsQuery, SettingsReply, SettingsResult, SettingsRevision,
        SettingsSnapshot,
    },
    operation::{CancelReason, OperationState},
    queries::{Query, QueryReply},
};

mod account_capabilities;
mod compaction;
mod config_file;
mod feature_options;
mod generated_routes;
mod initial_routing;
mod modal;
mod model_fetch;
mod model_shell;
mod onboarding;
mod openrouter;
mod provider_form;
mod provider_policy;
mod providers;
mod reorder;
mod request_limit;
mod resident_limit;
mod roles;
mod route_notice;
mod routing;
mod rows;
mod setup;
mod setup_diagnostics;
mod stop_rules;
use self::providers::{LoginAfterSave, ProviderAction};
use feature_options::FeatureOptions;
pub(in crate::core_client) use feature_options::{
    EscalationView, review_choices, review_mode_name, sandbox_level_note,
};
use modal::{Modal, ModalSave, ViewError, ViewRequest};
use model_fetch::Fetch;
use provider_form::{ApiFormat, CredentialMode, FormAction, FormKind, ProviderForm};
use provider_policy::Operation as ProviderOperation;

/// What a menu or a button elsewhere asks of the settings screens. It is applied by the
/// window (`apply_effect`); nothing of it is a protocol message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsIntent {
    /// Open Model Settings on a section, without touching the dock.
    ModelSettings(SettingsTab),
    /// Bring the Config file tab forward.
    ConfigFile,
    /// Open the Features modal.
    Features,
    SetupAssistant,
    /// Open the Settings assistant on a failure chosen in Usage.
    ChooseSetupFailure(workbench_protocol::namespaces::diagnostics::SetupFailureScope),
    ChooseNormalProject,
}

#[derive(Debug, Clone)]
enum Pending {
    /// `after_save`: it was asked after a provider save worked, so it holds that write.
    Snapshot {
        after_save: bool,
    },
    Operation(OperationId),
    Command(OperationId),
    /// The Features view shared by settings screens and the composer shield.
    FeatureView,
    /// The read of what a finished fetch of provider models found.
    ProviderModels(OperationId),
    /// The read of what a finished provider save did to the routes.
    RouteAppendReport(OperationId),
    InitialRoutingPreview(OperationId),
    /// The read of what a finished preparation of generated routes proposes.
    GeneratedRoutePreview(OperationId),
    SetupStart,
    SetupDiagnostics,
    SetupAvailability,
    SetupReview(workbench_protocol::ids::ThreadId),
    /// The view of one role profile the Routing and Agent roles screens edit.
    Bindings(ViewRequest),
}

/// The document being edited and what it was made from.
struct Draft {
    text: String,
    /// The text of the snapshot it started as; the draft is dirty when it differs.
    base_text: String,
    /// The revision quoted when it is saved.
    based_on: SettingsRevision,
}

struct PendingProviderSave {
    id: OperationId,
    serial: u64,
    name: String,
    observed_gone: bool,
    initial_routing: bool,
    /// The save stored a key under an account the core named: the credential status is read again.
    with_key: bool,
    /// The save took the sign-in the form held: the core words why it did or did not keep it.
    with_sign_in: bool,
}

/// A provider save that worked while the snapshot held may still be the one from before it.
/// Until a snapshot asked after the save is in, no provider form is made from that snapshot and
/// the saved form (if it is still open) is read-only; then the provider is opened from the
/// snapshot that arrived, whichever revision it is.
struct SavedWrite {
    /// The provider the save wrote.
    name: Option<String>,
    /// The form the save was made from, when it is still the open one.
    form: Option<u64>,
}

impl Draft {
    fn dirty(&self) -> bool {
        self.text != self.base_text
    }
}

pub struct SettingsFeature {
    setup: setup::SetupState,
    diagnostic_view: setup_diagnostics::DiagnosticView,
    next_tag: u64,
    pending: BTreeMap<u64, Pending>,
    snapshot: Option<SettingsSnapshot>,
    draft: Option<Draft>,
    /// The Config file text box: colours, completions and what they were made from.
    editor: config_file::editor::Editor,
    /// The operations this screen started, running or finished.
    operations: BTreeMap<OperationId, SettingsOperationView>,
    /// Operations whose end is to be asked for.
    to_check: BTreeSet<OperationId>,
    /// Operations the core no longer knows while their end was not seen (it
    /// restarted): their result is unknown, and they no longer keep the screen
    /// busy. The snapshot shows what they left in the file.
    lost: BTreeSet<OperationId>,
    /// The text each running whole-document save was sent with.
    saving: BTreeMap<OperationId, String>,
    status: String,
    stale: bool,
    snapshot_in_flight: bool,
    /// Why the last read of the snapshot failed. It is not asked for again until the person
    /// retries or something else makes the snapshot stale, and meanwhile the snapshot held is
    /// not current (see [`SettingsFeature::snapshot_current`]).
    snapshot_error: Option<String>,
    /// The provider form while one is open, and the save it is waiting on.
    form: Option<ProviderForm>,
    provider_saving: Option<PendingProviderSave>,
    /// The Max concurrent requests field of the selected provider the form cannot write back.
    limit_edit: Option<request_limit::LimitEdit>,
    /// The Max resident sessions field, shown in the form of each Agent SDK profile.
    resident_edit: Option<resident_limit::ResidentEdit>,
    /// A provider save that worked, until a snapshot asked after it arrives.
    saved_write: Option<SavedWrite>,
    form_serial: u64,
    /// The Features modal (its own draft, view and save).
    features: FeatureOptions,
    /// The workbench composer consumes live escalation settings without opening a modal.
    composer_shield: bool,
    /// The provider selected in the Providers list (the form edits it), when one is.
    selected: Option<String>,
    login_after_save: Option<LoginAfterSave>,
    /// The model fetch of the provider being edited, and the fetches whose result is to be read.
    fetch: Option<Fetch>,
    read_models: Vec<OperationId>,
    /// The reads of what the accounts of saved Codex providers are offered, by profile. They
    /// outlive the modal and a reconnect; whether one is shown is decided when it is drawn.
    accounts: account_capabilities::AccountProbes,
    /// The saved profiles whose model lists something drawn in the last frame offers from
    /// (the chat's model picker, the Routing rows), apart from the ACCOUNT card.
    capabilities_wanted: BTreeSet<String>,
    /// What the controller of the `auth` area holds: the credential of every provider.
    auth: AuthFeature,
    /// The Compaction section of Model Settings.
    compaction: compaction::CompactionSection,
    modal: Option<Modal>,
    modal_saves: BTreeMap<OperationId, (u64, ModalSave)>,
    /// Counts the modals closed, to tell the saves of the one open from an earlier one's.
    modal_epoch: u64,
    confirm_delete: Option<String>,
    /// A modal or provider save was refused as stale against the snapshot this screen holds.
    refresh_after_stale: bool,
    quiet_refreshes: BTreeSet<OperationId>,
    file_shown: Reshown,
    /// The file is to be read again because the Config file tab is looked at again.
    file_outdated: bool,
    /// The read that asked for. It says nothing and holds no button back.
    file_refresh: Option<OperationId>,
    /// The revision each running provider save or delete quoted.
    provider_quoted: BTreeMap<OperationId, SettingsRevision>,
    /// Closing was asked while edits were unsaved; the footer asks whether to discard them.
    confirm_close: bool,
    initial_routing: initial_routing::InitialRouting,
    read_initial_routing: Option<OperationId>,
    /// The first-run onboarding of this window session; a reconnect does not reset it.
    onboarding: onboarding::Onboarding,
    /// The provider quotas the footer holds, for the stop state under each provider of the list.
    /// Set before each draw from the diagnostics feature; it is not asked for here.
    quota_profiles: Vec<workbench_protocol::namespaces::diagnostics::ProviderQuota>,
    /// What provider saves did to the routes; it outlives the modal and a reconnect.
    route_notices: route_notice::RouteNotices,
}

#[cfg(test)]
impl SettingsFeature {
    /// A screen whose Config file tab was looked at before, for a test that is not about the read
    /// its first drawing makes.
    pub(super) fn file_read() -> Self {
        Self {
            file_shown: Reshown::drawn(),
            ..Self::default()
        }
    }
}

impl Default for SettingsFeature {
    fn default() -> Self {
        Self {
            next_tag: 0,
            setup: Default::default(),
            diagnostic_view: Default::default(),
            pending: BTreeMap::new(),
            snapshot: None,
            draft: None,
            editor: Default::default(),
            operations: BTreeMap::new(),
            to_check: BTreeSet::new(),
            lost: BTreeSet::new(),
            saving: BTreeMap::new(),
            status: String::new(),
            stale: true,
            snapshot_in_flight: false,
            snapshot_error: None,
            form: None,
            provider_saving: None,
            limit_edit: None,
            resident_edit: None,
            saved_write: None,
            form_serial: 0,
            features: FeatureOptions::default(),
            composer_shield: false,
            selected: None,
            login_after_save: None,
            fetch: None,
            accounts: BTreeMap::new(),
            capabilities_wanted: BTreeSet::new(),
            read_models: Vec::new(),
            auth: AuthFeature::default(),
            compaction: compaction::CompactionSection::default(),
            modal: None,
            modal_saves: BTreeMap::new(),
            modal_epoch: 0,
            confirm_delete: None,
            refresh_after_stale: false,
            quiet_refreshes: BTreeSet::new(),
            file_shown: Reshown::default(),
            file_outdated: false,
            file_refresh: None,
            provider_quoted: BTreeMap::new(),
            confirm_close: false,
            initial_routing: Default::default(),
            read_initial_routing: None,
            onboarding: Default::default(),
            quota_profiles: Vec::new(),
            route_notices: Default::default(),
        }
    }
}

impl SettingsFeature {
    pub(super) fn with_composer_shield() -> Self {
        Self {
            composer_shield: true,
            ..Self::default()
        }
    }

    /// The quotas the footer holds, for the stop state of the provider list.
    pub(super) fn set_quota_profiles(
        &mut self,
        profiles: &[workbench_protocol::namespaces::diagnostics::ProviderQuota],
    ) {
        if self.quota_profiles != profiles {
            self.quota_profiles = profiles.to_vec();
        }
    }

    #[cfg(test)]
    pub(in crate::core_client) fn quota_profiles(
        &self,
    ) -> &[workbench_protocol::namespaces::diagnostics::ProviderQuota] {
        &self.quota_profiles
    }
}

#[cfg(test)]
impl SettingsFeature {
    /// A feature whose credential controller reads the time from `now`.
    pub(in crate::core_client::features) fn with_clock(now: fn() -> u64) -> Self {
        Self {
            auth: AuthFeature::with_clock(now),
            ..Self::file_read()
        }
    }
}

fn new_operation() -> OperationId {
    OperationId::new(format!("gui-settings-{}", uuid::Uuid::new_v4())).expect("a uuid fits")
}

fn problem_label(problem: SettingsProblem) -> &'static str {
    match problem {
        SettingsProblem::Unreadable => "The settings file cannot be read.",
        SettingsProblem::InvalidConfig => "The settings file is not a valid configuration.",
        SettingsProblem::DocumentTooLarge => "The settings file is too large to edit here.",
    }
}

const STALE_REREAD: &str =
    "The settings were changed elsewhere. Reading them again; your edits are kept.";

/// What the Config file tab says while its unsaved text was written over another version.
const STALE_TEXT: &str = "The settings were changed elsewhere. Your edits are kept but cannot be saved over the new version: copy what you need, then discard them to load it.";

fn failure_label(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::StaleRevision => "The settings were changed elsewhere. Nothing was saved.",
        ErrorCode::PermissionDenied => "The settings were not saved: this change is not permitted.",
        ErrorCode::InvalidRequest => "The settings could not be saved (they are not valid).",
        ErrorCode::StorageUnavailable => "The settings file cannot be written.",
        _ => "The operation failed.",
    }
}

fn failed_text(code: ErrorCode, message: Option<&str>) -> String {
    match message {
        Some(message) if code != ErrorCode::StaleRevision => {
            format!("{} {message}", failure_label(code))
        }
        _ => failure_label(code).to_owned(),
    }
}

fn cancelled_text(reason: CancelReason) -> &'static str {
    match reason {
        CancelReason::Requested => "The operation was cancelled.",
        CancelReason::Restart | CancelReason::Shutdown => {
            "The operation did not run because of a restart or shutdown."
        }
    }
}

/// Why an operation that ended did not succeed (`None`: it succeeded).
fn operation_failure(state: &OperationState, message: Option<&str>) -> Option<String> {
    match state {
        OperationState::Failed { code } => Some(failed_text(*code, message)),
        OperationState::Cancelled { reason } => Some(cancelled_text(*reason).to_owned()),
        OperationState::Ready | OperationState::Pending => None,
    }
}

/// What a save says when its file was written but applying it to the running core failed; the
/// core's reason goes between the two.
const UNAPPLIED_PREFIX: &str = "Saved, but applying it to the running core failed:";
const UNAPPLIED_SUFFIX: &str = "Fix the cause and save again, or press Try again.";

/// The revision a settings operation wrote: its own on `Ready`, and the one a failed save names
/// when the file was written and only applying it failed. A stale read-back (another process
/// wrote the file) is not this save's write, so it names none.
fn written_revision(view: &SettingsOperationView) -> Option<&SettingsRevision> {
    match view.operation.state {
        OperationState::Ready => view.revision.as_ref(),
        OperationState::Failed { code } if code != ErrorCode::StaleRevision => {
            view.revision.as_ref()
        }
        _ => None,
    }
}

fn applied_label(snapshot: &SettingsSnapshot, busy: bool) -> String {
    // Unknown (an apply failed part-way) is not "applied", whatever the
    // saved file looks like: the models may be a mixture.
    if snapshot.applied_revision.is_none() {
        match &snapshot.apply_failure {
            Some(reason) => {
                format!("Applying the saved settings to the running core failed: {reason}")
            }
            None => "The applied state is unknown.".to_owned(),
        }
    } else if snapshot.pending_apply() {
        if busy {
            "Applying the saved settings to the running core…".to_owned()
        } else {
            "The saved file is not applied to the running core: it changed outside Model Settings. Save a change or restart the core to apply it.".to_owned()
        }
    } else {
        "Saved settings are applied.".to_owned()
    }
}

impl SettingsFeature {
    fn tag(&mut self, pending: Pending) -> u64 {
        self.next_tag += 1;
        self.pending.insert(self.next_tag, pending);
        self.next_tag
    }

    /// Whether a save or reload is running. A model fetch waits on a provider, not on the file,
    /// so it does not hold the screen.
    fn running(&self) -> bool {
        self.operations.iter().any(|(id, view)| {
            !view.operation.state.is_final()
                && !self.lost.contains(id)
                && self.file_refresh.as_ref() != Some(id)
                && view.kind != SettingsOperationKind::FetchProviderModels
        })
    }

    /// Opens the settings modal on `tab`, or shows `tab` in the open one. A running save keeps
    /// an open modal where it is.
    pub fn open_modal(&mut self, tab: SettingsTab) {
        let running = self.running();
        match &mut self.modal {
            Some(_) if running => {}
            Some(modal) => modal.select(tab),
            None => self.modal = Some(Modal::new(tab)),
        }
        self.features.changed_elsewhere();
        if tab == SettingsTab::Providers {
            self.auth.distrust();
        }
    }

    /// Whether the open modal is where a profile's view is read for.
    fn modal_open_for_bindings(&self) -> bool {
        self.modal.is_some()
    }

    fn modal_save_pending(&self) -> bool {
        self.modal_saves
            .values()
            .any(|(epoch, _)| *epoch == self.modal_epoch)
    }

    pub fn modal_tab(&self) -> Option<SettingsTab> {
        self.modal.as_ref().map(|modal| modal.tab)
    }

    fn close_modal(&mut self) {
        self.setup.open = false;
        self.initial_routing = Default::default();
        self.read_initial_routing = None;
        self.modal = None;
        // What the closed modal asked or saved is not an answer for the one opened next.
        self.modal_epoch += 1;
        self.pending
            .retain(|_, pending| !matches!(pending, Pending::Bindings(_)));
        self.form = None;
        self.selected = None;
        self.login_after_save = None;
        self.fetch = None;
        self.auth.cancel_confirm();
        self.confirm_delete = None;
        self.confirm_close = false;
        self.limit_edit = None;
        self.resident_edit = None;
        // Typed and not saved in Compaction is dropped with the modal: the next one is made from
        // the saved values. A save still running keeps the draft its answer is for.
        self.compaction_close();
    }

    /// Whether closing the modal would drop something typed and not saved: a Routing or Agent
    /// Roles draft, or a provider form that differs from what it was opened as.
    fn modal_dirty(&self) -> bool {
        self.modal.as_ref().is_some_and(Modal::dirty)
            || self.compaction_dirty()
            || !self
                .provider_decision(
                    &self.provider_state(self.snapshot.as_ref()),
                    ProviderOperation::CloseWithoutConfirmation,
                    self.form.as_ref(),
                )
                .allowed()
    }

    /// The × icon, Esc or the backdrop: closes at once, or asks first when edits are unsaved. A
    /// second request while it asks keeps the edits.
    fn request_close(&mut self) {
        if self.confirm_close {
            self.confirm_close = false;
        } else if self.modal_dirty() {
            self.confirm_close = true;
        } else {
            self.close_modal();
        }
    }

    /// The core answers `not_found` for an operation whose end was not seen.
    /// The save may or may not have been written: the busy state is cleared,
    /// the draft is kept as it is, and the snapshot is read again (a draft
    /// made from a revision the file has left is then offered a re-read, not
    /// replaced).
    fn operation_lost(&mut self, id: &OperationId, asked_failure: Option<&str>) {
        if !self.operations.contains_key(id) {
            return;
        }
        self.lost.insert(id.clone());
        self.close_initial_operation(
            id,
            "The routing operation result is unknown. Check the saved settings.".into(),
        );
        self.feature_save_dropped(
            id,
            Some("The result of the save could not be confirmed (the core may have restarted). Check what was saved.".into()),
        );
        self.saving.remove(id);
        self.refresh_forgotten(id);
        self.finish_request_limit_save(id, false);
        self.finish_resident_limit_save(id, false);
        self.provider_quoted.remove(id);
        if let Some((epoch, save)) = self.modal_saves.remove(id)
            && epoch == self.modal_epoch
            && let Some(modal) = &mut self.modal
        {
            modal.save_lost(save.job);
        }
        if let Some(modal) = &mut self.modal {
            modal.generation_ended(
                id,
                Some("The result is unknown (the core may have restarted).".into()),
            );
            modal.refresh_ended(
                id,
                Some(match asked_failure {
                    Some(error) => {
                        format!("The result of the re-read could not be asked for: {error}")
                    }
                    None => "The result of the re-read could not be confirmed (the core may have restarted).".into(),
                }),
            );
        }
        self.drop_login_after(id);
        self.fetch_lost(
            id,
            "The result of the fetch could not be confirmed. Fetch again.",
        );
        self.finish_provider_save(id, false, None);
        self.stale = true;
        self.status =
            "The result of the operation could not be confirmed (the core may have restarted). Check what was saved; your edits are kept."
                .into();
    }

    /// A whole-document save was written: the draft is dropped only when it is
    /// what was sent. Text typed since stays as the draft, now measured
    /// against what was saved.
    fn saved_document(&mut self, id: &OperationId, saved: Option<SettingsRevision>) {
        let Some(sent) = self.saving.remove(id) else {
            return;
        };
        match (&mut self.draft, saved) {
            (Some(draft), Some(revision)) if draft.text != sent => {
                draft.base_text = sent;
                draft.based_on = revision;
            }
            (Some(draft), None) if draft.text != sent => {
                // The revision is not known: the draft cannot be saved over
                // the file it was made from, and is kept to be copied.
                draft.base_text = sent;
            }
            _ => self.draft = None,
        }
    }

    /// Record what the core says of an operation of this screen.
    fn operation_update(&mut self, view: SettingsOperationView) {
        let id = view.operation.operation_id.clone();
        let Some(known) = self.operations.get(&id) else {
            return;
        };
        // Do not let a late Pending restart an ended operation, or a duplicate
        // binding Ready (command reply + event) replace its confirmation notice.
        if known.operation.state.is_final()
            && (!view.operation.state.is_final()
                || matches!(
                    known.kind,
                    SettingsOperationKind::SaveRouting
                        | SettingsOperationKind::DeleteRoute
                        | SettingsOperationKind::SaveRoleBinding
                        | SettingsOperationKind::CreateRoleProfile
                        | SettingsOperationKind::DeleteRoleProfile
                        | SettingsOperationKind::PrepareInitialRouting
                        | SettingsOperationKind::ResolveInitialRouting
                        | SettingsOperationKind::PrepareGeneratedRoutes
                        | SettingsOperationKind::AddGeneratedRoutes
                ))
        {
            return;
        }
        let first_end = view.operation.state.is_final() && !known.operation.state.is_final();
        let state = view.operation.state;
        let kind = view.kind;
        let message = view.message.clone();
        let revision = view.revision.clone();
        // Saved is not the same as applied: a save the core wrote but could not apply is kept as
        // saved (its draft is the file), and says so.
        let wrote = written_revision(&view).cloned();
        let unapplied = matches!(state, OperationState::Failed { .. })
            && wrote.is_some()
            && kind != SettingsOperationKind::SaveResidentSessionLimit;
        let saved = state == OperationState::Ready || unapplied;
        if first_end && kind == SettingsOperationKind::SaveProvider {
            self.route_notices.ended(&id, view.route_append);
        }
        self.operations.insert(id.clone(), view);
        self.lost.remove(&id);
        if kind == SettingsOperationKind::SaveFeatureSettings {
            if state.is_final() {
                self.feature_save_ended(&id, state, message);
            }
            return;
        }
        if kind == SettingsOperationKind::FetchProviderModels {
            self.fetch_ended(&id, state, message);
            return;
        }
        if matches!(
            kind,
            SettingsOperationKind::PrepareInitialRouting
                | SettingsOperationKind::ResolveInitialRouting
        ) {
            self.initial_operation_ended(&id, state, revision, message.as_deref());
            return;
        }
        if kind == SettingsOperationKind::PrepareGeneratedRoutes {
            if state.is_final()
                && let Some(modal) = &mut self.modal
            {
                modal.generation_ended(&id, operation_failure(&state, message.as_deref()));
            }
            return;
        }
        if state.is_final() && !saved {
            self.saving.remove(&id);
        }
        let quiet_refresh = state.is_final() && self.refresh_forgotten(&id);
        let provider_quoted = if state.is_final() {
            self.provider_quoted.remove(&id)
        } else {
            None
        };
        let modal_save = if state.is_final() {
            self.modal_saves.remove(&id)
        } else {
            None
        };
        // A save of a modal that was closed since belongs to no screen: its notice is shown,
        // and it changes nothing of the modal that was opened after it.
        let current_save = modal_save
            .as_ref()
            .filter(|(epoch, _)| *epoch == self.modal_epoch)
            .map(|(_, save)| save.clone());
        let modal_save = modal_save.map(|(_, save)| save);
        let mut sign_in_save = false;
        if state.is_final()
            && let Some(modal) = &mut self.modal
        {
            modal.refresh_ended(&id, operation_failure(&state, message.as_deref()));
        }
        if state.is_final() {
            sign_in_save = self
                .provider_saving
                .as_ref()
                .is_some_and(|save| save.id == id && save.with_sign_in);
            self.finish_provider_save(&id, saved, wrote.clone());
            self.finish_request_limit_save(&id, saved);
            self.finish_resident_limit_save(&id, revision.is_some());
        }
        match state {
            OperationState::Pending => {}
            OperationState::Ready => {
                self.status = match (kind, &modal_save) {
                    (SettingsOperationKind::ReloadModels, _) => {
                        "Models reloaded. Requests from now on use them (what was already sent does not change).".into()
                    }
                    (SettingsOperationKind::Refresh, _) if quiet_refresh => {
                        std::mem::take(&mut self.status)
                    }
                    (SettingsOperationKind::Refresh, _) => String::new(),
                    (SettingsOperationKind::SaveResidentSessionLimit, None) => {
                        "Session limit saved and applied to the running core.".into()
                    }
                    (_, Some(_)) if current_save.is_some() => String::new(),
                    (_, Some(save)) => save.job.notice(),
                    (
                        SettingsOperationKind::SaveProvider
                        | SettingsOperationKind::SaveProviderRequestLimit
                        | SettingsOperationKind::DeleteProvider,
                        None,
                    ) if sign_in_save && message.is_some() => {
                        // The save worked but the core could not keep the sign-in: it says so.
                        let said = message.clone().unwrap_or_default();
                        self.auth.say(&said);
                        said
                    }
                    (
                        SettingsOperationKind::SaveProvider
                        | SettingsOperationKind::SaveProviderRequestLimit
                        | SettingsOperationKind::DeleteProvider,
                        None,
                    ) => "Provider settings saved and applied to the running core.".into(),
                    _ => "Saved. The model settings are applied to the running core.".into(),
                };
                if kind == SettingsOperationKind::SaveDocument {
                    self.saved_document(&id, revision.clone());
                }
                // The core reads the providers again before an account action is offered: what
                // the card asks about must be what the core would delete.
                if matches!(
                    kind,
                    SettingsOperationKind::SaveProvider
                        | SettingsOperationKind::DeleteProvider
                        | SettingsOperationKind::SaveDocument
                ) {
                    self.auth.distrust();
                }
                if let (Some(save), Some(modal)) = (&current_save, &mut self.modal) {
                    modal.saved(&save.job, revision.clone(), None);
                }
                self.stale = true;
            }
            OperationState::Failed { .. } if unapplied => {
                // The file holds the save; only applying it to the running core failed. The
                // draft is the file, the footer offers Try again, and nothing says "applied".
                let said = message.as_deref().unwrap_or_default();
                self.status = format!("{UNAPPLIED_PREFIX} {said} {UNAPPLIED_SUFFIX}");
                if kind == SettingsOperationKind::SaveDocument {
                    self.saved_document(&id, wrote.clone());
                }
                if matches!(
                    kind,
                    SettingsOperationKind::SaveProvider
                        | SettingsOperationKind::DeleteProvider
                        | SettingsOperationKind::SaveDocument
                ) {
                    self.auth.distrust();
                }
                if let (Some(save), Some(modal)) = (&current_save, &mut self.modal) {
                    modal.saved(&save.job, wrote.clone(), Some(self.status.clone()));
                }
                self.stale = true;
            }
            OperationState::Failed { code } => {
                self.status = match message.as_deref() {
                    // The file holds the limit; only applying it failed, and a reload retries.
                    _ if kind == SettingsOperationKind::SaveResidentSessionLimit
                        && revision.is_some() =>
                    {
                        let why = message.as_deref().unwrap_or_default();
                        format!(
                            "The session limit was saved, but applying it failed: {why} Press Try again to retry."
                        )
                    }
                    // The core words why it does not keep the sign-in the save named.
                    Some(said) if sign_in_save && code != ErrorCode::StaleRevision => {
                        said.to_owned()
                    }
                    _ => failed_text(code, message.as_deref()),
                };
                if code == ErrorCode::StaleRevision
                    && let (Some(save), Some(modal)) = (&current_save, &mut self.modal)
                {
                    modal.stale(save);
                }
                // The core keeps its cached snapshot until it re-reads the file.
                let quoted = modal_save
                    .as_ref()
                    .map(|save| save.expected_revision.clone())
                    .or(provider_quoted)
                    .or_else(|| {
                        self.draft
                            .as_ref()
                            .filter(|_| kind == SettingsOperationKind::SaveDocument)
                            .map(|draft| draft.based_on.clone())
                    });
                if code == ErrorCode::StaleRevision
                    && let Some(quoted) = quoted
                    && self
                        .snapshot
                        .as_ref()
                        .is_none_or(|snapshot| snapshot.revision == quoted)
                {
                    self.refresh_after_stale = true;
                    self.status = STALE_REREAD.into();
                }
                self.stale = true;
            }
            OperationState::Cancelled { reason } => {
                self.status = cancelled_text(reason).into();
            }
        }
    }

    /// Whether the saved provider waits for the snapshot that holds the write.
    fn waiting_for_saved_write(&self) -> bool {
        self.saved_write.is_some()
    }

    /// Whether the snapshot held is the latest one asked for: no read is due or running, and the
    /// last one did not fail. `stale` alone only says that a read is due.
    fn snapshot_current(&self) -> bool {
        !self.stale && !self.snapshot_in_flight && self.snapshot_error.is_none()
    }

    fn snapshot_arrived(&mut self, snapshot: SettingsSnapshot, after_save: bool) {
        // Only a snapshot asked after the save holds the write; one asked before it may arrive
        // late and still be the one from before.
        if after_save && let Some(written) = self.saved_write.take() {
            if self
                .form
                .as_ref()
                .is_some_and(|form| Some(form.serial) == written.form)
            {
                self.form = None;
            }
            if self.modal.is_some() && self.form.is_none() && self.selected.is_none() {
                self.selected = written.name;
            }
        }
        let reload = match &self.draft {
            None => true,
            Some(draft) => !draft.dirty() && draft.based_on != snapshot.revision,
        };
        if reload {
            self.draft = Some(Draft {
                text: snapshot.document.clone(),
                base_text: snapshot.document.clone(),
                based_on: snapshot.revision.clone(),
            });
        } else if let Some(draft) = &self.draft
            && draft.based_on != snapshot.revision
        {
            self.status = STALE_TEXT.into();
        }
        if let Some(modal) = &mut self.modal {
            modal.follow(&snapshot);
        }
        // A Codex provider's credential reference changed elsewhere while the credential status
        // still names the old one: the core is asked to read the providers again, and until
        // then the ACCOUNT of that provider is not settled (`credential_of` compares both).
        // A status being read for the old reference when the new snapshot arrives (its refresh
        // asked before the change) would settle on the old one: a change of the reference since
        // the snapshot held drops that read too, whatever order the replies come in.
        let held = self.snapshot.as_ref();
        if snapshot.providers.iter().any(|view| {
            view.kind == workbench_protocol::namespaces::settings::ProviderKind::OpenaiCodex
                && (self.auth.storage_moved(&view.name, &view.credential)
                    || held.is_some_and(|held| {
                        held.providers
                            .iter()
                            .any(|old| old.name == view.name && old.credential != view.credential)
                    }))
        }) {
            self.auth.distrust();
        }
        self.ensure_selection(Some(&snapshot), true);
        self.snapshot = Some(snapshot);
        self.onboarding_snapshot_arrived();
    }

    fn send(&mut self, ctx: &mut FeatureContext<'_>, command: SettingsCommand) {
        let id = command.operation_id().clone();
        let kind = command.kind();
        match &command {
            SettingsCommand::SaveProvider(save) => {
                self.provider_quoted
                    .insert(id.clone(), save.expected_revision.clone());
                self.route_notices.sent(id.clone(), save.provider.name());
            }
            SettingsCommand::DeleteProvider(delete) => {
                self.provider_quoted
                    .insert(id.clone(), delete.expected_revision.clone());
            }
            SettingsCommand::SaveProviderRequestLimit(save) => {
                self.provider_quoted
                    .insert(id.clone(), save.expected_revision.clone());
            }
            SettingsCommand::SaveResidentSessionLimit(save) => {
                self.provider_quoted
                    .insert(id.clone(), save.expected_revision.clone());
            }
            _ => {}
        }
        self.operations.insert(
            id.clone(),
            SettingsOperationView {
                operation: workbench_protocol::operation::OperationView {
                    operation_id: id.clone(),
                    state: OperationState::Pending,
                    revision: workbench_protocol::wire::Revision(0),
                    result: None,
                },
                kind,
                revision: None,
                message: None,
                route_append: None,
            },
        );
        let tag = self.tag(Pending::Command(id));
        ctx.command(tag, Command::Settings(command));
    }

    /// Has the core read the settings file again without saying so: what changed arrives as a
    /// snapshot, and no edit is dropped for it.
    fn refresh_quietly(&mut self, ctx: &mut FeatureContext<'_>) -> OperationId {
        let operation_id = new_operation();
        self.quiet_refreshes.insert(operation_id.clone());
        self.send(
            ctx,
            SettingsCommand::RefreshSettings(RefreshSettings {
                operation_id: operation_id.clone(),
            }),
        );
        operation_id
    }

    /// Nothing waits for the read `id` any more; whether it was a quiet one.
    fn refresh_forgotten(&mut self, id: &OperationId) -> bool {
        self.file_refresh.take_if(|refresh| refresh == id);
        self.quiet_refreshes.remove(id)
    }

    fn send_document(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        expected_revision: SettingsRevision,
        text: String,
    ) -> OperationId {
        let operation_id = new_operation();
        self.send(
            ctx,
            SettingsCommand::SaveDocument(SaveDocument {
                operation_id: operation_id.clone(),
                expected_revision,
                text,
            }),
        );
        operation_id
    }

    /// The failed read of the snapshot, with the button that asks for it again.
    fn snapshot_failure(&mut self, ui: &mut egui::Ui) {
        let Some(error) = &self.snapshot_error else {
            return;
        };
        ui.colored_label(palette().WARNING_FG, error);
        if ui.button("Retry reading settings").clicked() {
            self.stale = true;
            ui.ctx().request_repaint();
        }
    }

    fn reload_models(&mut self, ctx: &mut FeatureContext<'_>) {
        let operation_id = new_operation();
        self.send(
            ctx,
            SettingsCommand::ReloadModels(ReloadModels { operation_id }),
        );
    }
}

impl Feature for SettingsFeature {
    fn id(&self) -> FeatureId {
        FeatureId::Settings
    }

    fn title(&self) -> &'static str {
        "Config file"
    }

    fn availability(&self) -> Availability {
        Availability::Implemented {
            required: &[Capability::Commands, Capability::Queries],
        }
    }

    fn reset(&mut self) {
        self.auth.reset();
        self.setup.reset_connection();
        self.diagnostic_view.connection_reset();
        self.initial_routing = Default::default();
        self.read_initial_routing = None;
        if let Some(save) = &mut self.provider_saving {
            save.initial_routing = false;
        }
        // A save whose end the reconnect may have hidden starts no sign-in.
        if self
            .login_after_save
            .as_ref()
            .is_some_and(|login| !login.saved())
        {
            self.login_after_save = None;
        }
        self.snapshot = None;
        self.snapshot_in_flight = false;
        self.snapshot_error = None;
        self.stale = true;
        self.read_models.clear();
        self.route_notices.reconnected();
        self.account_reset();
        if let Some(fetch) = &mut self.fetch {
            fetch.phase = model_fetch::FetchPhase::Failed(
                "The connection to the core was reset. Fetch again.".into(),
            );
        }
        // What was asked before the snapshot is answered, if at all, by a reply
        // that is no longer wanted; the operations are asked for again.
        self.pending
            .retain(|_, pending| matches!(pending, Pending::Command(_)));
        if let Some(modal) = &mut self.modal {
            modal.view_lost();
        }
        self.features.reset();
        for (id, view) in &self.operations {
            if !view.operation.state.is_final() && !self.lost.contains(id) {
                self.to_check.insert(id.clone());
            }
        }
    }

    fn listens_to(&self, namespace: &str) -> bool {
        matches!(namespace, "settings" | "auth" | "conversation")
    }

    fn disconnected(&mut self) {
        self.auth.cloud_disconnected();
    }

    fn event(&mut self, event: &UiEvent) {
        match event {
            UiEvent::Conversation(
                workbench_protocol::conversation::ConversationEvent::SetupReviewReady { review },
            ) => {
                self.setup.review_notice = Some(review.thread.clone());
            }
            UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged { .. }) => {
                self.stale = true;
                self.features.changed_elsewhere();
            }
            UiEvent::Settings(SettingsEvent::SettingsOperationCompleted { operation }) => {
                // A save can re-apply already persisted settings without changing the file
                // revision. Other clients still need to re-read the running projection.
                if operation.kind == SettingsOperationKind::SaveFeatureSettings
                    && operation.operation.state == OperationState::Ready
                    && !self
                        .operations
                        .contains_key(&operation.operation.operation_id)
                {
                    self.features.changed_elsewhere();
                }
                self.operation_update(operation.clone());
            }
            UiEvent::Auth(_) => self.auth.event(event),
            _ => {}
        }
    }

    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        if tag >= auth_controller::TAG_BASE {
            self.auth.reply(tag, reply);
            return;
        }
        let Some(pending) = self.pending.remove(&tag) else {
            return;
        };
        match (pending, reply) {
            (Pending::SetupDiagnostics, FeatureReply::Query(result)) => {
                self.setup_diagnostic_reply(tag, result)
            }
            (Pending::SetupStart, FeatureReply::Command(result)) => self.setup_started(result),
            (Pending::SetupAvailability, FeatureReply::Query(result)) => {
                self.setup_availability(result)
            }
            (Pending::SetupReview(thread), FeatureReply::Query(result)) => {
                self.setup_review(thread, result)
            }
            (Pending::Snapshot { after_save }, FeatureReply::Query(result)) => {
                self.snapshot_in_flight = false;
                match result {
                    Ok(QueryReply::Settings(SettingsReply::Settings(snapshot))) => {
                        self.snapshot_arrived(*snapshot, after_save);
                    }
                    Ok(_) => {}
                    Err(error) => self.snapshot_error = Some(error.message),
                }
            }
            (Pending::FeatureView, FeatureReply::Query(result)) => self.features_reply(result),
            (Pending::Bindings(request), FeatureReply::Query(result)) => {
                let result = match result {
                    Ok(QueryReply::Settings(SettingsReply::BindingSettings(view))) => Ok(*view),
                    Ok(_) => Err(ViewError {
                        code: None,
                        message: "The core answered with something else.".to_owned(),
                    }),
                    Err(error) => Err(ViewError {
                        code: error.code,
                        message: error.message,
                    }),
                };
                let save_pending = self.modal_save_pending();
                if let Some(modal) = &mut self.modal
                    && let Some(notice) = modal.view_arrived(&request, result, save_pending)
                {
                    self.status = notice;
                }
            }
            (Pending::Operation(id), FeatureReply::Query(result)) => match result {
                Ok(QueryReply::Settings(SettingsReply::Operation(view))) => {
                    self.operation_update(view);
                }
                Ok(_) => {}
                Err(error) if error.code == Some(ErrorCode::NotFound) => {
                    self.operation_lost(&id, None)
                }
                Err(error) => {
                    // Nothing asks for this operation again, so it is not left holding the
                    // modal busy until a reconnect.
                    self.operation_lost(&id, Some(&error.message));
                    self.status = format!("{} {}", self.status, error.message);
                }
            },
            (Pending::ProviderModels(id), FeatureReply::Query(result)) => {
                let found = match result {
                    Ok(QueryReply::Settings(SettingsReply::ProviderModels(found))) => Ok(found),
                    Ok(_) => Err("The core answered with something else.".to_owned()),
                    Err(error) => Err(error.message),
                };
                self.fetch_read(&id, found);
            }
            (Pending::RouteAppendReport(id), FeatureReply::Query(result)) => {
                let report = match result {
                    Ok(QueryReply::Settings(SettingsReply::RouteAppendReport(report))) => {
                        Some(*report)
                    }
                    _ => None,
                };
                self.route_notices.report_arrived(&id, report);
            }
            (Pending::GeneratedRoutePreview(id), FeatureReply::Query(result)) => {
                let found = match result {
                    Ok(QueryReply::Settings(SettingsReply::GeneratedRoutePreview(found))) => {
                        Ok(*found)
                    }
                    Ok(_) => Err("The core answered with something else.".to_owned()),
                    Err(error) => Err(error.message),
                };
                if let Some(modal) = &mut self.modal {
                    modal.generation_arrived(&id, found);
                }
            }
            (Pending::InitialRoutingPreview(id), FeatureReply::Query(result)) => {
                let found = match result {
                    Ok(QueryReply::Settings(SettingsReply::InitialRoutingPreview(found))) => {
                        Ok(found)
                    }
                    Ok(_) => Err("The core answered with something else.".to_owned()),
                    Err(error) => Err(error.message),
                };
                self.initial_preview_arrived(&id, found);
            }
            (Pending::Command(id), FeatureReply::Command(result)) => match result {
                Ok(reply) => {
                    if let Some(CommandResult::Settings(SettingsResult::Operation(view))) =
                        reply.result.map(|boxed| *boxed)
                    {
                        self.operation_update(view);
                    }
                }
                Err(error) => {
                    self.status = error.message.clone();
                    if !error.outcome_unknown {
                        self.fetch_lost(&id, &error.message);
                    }
                    // A save whose end is not known starts no sign-in, whatever it turns out to be.
                    self.drop_login_after(&id);
                    if error.outcome_unknown {
                        // The command may have been applied: its operation is
                        // asked for, not sent again.
                        self.to_check.insert(id);
                    } else {
                        self.close_initial_operation(&id, error.message.clone());
                        self.feature_save_dropped(&id, Some(error.message.clone()));
                        self.operations.remove(&id);
                        self.route_notices.forget(&id);
                        self.saving.remove(&id);
                        self.refresh_forgotten(&id);
                        self.provider_quoted.remove(&id);
                        self.modal_saves.remove(&id);
                        if let Some(modal) = &mut self.modal {
                            modal.generation_ended(&id, Some(error.message.clone()));
                            modal.refresh_ended(&id, Some(error.message.clone()));
                        }
                        self.finish_provider_save(&id, false, None);
                        self.finish_request_limit_save(&id, false);
                        self.finish_resident_limit_save(&id, false);
                    }
                }
            },
            _ => {}
        }
    }

    fn maintain(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility) {
        if !visibility.available {
            return;
        }
        // Synchronize the auth projection independently of the form, just like the settings
        // snapshot below. This does not use a draft name or authorize a credential action.
        // Whatever offers a model list's values needs the credential settled as the ACCOUNT
        // card does, so it reads the status too.
        if self.modal_tab() == Some(SettingsTab::Routing)
            && let Some(snapshot) = &self.snapshot
        {
            let codex: Vec<String> = snapshot
                .providers
                .iter()
                .filter(|view| {
                    view.kind == workbench_protocol::namespaces::settings::ProviderKind::OpenaiCodex
                })
                .map(|view| view.name.clone())
                .collect();
            self.capabilities_wanted.extend(codex);
        }
        let wanted = !self.capabilities_wanted.is_empty();
        // What the reads below are due for stays (a stale snapshot, a model list, an operation to
        // look up, the account probes wanted) and is read once the cut is replaced; the person's
        // own steps (a login after a save, a diagnostic view asked for) are not held here.
        let held = ctx.reads_held();
        if !held {
            self.auth.maintain(
                ctx,
                self.modal_tab() == Some(SettingsTab::Providers) || wanted,
                !(self.setup.open && self.setup.from_failure),
            );
            let shown = self.features_open();
            self.auth.cloud_maintain(ctx, shown);
        }
        self.start_login_after_save(ctx);
        self.sync_draft_sign_in(ctx);
        if !held {
            self.maintain_setup(ctx);
        }
        self.maintain_setup_diagnostics(ctx);
        if held {
            return;
        }
        for id in std::mem::take(&mut self.read_models) {
            let tag = self.tag(Pending::ProviderModels(id.clone()));
            ctx.query(
                tag,
                Query::Settings(SettingsQuery::GetProviderModels { operation_id: id }),
            );
        }
        if let Some(operation_id) = self.modal.as_mut().and_then(Modal::take_generation_read) {
            let tag = self.tag(Pending::GeneratedRoutePreview(operation_id.clone()));
            ctx.query(
                tag,
                Query::Settings(SettingsQuery::GetGeneratedRoutePreview { operation_id }),
            );
        }
        if let Some(operation_id) = self.route_notices.take_read() {
            let tag = self.tag(Pending::RouteAppendReport(operation_id.clone()));
            ctx.query(
                tag,
                Query::Settings(SettingsQuery::GetRouteAppendReport { operation_id }),
            );
        }
        if let Some(operation_id) = self.read_initial_routing.take() {
            let tag = self.tag(Pending::InitialRoutingPreview(operation_id.clone()));
            ctx.query(
                tag,
                Query::Settings(SettingsQuery::GetInitialRoutingPreview { operation_id }),
            );
        }
        // The snapshot is read for whatever shows it: the Config file tab, or the Model Settings
        // modal over any tab. What was started is looked up whether or not anything shows it.
        let shown = visibility.is_visible()
            || self.modal.is_some()
            || wanted
            || self.onboarding_reads_snapshot();
        if shown && self.stale && !self.snapshot_in_flight {
            self.stale = false;
            self.snapshot_in_flight = true;
            self.snapshot_error = None;
            let after_save = self.waiting_for_saved_write();
            let tag = self.tag(Pending::Snapshot { after_save });
            ctx.query(tag, Query::Settings(SettingsQuery::GetSettingsSnapshot {}));
        }
        self.request_wanted_capabilities(ctx);
        if std::mem::take(&mut self.refresh_after_stale) {
            self.file_outdated = false;
            self.refresh_quietly(ctx);
        } else if self.file_refresh.is_none() && std::mem::take(&mut self.file_outdated) {
            self.file_refresh = Some(self.refresh_quietly(ctx));
        }
        for id in std::mem::take(&mut self.to_check) {
            let tag = self.tag(Pending::Operation(id.clone()));
            ctx.query(
                tag,
                Query::Settings(SettingsQuery::GetSettingsOperation { operation_id: id }),
            );
        }
        if self.modal_open_for_bindings()
            && !self.modal_save_pending()
            && let Some(request) = self.modal.as_mut().and_then(Modal::next_view_request)
        {
            let profile = request.profile.clone();
            let tag = self.tag(Pending::Bindings(request));
            ctx.query(
                tag,
                Query::Settings(SettingsQuery::GetBindingSettings { profile }),
            );
        }
        self.features_maintain(ctx);
    }

    fn render(&mut self, ui: &mut egui::Ui, ctx: &mut FeatureContext<'_>) {
        self.config_file(ui, ctx);
    }

    fn render_overlay(&mut self, egui_ctx: &egui::Context, ctx: &mut FeatureContext<'_>) {
        self.render_model_settings(egui_ctx, ctx);
        self.render_features(egui_ctx, ctx);
        self.render_setup_diagnostics(egui_ctx, ctx);
        self.route_notices.show(egui_ctx);
    }

    fn as_settings_mut(&mut self) -> Option<&mut SettingsFeature> {
        Some(self)
    }

    fn as_settings(&self) -> Option<&SettingsFeature> {
        Some(self)
    }
}

#[cfg(test)]
mod modal_tests;
#[cfg(test)]
mod provider_policy_tests;
#[cfg(test)]
pub(in crate::core_client::features) mod tests;
