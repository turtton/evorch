//! Host service of the `settings` area (PR 10): the configuration file as a
//! client sees it, the saves that change it and the reload that makes the
//! running core follow it.
//!
//! A client never writes the file or the credential store. It quotes the
//! revision it read; the core compares that with the file inside one writer
//! lock, together with the restart-target guard and the write, so two saves
//! quoting the same revision end as one success and one `stale_revision`.
//! *Saved* (the file) and *applied* (the models the runs use) are kept apart,
//! but a save of the user configuration applies itself: it recomposes the models
//! the requests that follow use, as `reload_models` does (the next request of a
//! running conversation included). What a run already sent is untouched.
//!
//! All file work runs on the blocking pool inside an operation task; the
//! handlers only look at the table. The task keeps the restart permit its
//! command was accepted with until the outcome is settled: a save is bounded
//! I/O, it never waits for a person.
mod bindings;
pub(crate) use bindings::claude_subscription_effort_levels;
mod discord;
pub mod draft;
pub mod feature_options;
mod generated_routes;
mod image_input_check;
pub(crate) mod initial_routing;
pub(in crate::areas) mod operations;
mod project_profile;
pub mod provider_models;
mod resident_limit;
mod saved_apply;
pub(in crate::areas) mod store;
pub mod web_access;

use super::auth;
use super::{AreaHandles, ProjectionSource, ReloadModels};
use crate::bootstrap::BootstrapError;
use crate::bootstrap::restart::HostCommandPermit;
use operations::{Lookup, Operations, Tracked, digest_of};
use provider_models::{FetchFailure, FetchedModels, ModelFetch};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use store::{ConfigStore, SaveError, revision_of};
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    events::UiEvent,
    ids::OperationId,
    namespaces::auth::LoginMethod,
    namespaces::settings::{
        MAX_MESSAGE_BYTES, MAX_OPERATIONS, ProviderModelCandidates, RouteAppendReport,
        RouteAppendSummary, SettingsCommand, SettingsEvent, SettingsOperationView,
        SettingsRevision, SettingsSnapshot,
    },
    operation::{OperationState, OperationView},
};

impl Tracked for SettingsOperationView {
    fn operation(&self) -> &OperationView {
        &self.operation
    }

    fn operation_mut(&mut self) -> &mut OperationView {
        &mut self.operation
    }
}

/// The `settings` service, reached from `ingress/namespaces/settings.rs` as
/// `self.areas.settings`. Without handles (the unwired form) every operation
/// is refused.
#[derive(Default, Clone)]
pub struct SettingsArea {
    inner: Option<Arc<Inner>>,
}

// Runtime stores a proposal sink, not ownership of settings (which owns a runtime).
pub(crate) struct WeakSettingsArea(std::sync::Weak<Inner>);

impl WeakSettingsArea {
    pub(crate) fn upgrade(&self) -> Option<SettingsArea> {
        Some(SettingsArea {
            inner: Some(self.0.upgrade()?),
        })
    }
}

impl SettingsArea {
    pub(crate) fn downgrade(&self) -> Option<WeakSettingsArea> {
        Some(WeakSettingsArea(Arc::downgrade(self.inner.as_ref()?)))
    }

    /// The lock every save of the settings is made under.
    pub(super) fn writer(&self) -> Option<Arc<tokio::sync::Mutex<()>>> {
        Some(self.inner.as_ref()?.writer.clone())
    }

    /// The models.dev data the image input warnings of the bindings view are made from; without
    /// it they are made as with no data loaded.
    pub fn bind_image_catalog(&self, pricing: recorder::pricing::SharedUsagePricing) {
        if let Some(inner) = &self.inner {
            let _ = inner.image_catalog.set(pricing);
        }
    }

    /// Where the sign-ins of providers that are not saved yet are kept (see [`auth::DraftSignIns`]).
    pub(super) fn bind_drafts(&self, drafts: Arc<auth::DraftSignIns>) {
        if let Some(inner) = &self.inner {
            let _ = inner.drafts.set(drafts);
        }
    }
}

/// What the person is told when a sign-in kept for a save is gone (replaced, cancelled, expired).
const SIGN_IN_NOT_KEPT: &str = "The sign-in is no longer kept. Sign in again.";
/// What the person is told when the name already holds the sign-in of another account.
const SIGN_IN_OTHER_ACCOUNT: &str =
    "A sign-in for another account is kept under this name. Choose another name.";
/// What the person is told when a rename would separate a Claude provider from its sign-in, or
/// join it to the sign-in a name already holds.
const RENAME_KEEPS_SIGN_IN: &str =
    "A Claude sign-in stays with the provider's name. To use another name, add a new provider.";
/// What a saved provider says when the sign-in made for it could not be kept.
const SIGN_IN_NOT_SAVED: &str = "Saved. The sign-in could not be kept; sign in again.";

/// What a service needs, all of it from the bootstrap's handles.
pub struct SettingsParts {
    pub config_dir: std::path::PathBuf,
    /// The configuration the core started with.
    pub startup: Arc<config::Config>,
    pub reload_models: ReloadModels,
    pub tasks: super::AreaTasks,
    pub source: ProjectionSource,
    /// What the Features screen follows at once in the running core.
    pub features: Arc<dyn feature_options::FeatureRuntime>,
    /// How `fetch_provider_models` asks a provider for its models.
    pub model_fetch: ModelFetch,
}

type QuotaUpdates = (
    tokio::sync::watch::Receiver<u64>,
    Arc<dyn Fn() -> Option<config::Config> + Send + Sync>,
);

struct Inner {
    store: Arc<ConfigStore>,
    reload: ReloadModels,
    tasks: super::AreaTasks,
    source: ProjectionSource,
    features: Arc<dyn feature_options::FeatureRuntime>,
    model_fetch: ModelFetch,
    /// Where the key of a provider saved together with its key is stored; absent in a core
    /// that cannot store one.
    credentials: std::sync::OnceLock<Arc<dyn sandbox::CredentialStore>>,
    /// Names the keychain account of such a key; see [`new_key_account`].
    key_accounts: std::sync::OnceLock<Arc<dyn Fn() -> String + Send + Sync>>,
    /// How a saved project selection reaches the models the project's new runs use.
    project_models: std::sync::OnceLock<super::ProjectModelsHook>,
    /// Where the read-only Discord status of a project comes from; absent when this core runs
    /// without its Discord connection.
    discord_status: std::sync::OnceLock<Arc<dyn crate::discord::StatusSource>>,
    /// Names the targets and bots of the Discord form; absent in a core that cannot edit it.
    discord_editor: std::sync::OnceLock<Arc<crate::discord::editor::DiscordEditor>>,
    /// The running core's Web access; absent when this core cannot follow a saved `[web]` at once.
    web_access: std::sync::OnceLock<Arc<dyn web_access::WebAccessRuntime>>,
    /// Holds the models.dev data for the image input warnings; see
    /// [`SettingsArea::bind_image_catalog`].
    image_catalog: std::sync::OnceLock<recorder::pricing::SharedUsagePricing>,
    /// The sign-ins kept for providers that are not saved yet, shared with the `auth` area.
    drafts: std::sync::OnceLock<Arc<super::auth::DraftSignIns>>,
    state: Mutex<State>,
    quota_changed: tokio::sync::watch::Sender<u64>,
    /// One writer at a time, held across compare, check and write.
    writer: Arc<tokio::sync::Mutex<()>>,
    #[cfg(feature = "test-support")]
    after_feature_write: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    before_snapshot_publish: Mutex<Option<tests::PublishHook>>,
    /// Runs once right after a save judged its sign-in.
    #[cfg(test)]
    after_check_sign_in: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

struct State {
    operations: Operations<SettingsOperationView>,
    snapshot: SettingsSnapshot,
    diagnostic_routes: crate::setup_diagnostics::Routes,
    /// The Features values the files held when they were last read.
    features: feature_options::SavedFeatures,
    /// The file the Routing and Agent roles views are made from, as it was last read.
    bindings: bindings::SavedBindings,
    /// The role configurations a project may select, as the last read of the user
    /// configuration found them.
    profiles: store::ProfileNames,
    /// Numbers the re-reads in the order they started, and the number of the
    /// newest one whose result was published: a slower, older re-read never
    /// replaces what a newer one already published.
    reads_started: u64,
    reads_published: u64,
    /// What finished fetches found, kept while their operation is in the table.
    found: Vec<ProviderModelCandidates>,
    initial_routing: Option<initial_routing::Prepared>,
    /// The routes last proposed, while the operation that prepared them is retained.
    generated_routes: Option<Arc<store::PreparedRoutes>>,
    /// What provider saves did to the routes, kept while their operation is in the table.
    route_appends: Vec<(RouteAppendSummary, RouteAppendReport)>,
}

/// How an accepted command stands.
pub struct Submitted {
    pub view: SettingsOperationView,
    /// The same operation id and request were accepted before.
    pub already_applied: bool,
}

struct Failure {
    code: ErrorCode,
    message: String,
}

struct Done {
    revision: Option<SettingsRevision>,
    message: Option<String>,
}

fn error(code: ErrorCode, message: &str, retry: RetryAdvice) -> WorkbenchError {
    WorkbenchError::new(code, message, retry)
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A bounded sentence without anything that looks like a credential.
fn sanitize(text: &str) -> String {
    let redacted = secret_guard::SecretRedactor::from_env().redact(text).text;
    let mut end = redacted.len().min(MAX_MESSAGE_BYTES);
    while !redacted.is_char_boundary(end) {
        end -= 1;
    }
    redacted[..end].replace(char::is_control, " ")
}

/// The keychain account a key saved with its provider is stored under: `evorch-` and 32
/// lowercase hex digits of a fresh random UUID, 39 bytes whatever the provider is called.
fn new_key_account() -> String {
    format!("evorch-{}", uuid::Uuid::new_v4().simple())
}

/// The keychain account a Management key is stored under: the random part of `generated` (a name
/// [`new_key_account`] or a test spells) after [`config::types::provider::MANAGEMENT_ACCOUNT_PREFIX`].
/// A provider's own credential cannot name such an account, so a Management key is read only for
/// the balance and never sent where a provider's key goes.
fn management_account(generated: &str) -> String {
    format!(
        "{}{}",
        config::types::provider::MANAGEMENT_ACCOUNT_PREFIX,
        generated.strip_prefix("evorch-").unwrap_or(generated)
    )
}

fn unstored() -> Failure {
    Failure {
        code: ErrorCode::StorageUnavailable,
        message: "the key could not be stored; the settings were not saved".into(),
    }
}

/// `provider` with the keychain account of a subscription provider that has none set to `name`.
fn with_empty_account_named(
    mut provider: workbench_protocol::namespaces::settings::ProviderInput,
    name: &str,
) -> workbench_protocol::namespaces::settings::ProviderInput {
    use workbench_protocol::namespaces::settings::ProviderInput;
    if let ProviderInput::Subscription { account, .. } = &mut provider
        && account.is_empty()
    {
        name.clone_into(account);
    }
    provider
}

/// `provider` with `account` as the keychain account a Codex sign-in is saved under.
fn with_codex_account(
    mut provider: workbench_protocol::namespaces::settings::ProviderInput,
    account: &str,
) -> workbench_protocol::namespaces::settings::ProviderInput {
    use workbench_protocol::namespaces::settings::ProviderInput;
    if let ProviderInput::Codex { account: named, .. } = &mut provider {
        account.clone_into(named);
    }
    provider
}

/// The sign-in a save judged: its kind and, for a kind whose account the core picks, that account.
struct CheckedSignIn {
    method: LoginMethod,
    account: Option<String>,
}

/// The models a provider answered with, or why the fetch failed.
fn answered_models(
    answer: Result<Result<FetchedModels, FetchFailure>, tokio::time::error::Elapsed>,
) -> Result<FetchedModels, Failure> {
    let failed = |code, message: String| Failure { code, message };
    match answer {
        Ok(Ok(models)) => Ok(models),
        Ok(Err(FetchFailure::Unsupported)) => Err(failed(
            ErrorCode::UnsupportedCapability,
            "this kind of provider cannot list its models".into(),
        )),
        Ok(Err(FetchFailure::Failed(message))) => {
            Err(failed(ErrorCode::Internal, sanitize(&message)))
        }
        Err(_) => Err(failed(
            ErrorCode::Internal,
            "the provider did not answer in time".into(),
        )),
    }
}

/// `provider` with `account` as the keychain account of its credential.
fn with_account(
    mut provider: workbench_protocol::namespaces::settings::ProviderInput,
    account: &str,
) -> workbench_protocol::namespaces::settings::ProviderInput {
    use workbench_protocol::namespaces::settings::{CredentialRef, ProviderInput};
    if let ProviderInput::OpenaiCompatible { credential, .. }
    | ProviderInput::Anthropic { credential, .. }
    | ProviderInput::Openai { credential, .. } = &mut provider
        && let CredentialRef::Keyring { account: named, .. } = credential
    {
        account.clone_into(named);
    }
    provider
}

/// `provider` with the keychain account named by `generated` (see [`management_account`]) as the
/// account of its Management key.
fn with_management_account(
    mut provider: workbench_protocol::namespaces::settings::ProviderInput,
    account: &str,
) -> workbench_protocol::namespaces::settings::ProviderInput {
    use workbench_protocol::namespaces::settings::{CredentialRef, ProviderInput};
    if let ProviderInput::OpenaiCompatible {
        management_credential: Some(CredentialRef::Keyring { account: named, .. }),
        ..
    } = &mut provider
    {
        account.clone_into(named);
    }
    provider
}

impl From<SaveError> for Failure {
    fn from(error: SaveError) -> Self {
        match error {
            SaveError::Stale => Self {
                code: ErrorCode::StaleRevision,
                message: "the configuration changed since the revision quoted; read it again"
                    .into(),
            },
            SaveError::Invalid(message) => Self {
                code: ErrorCode::InvalidRequest,
                message: sanitize(&message),
            },
            SaveError::RestartTargets => Self {
                code: ErrorCode::PermissionDenied,
                message: "Remote or unverified connections cannot change core.restart.targets. Use a verified local connection on the machine running the core.".into(),
            },
            SaveError::IssueSubmission => Self {
                code: ErrorCode::PermissionDenied,
                message: "issue submission settings require a verified local human".into(),
            },
            SaveError::DiscordBinding => Self {
                code: ErrorCode::PermissionDenied,
                message: "Discord integration settings require a verified local human".into(),
            },
            SaveError::GithubBinding => Self {
                code: ErrorCode::PermissionDenied,
                message: "GitHub integration settings require a verified local human".into(),
            },
            SaveError::IncludeList => Self {
                code: ErrorCode::PermissionDenied,
                message: "Changing the include list of config.toml requires a verified local human"
                    .into(),
            },
            SaveError::Io(message) => Self {
                code: ErrorCode::StorageUnavailable,
                message,
            },
            SaveError::RoutingLayersChanged => Self {
                code: ErrorCode::StaleRevision,
                message: "the configuration changed while it was saved; read it again".into(),
            },
            SaveError::NoSuchProvider => Self {
                code: ErrorCode::NotFound,
                message: "the saved configuration has no such provider".into(),
            },
        }
    }
}

impl SettingsArea {
    pub(super) fn new(handles: &AreaHandles) -> Result<Self, BootstrapError> {
        let source = handles
            .source("settings")
            .map_err(|e| BootstrapError::from(e.message))?;
        Ok(Self::with_parts(SettingsParts {
            config_dir: handles.config_dir.clone(),
            startup: handles.config.clone(),
            reload_models: handles.reload_models.clone(),
            tasks: handles.tasks.clone(),
            source,
            features: Arc::new(handles.runtime.clone()),
            model_fetch: ModelFetch::production(
                handles.credentials.clone(),
                Some(handles.config_dir.join("locks")),
            ),
        })
        .with_credentials(handles.credentials.clone())
        .with_project_models(handles.project_models.clone()))
    }

    /// Where the key of a provider saved together with its key is stored. Set once; without
    /// it such a save is refused.
    #[must_use]
    pub fn with_credentials(self, credentials: Arc<dyn sandbox::CredentialStore>) -> Self {
        if let Some(inner) = &self.inner {
            let _ = inner.credentials.set(credentials);
        }
        self
    }

    /// Replaces how the keychain account of a saved key is named, for a test that needs a
    /// known name. Set once.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn with_key_accounts(self, names: Arc<dyn Fn() -> String + Send + Sync>) -> Self {
        if let Some(inner) = &self.inner {
            let _ = inner.key_accounts.set(names);
        }
        self
    }

    /// How a saved project selection reaches the models the project's new runs use. Set once;
    /// without it a selection is refused.
    #[must_use]
    pub fn with_project_models(self, hook: super::ProjectModelsHook) -> Self {
        if let Some(inner) = &self.inner {
            let _ = inner.project_models.set(hook);
        }
        self
    }

    /// Where the Discord status of a project comes from. Set once, by the bootstrap, when
    /// this core runs its Discord connection.
    pub fn set_discord_status(&self, source: Arc<dyn crate::discord::StatusSource>) {
        if let Some(inner) = &self.inner {
            let _ = inner.discord_status.set(source);
        }
    }

    /// What the core knows of the Discord connection of `project`. A core without its Discord
    /// connection says so; it never answers as if nothing were configured.
    pub fn project_discord_status(
        &self,
        project: &workbench_protocol::ids::ProjectId,
    ) -> workbench_protocol::namespaces::settings::ProjectDiscordStatus {
        use workbench_protocol::namespaces::settings::{
            DiscordBindingStatus, DiscordObservationFailure, ProjectDiscordStatus,
        };
        match self
            .inner
            .as_ref()
            .and_then(|inner| inner.discord_status.get())
        {
            Some(source) => source.status(project),
            None => ProjectDiscordStatus {
                project: project.clone(),
                revision: 0,
                binding_status: DiscordBindingStatus::Unobserved {
                    reason: DiscordObservationFailure::DiscordUnavailable,
                },
            },
        }
    }

    /// Publishes that a project's Discord status changed. It holds the area weakly, so the
    /// Discord host that keeps it does not keep the area alive.
    pub fn discord_status_publisher(&self) -> Option<crate::discord::StatusPublisher> {
        let weak = self.downgrade()?;
        Some(Arc::new(move |project, revision| {
            if let Some(area) = weak.upgrade()
                && let Some(inner) = &area.inner
            {
                inner.publish(SettingsEvent::ProjectDiscordStatusChanged { project, revision });
            }
        }))
    }

    /// The role configuration the project at `root` selects, for its access view. One bounded
    /// read of the project's own small file; the names come from the last read of the user
    /// configuration. `None` when the file cannot be shown.
    pub fn project_role_profile(
        &self,
        root: &std::path::Path,
    ) -> Option<workbench_protocol::namespaces::settings::ProjectRoleProfileView> {
        let inner = self.inner.as_ref()?;
        let known = lock(&inner.state).profiles.clone();
        project_profile::view(root, inner.store.dir(), &known)
    }

    /// A service over `parts`; what the bootstrap does and what a test of the
    /// area does.
    pub fn with_parts(parts: SettingsParts) -> Self {
        let store = Arc::new(ConfigStore::new(parts.config_dir, parts.startup));
        let applied = store.revision().unwrap_or_else(|_| revision_of(&[]));
        let saved = store.saved_text();
        let (snapshot, diagnostic_routes) = store.snapshot_of(&saved, Some(&applied));
        let bindings = bindings::SavedBindings::of(&saved, &snapshot);
        let profiles = store.profile_names();
        let features = feature_options::SavedFeatures::read(&store);
        Self {
            inner: Some(Arc::new(Inner {
                store,
                reload: parts.reload_models,
                tasks: parts.tasks,
                source: parts.source,
                features: parts.features,
                model_fetch: parts.model_fetch,
                credentials: std::sync::OnceLock::new(),
                key_accounts: std::sync::OnceLock::new(),
                project_models: std::sync::OnceLock::new(),
                discord_status: std::sync::OnceLock::new(),
                discord_editor: std::sync::OnceLock::new(),
                web_access: std::sync::OnceLock::new(),
                image_catalog: std::sync::OnceLock::new(),
                drafts: std::sync::OnceLock::new(),
                state: Mutex::new(State {
                    operations: Operations::new(MAX_OPERATIONS),
                    snapshot,
                    diagnostic_routes,
                    features,
                    bindings,
                    profiles,
                    reads_started: 0,
                    reads_published: 0,
                    found: Vec::new(),
                    initial_routing: None,
                    generated_routes: None,
                    route_appends: Vec::new(),
                }),
                writer: Arc::default(),
                quota_changed: tokio::sync::watch::channel(0).0,
                #[cfg(feature = "test-support")]
                after_feature_write: Mutex::default(),
                #[cfg(test)]
                before_snapshot_publish: Mutex::default(),
                #[cfg(test)]
                after_check_sign_in: Mutex::default(),
            })),
        }
    }

    /// The saved revision of the file as it is on disk now, which is newer than the
    /// snapshot while a save by another editor has not been re-read. File I/O: never
    /// call it under the state lock or inside a ledger transaction.
    pub(crate) fn saved_revision_on_disk(&self) -> Option<String> {
        let inner = self.inner.as_ref()?;
        Some(inner.store.saved_text().0.as_str().to_owned())
    }

    pub(crate) fn setup_evidence(&self) -> crate::setup_diagnostics::SettingsEvidence {
        use crate::setup_diagnostics::SettingsEvidence;
        self.inner
            .as_ref()
            .map_or_else(SettingsEvidence::default, |inner| {
                let state = lock(&inner.state);
                SettingsEvidence::from_snapshot(&state.snapshot, state.diagnostic_routes)
            })
    }

    /// Internal invalidation only; consumers re-read through ConfigStore on a worker.
    pub(in crate::areas) fn quota_updates(&self) -> Option<QuotaUpdates> {
        let inner = self.inner.as_ref()?;
        let store = inner.store.clone();
        Some((
            inner.quota_changed.subscribe(),
            Arc::new(move || store.effective().ok().map(|(_, config)| config)),
        ))
    }

    fn inner(&self) -> Result<&Arc<Inner>, WorkbenchError> {
        self.inner.as_ref().ok_or_else(|| {
            error(
                ErrorCode::UnsupportedCapability,
                "settings are not available in this host",
                RetryAdvice::Never,
            )
        })
    }

    /// Accept a command: start its operation, or answer from the table.
    ///
    /// # Errors
    /// `Conflict` for an id used by a different request, `LimitExceeded` when
    /// every retained operation is still running, `Draining` once the host is
    /// stopping.
    pub(crate) fn submit(
        &self,
        command: SettingsCommand,
        accepted: Option<HostCommandPermit>,
        verified: Option<crate::issue_submission::VerifiedLocal>,
    ) -> Result<Submitted, WorkbenchError> {
        self.submit_inner(command, accepted, verified, None, None)
    }

    /// [`Self::submit`] for a command that writes into the project at `root`, which the caller
    /// resolved from a registered project id.
    pub(crate) fn submit_for_project(
        &self,
        command: SettingsCommand,
        root: std::path::PathBuf,
        accepted: Option<HostCommandPermit>,
        verified: Option<crate::issue_submission::VerifiedLocal>,
    ) -> Result<Submitted, WorkbenchError> {
        self.submit_inner(command, accepted, verified, None, Some(root))
    }

    fn submit_inner(
        &self,
        command: SettingsCommand,
        accepted: Option<HostCommandPermit>,
        verified: Option<crate::issue_submission::VerifiedLocal>,
        proposal: Option<initial_routing::SetupProposal>,
        project: Option<std::path::PathBuf>,
    ) -> Result<Submitted, WorkbenchError> {
        let inner = self.inner()?;
        let id = command.operation_id().clone();
        let digest = digest_of(&[draft::digest_form(&command).as_slice()]);
        let view = {
            let mut state = lock(&inner.state);
            match state.operations.lookup(&id, &digest) {
                Lookup::Same(view) => {
                    return Ok(Submitted {
                        view,
                        already_applied: true,
                    });
                }
                Lookup::Conflict => {
                    return Err(error(
                        ErrorCode::Conflict,
                        "this operation id was used for a different request",
                        RetryAdvice::Never,
                    ));
                }
                Lookup::New => {}
            }
            let revision = state.operations.next_revision();
            let view = SettingsOperationView {
                operation: OperationView {
                    operation_id: id.clone(),
                    state: OperationState::Pending,
                    revision,
                    result: None,
                },
                kind: command.kind(),
                revision: None,
                message: None,
                route_append: None,
            };
            state.operations.insert(view.clone(), digest)?;
            if state
                .initial_routing
                .as_ref()
                .is_some_and(|preview| state.operations.get(&preview.view.prepare_id).is_none())
            {
                state.initial_routing = None;
            }
            if state
                .generated_routes
                .as_ref()
                .is_some_and(|held| state.operations.get(&held.view.prepare_id).is_none())
            {
                state.generated_routes = None;
            }
            view
        };
        let task = inner.clone();
        let task_id = id.clone();
        let spawned =
            inner
                .tasks
                .spawn_counted_tracked("settings-operation", accepted, move |_stop| {
                    task.run(task_id, command, verified, proposal, project)
                });
        if let Err(refused) = spawned {
            lock(&inner.state).operations.forget(&id);
            return Err(error(
                ErrorCode::Draining,
                &refused.to_string(),
                RetryAdvice::AfterReconnect,
            ));
        }
        Ok(Submitted {
            view,
            already_applied: false,
        })
    }

    /// The snapshot the core holds.
    ///
    /// # Errors
    /// Only the unwired form refuses.
    pub fn snapshot(&self) -> Result<SettingsSnapshot, WorkbenchError> {
        let inner = self.inner()?;
        let mut snapshot = lock(&inner.state).snapshot.clone();
        // The limit the running core uses is read when the snapshot is answered, never cached
        // with the saved file: it changes only when a reload applies it.
        if let Some(view) = &mut snapshot.resident_sessions {
            view.running = inner.features.resident_session_limit();
        }
        Ok(snapshot)
    }

    /// One operation, running or finished.
    ///
    /// # Errors
    /// `NotFound` for an id the core does not hold.
    pub fn operation(&self, id: &OperationId) -> Result<SettingsOperationView, WorkbenchError> {
        lock(&self.inner()?.state)
            .operations
            .get(id)
            .cloned()
            .ok_or_else(|| error(ErrorCode::NotFound, "unknown operation", RetryAdvice::Never))
    }

    /// Wait until `id` is settled and return it.
    ///
    /// # Errors
    /// `NotFound` for an id the core does not hold.
    pub async fn wait_operation(
        &self,
        id: &OperationId,
    ) -> Result<SettingsOperationView, WorkbenchError> {
        let mut changes = lock(&self.inner()?.state).operations.subscribe();
        loop {
            let view = self.operation(id)?;
            if view.operation.state.is_final() {
                return Ok(view);
            }
            if changes.changed().await.is_err() {
                return Ok(view);
            }
        }
    }

    /// What the finished fetch `id` found.
    ///
    /// # Errors
    /// `NotFound` for an operation the core does not hold, one that did not end
    /// `Ready`, or one that was no fetch.
    pub fn provider_models(
        &self,
        id: &OperationId,
    ) -> Result<ProviderModelCandidates, WorkbenchError> {
        let state = lock(&self.inner()?.state);
        state
            .operations
            .get(id)
            .filter(|view| view.operation.state == OperationState::Ready)
            .and_then(|_| state.found.iter().find(|found| &found.operation_id == id))
            .cloned()
            .ok_or_else(|| {
                error(
                    ErrorCode::NotFound,
                    "no models were found by this operation",
                    RetryAdvice::Never,
                )
            })
    }

    /// What the finished provider save `id` did to the routes.
    ///
    /// # Errors
    /// `NotFound` for an operation the core does not hold, or one that left no report.
    pub fn route_append_report(
        &self,
        id: &OperationId,
    ) -> Result<RouteAppendReport, WorkbenchError> {
        let state = lock(&self.inner()?.state);
        state
            .operations
            .get(id)
            .filter(|view| view.operation.state.is_final())
            .and_then(|_| {
                state
                    .route_appends
                    .iter()
                    .find(|(_, report)| &report.operation_id == id)
            })
            .map(|(_, report)| report.clone())
            .ok_or_else(|| {
                error(
                    ErrorCode::NotFound,
                    "this operation has no report about routes",
                    RetryAdvice::Never,
                )
            })
    }

    /// The retained operations, newest first.
    ///
    /// # Errors
    /// Only the unwired form refuses.
    pub fn operations(&self) -> Result<Vec<SettingsOperationView>, WorkbenchError> {
        Ok(lock(&self.inner()?.state).operations.list())
    }
}

impl Inner {
    fn publish(&self, event: SettingsEvent) {
        #[cfg(test)]
        if matches!(event, SettingsEvent::SettingsSnapshotChanged { .. }) {
            let hook = self.before_snapshot_publish.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(self);
            }
        }
        if matches!(event, SettingsEvent::SettingsSnapshotChanged { .. }) {
            self.quota_changed
                .send_modify(|version| *version = version.wrapping_add(1));
        }
        if let Err(error) = self.source.publish(UiEvent::Settings(event)) {
            tracing::warn!(code = ?error.code, "settings event could not be published");
        }
    }

    async fn blocking<T: Send + 'static>(
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Failure> {
        tokio::task::spawn_blocking(f).await.map_err(|_| Failure {
            code: ErrorCode::Internal,
            message: "the settings task did not finish".into(),
        })
    }

    async fn run(
        self: Arc<Self>,
        id: OperationId,
        command: SettingsCommand,
        verified: Option<crate::issue_submission::VerifiedLocal>,
        proposal: Option<initial_routing::SetupProposal>,
        project: Option<std::path::PathBuf>,
    ) -> Result<(), BootstrapError> {
        let review = proposal
            .as_ref()
            .map(|p| (p.source.clone(), p.review.clone()));
        let (outcome, written) = match command {
            SettingsCommand::PrepareInitialRouting(prepare) => {
                (self.prepare_initial_routing(prepare, proposal).await, None)
            }
            SettingsCommand::ResolveInitialRouting(resolve) => {
                match self.resolve_initial_routing(resolve).await {
                    Ok(done) => (Ok(done), None),
                    Err((failure, written)) => (Err(failure), written),
                }
            }
            SettingsCommand::SaveResidentSessionLimit(save) => {
                match self.save_resident_session_limit(save).await {
                    Ok(done) => (Ok(done), None),
                    Err((failure, written)) => (Err(failure), written),
                }
            }
            command @ (SettingsCommand::SaveDocument(_)
            | SettingsCommand::SaveProvider(_)
            | SettingsCommand::SaveProviderRequestLimit(_)
            | SettingsCommand::DeleteProvider(_)
            | SettingsCommand::SaveRouting(_)
            | SettingsCommand::DeleteRoute(_)
            | SettingsCommand::AddGeneratedRoutes(_)
            | SettingsCommand::SaveRoleBinding(_)
            | SettingsCommand::CreateRoleProfile(_)
            | SettingsCommand::DeleteRoleProfile(_)) => {
                match self.save_and_apply(command, verified).await {
                    Ok(done) => (Ok(done), None),
                    Err((failure, written)) => (Err(failure), written),
                }
            }
            command => (self.execute(command, verified, project).await, None),
        };
        let ready = outcome.is_ok();
        self.finish(&id, outcome, written);
        if ready && let Some((source, review)) = review {
            let _ = source.publish(UiEvent::Conversation(
                workbench_protocol::conversation::ConversationEvent::SetupReviewReady { review },
            ));
        }
        Ok(())
    }

    async fn execute(
        &self,
        command: SettingsCommand,
        verified: Option<crate::issue_submission::VerifiedLocal>,
        project: Option<std::path::PathBuf>,
    ) -> Result<Done, Failure> {
        match command {
            SettingsCommand::RefreshSettings(_) => {
                self.reread().await?;
                Ok(Done {
                    revision: Some(lock(&self.state).snapshot.revision.clone()),
                    message: None,
                })
            }
            SettingsCommand::SaveDocument(_)
            | SettingsCommand::SaveProvider(_)
            | SettingsCommand::SaveProviderRequestLimit(_)
            | SettingsCommand::DeleteProvider(_)
            | SettingsCommand::SaveRouting(_)
            | SettingsCommand::DeleteRoute(_)
            | SettingsCommand::AddGeneratedRoutes(_)
            | SettingsCommand::SaveRoleBinding(_)
            | SettingsCommand::CreateRoleProfile(_)
            | SettingsCommand::DeleteRoleProfile(_) => unreachable!("handled in run"),
            SettingsCommand::PrepareGeneratedRoutes(prepare) => {
                self.prepare_generated_routes(prepare).await
            }
            SettingsCommand::FetchProviderModels(fetch) => self.fetch_provider_models(fetch).await,
            SettingsCommand::PrepareInitialRouting(_) => unreachable!("handled in run"),
            SettingsCommand::ResolveInitialRouting(_) => unreachable!("handled in run"),
            SettingsCommand::SaveResidentSessionLimit(_) => unreachable!("handled in run"),
            SettingsCommand::ReloadModels(_) => self.reload_models().await,
            SettingsCommand::SaveFeatureSettings(save) => {
                self.save_feature_settings(save, verified).await
            }
            SettingsCommand::SetProjectRoleProfile(set) => {
                self.set_project_role_profile(set, project).await
            }
            SettingsCommand::SaveProjectDiscordSettings(save) => {
                let Some(root) = project else {
                    return Err(Failure {
                        code: ErrorCode::UnsupportedCapability,
                        message: "this core cannot resolve the project of a Discord setting".into(),
                    });
                };
                self.save_project_discord(save, root, verified).await
            }
            SettingsCommand::SetProjectDiscordEnabled(set) => {
                let Some(root) = project else {
                    return Err(Failure {
                        code: ErrorCode::UnsupportedCapability,
                        message: "this core cannot resolve the project of a Discord setting".into(),
                    });
                };
                self.set_project_discord_enabled(set, root, verified).await
            }
            SettingsCommand::ResumeProjectDiscordWrites(resume) => {
                self.resume_project_discord_writes(&resume, verified)
            }
        }
    }

    /// Select (or clear) the role configuration of a project and make its new runs use it.
    /// The writer lock is held to the end, so no reload or save of the user configuration
    /// lands between the check of the name and the composition of the project's models.
    async fn set_project_role_profile(
        &self,
        set: workbench_protocol::namespaces::settings::SetProjectRoleProfile,
        project: Option<std::path::PathBuf>,
    ) -> Result<Done, Failure> {
        let (Some(root), Some(apply)) = (project, self.project_models.get().cloned()) else {
            return Err(Failure {
                code: ErrorCode::UnsupportedCapability,
                message: "this core cannot apply a role configuration to a project".into(),
            });
        };
        let store = self.store.clone();
        let protected = store.dir().to_path_buf();
        let guard = self.writer.clone().lock_owned().await;
        let revision = Self::blocking(move || {
            let _writer = guard;
            project_profile::save(
                &store,
                &root,
                &protected,
                &set.expected_project_config_revision,
                set.profile.as_deref(),
                &apply,
            )
        })
        .await?
        .map_err(Failure::from)?;
        Ok(Done {
            revision: Some(revision),
            message: None,
        })
    }

    /// Recompose the models from the saved file. What a run already sent is
    /// never rewritten: the replacement is a new `SwitchableModel` target that
    /// the next request of every conversation goes to, and that request still
    /// extends the prefix that was sent.
    async fn reload_models(&self) -> Result<Done, Failure> {
        // A save cannot land between the read of the revision and the end of the
        // hook: the writer lock is held from the one to the other, so the hook
        // composes from exactly the file whose revision is marked applied, and
        // runs once. A save accepted meanwhile waits for the reload (its
        // operation stays pending); queries and every other area go on.
        let _writer = self.writer.lock().await;
        let store = self.store.clone();
        let revision = Self::blocking(move || store.revision())
            .await?
            .map_err(Failure::from)?;
        self.reload_revision(revision).await
    }

    async fn reload_revision(&self, revision: SettingsRevision) -> Result<Done, Failure> {
        let reload = self.reload.clone();
        let composed = match Self::blocking(move || reload()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(Failure {
                code: ErrorCode::Internal,
                message: sanitize(&message),
            }),
            Err(failure) => Err(failure),
        };
        if let Err(failure) = composed {
            // The hook may have replaced some of the models before it failed
            // (the startup model, then a project that did not load), so no file
            // is known to be what the runs use. It stays unknown, whatever is
            // saved next, until a reload succeeds.
            self.set_applied(None, Some(failure.message.clone()));
            return Err(failure);
        }
        self.set_applied(Some(revision.clone()), None);
        Ok(Done {
            revision: Some(revision),
            message: None,
        })
    }

    /// What the runs use is `applied` (`None`: not known, for `failure`);
    /// announced from the state itself when it changed, so a re-read finding
    /// it already moved would see no change to tell anybody about.
    fn set_applied(&self, applied: Option<SettingsRevision>, failure: Option<String>) {
        // Keep the state lock through synchronous publication, as in reread:
        // otherwise a newer change can announce first, then this stale event.
        let mut state = lock(&self.state);
        let changed =
            state.snapshot.applied_revision != applied || state.snapshot.apply_failure != failure;
        state.snapshot.applied_revision.clone_from(&applied);
        state.snapshot.apply_failure = failure;
        if changed {
            self.publish(SettingsEvent::SettingsSnapshotChanged {
                revision: state.snapshot.revision.clone(),
                applied_revision: applied,
            });
        }
    }

    /// Read the file again into the snapshot and announce a change. Several
    /// re-reads may overlap (a save finishing while a reload does): each is
    /// numbered when it starts, an older result is dropped once a newer one
    /// published, and the applied revision is always the one the state holds
    /// when the result is published, not the one seen when the read began.
    async fn reread(&self) -> Result<(), Failure> {
        self.reread_applying(None).await
    }

    /// [`Self::reread`]; with `advance` = (the revision the save quoted, the one it
    /// wrote), a state that was applied at the first is applied at the second
    /// from the moment the new file is published, so no client sees the save as
    /// waiting for a reload.
    async fn reread_applying(
        &self,
        advance: Option<(SettingsRevision, SettingsRevision)>,
    ) -> Result<(), Failure> {
        let (ticket, applied) = {
            let mut state = lock(&self.state);
            state.reads_started += 1;
            (state.reads_started, state.snapshot.applied_revision.clone())
        };
        let store = self.store.clone();
        // The snapshot and the binding view are made from one read of the file, so the
        // revision a client quotes from either is the one of the same bytes.
        let ((mut fresh, routes), saved_bindings, profiles) = Self::blocking(move || {
            let saved = store.saved_text();
            let (snapshot, routes) = store.snapshot_of(&saved, applied.as_ref());
            let bindings = bindings::SavedBindings::of(&saved, &snapshot);
            ((snapshot, routes), bindings, store.profile_names())
        })
        .await?;
        let saved_features = {
            let store = self.store.clone();
            Self::blocking(move || feature_options::SavedFeatures::read(&store)).await?
        };
        // Only the snapshot update and its publication are serialized here;
        // file I/O stays outside the state lock.
        let mut state = lock(&self.state);
        let advances = advance.is_some_and(|(from, to)| {
            state.snapshot.applied_revision.as_ref() == Some(&from) && fresh.revision == to
        });
        if ticket < state.reads_published {
            // A newer read published first, and it read this write too.
            if advances && state.snapshot.revision == fresh.revision {
                let revision = fresh.revision;
                state.snapshot.applied_revision = Some(revision.clone());
                self.publish(SettingsEvent::SettingsSnapshotChanged {
                    revision: revision.clone(),
                    applied_revision: Some(revision),
                });
            }
            return Ok(());
        }
        state.reads_published = ticket;
        state.features = saved_features;
        state.bindings = saved_bindings;
        state.profiles = profiles;
        fresh
            .applied_revision
            .clone_from(&state.snapshot.applied_revision);
        if advances {
            fresh.applied_revision = Some(fresh.revision.clone());
        }
        fresh
            .apply_failure
            .clone_from(&state.snapshot.apply_failure);
        let announce = (state.snapshot.revision != fresh.revision
            || state.snapshot.include_notices != fresh.include_notices
            || state.snapshot.applied_revision != fresh.applied_revision)
            .then(|| (fresh.revision.clone(), fresh.applied_revision.clone()));
        state.diagnostic_routes = routes;
        state.snapshot = fresh;
        if let Some((revision, applied_revision)) = announce {
            self.publish(SettingsEvent::SettingsSnapshotChanged {
                revision,
                applied_revision,
            });
        }
        Ok(())
    }

    /// Deletes every account of `stored`, whether or not an earlier delete failed; whether all went.
    fn take_back(credentials: &Arc<dyn sandbox::CredentialStore>, stored: &[String]) -> bool {
        let mut all = true;
        for done in stored {
            all &= credentials.delete(done).is_ok();
        }
        all
    }

    /// Save a provider together with the keys typed for it, under the writer lock the caller holds:
    /// the API key of a new provider, and the Management key of an OpenRouter provider (a new or
    /// an edited one).
    ///
    /// The core names each keychain account (a fresh 128-bit name, so nothing else knows it
    /// yet; the Management key's starts with the prefix a provider's own credential may not use) and refuses one that holds a value or that a profile already references. The keys are
    /// stored before the file is written, so the file never names an account without a key. A
    /// failed or unknown store leaves the file alone and removes only what this save stored; a
    /// failed write of the file removes the keys this save stored.
    async fn save_provider_with_keys(
        &self,
        save: workbench_protocol::namespaces::settings::SaveProvider,
        catalog: Option<Arc<catalog::ModelCatalog>>,
    ) -> Result<store::Saved, Failure> {
        let refused = |code, message: &str| Failure {
            code,
            message: message.into(),
        };
        let Some(credentials) = self.credentials.get().cloned() else {
            return Err(refused(
                ErrorCode::UnsupportedCapability,
                "this core cannot store a key",
            ));
        };
        let mut named = Vec::new();
        let mut generated = Vec::new();
        for (key, management) in [(&save.api_key, false), (&save.management_key, true)] {
            let Some(key) = key else { continue };
            if key.validate("key").is_err() {
                return Err(refused(
                    ErrorCode::InvalidRequest,
                    "the key is empty, too long or has a control character",
                ));
            }
            let account = match self.key_accounts.get() {
                Some(names) => names(),
                None => new_key_account(),
            };
            generated.push(account.clone());
            let account = if management {
                management_account(&account)
            } else {
                account
            };
            named.push((account, sandbox::Secret::from(key.expose().to_owned())));
        }
        if generated.len() == 2 && generated[0] == generated[1] {
            return Err(refused(
                ErrorCode::Conflict,
                "the keychain account chosen for the key is in use; save again",
            ));
        }
        let mut accounts = named.iter().map(|(account, _)| account.clone());
        let api_account = save.api_key.as_ref().and_then(|_| accounts.next());
        let management_account = save.management_key.as_ref().and_then(|_| accounts.next());
        let store = self.store.clone();
        let mut provider = save.provider;
        if let Some(account) = &api_account {
            provider = with_account(provider, account);
        }
        if let Some(account) = &management_account {
            provider = with_management_account(provider, account);
        }
        let (expected, original_name) = (save.expected_revision, save.original_name);
        Self::blocking(move || {
            let used = || {
                refused(
                    ErrorCode::Conflict,
                    "the keychain account chosen for the key is in use; save again",
                )
            };
            for (account, _) in &named {
                if store
                    .account_in_use(&expected, account)
                    .map_err(Failure::from)?
                {
                    return Err(used());
                }
                match credentials.get(account) {
                    Ok(None) => {}
                    Ok(Some(_)) => return Err(used()),
                    Err(_) => return Err(unstored()),
                }
            }
            let mut stored: Vec<String> = Vec::new();
            for (account, secret) in &named {
                if credentials.set(account, secret).is_err() {
                    // Only what this save stored is taken back.
                    let removed = Self::take_back(&credentials, &stored);
                    return Err(if removed {
                        unstored()
                    } else {
                        refused(
                            ErrorCode::StorageUnavailable,
                            "the settings were not saved and a key that was stored could not be removed",
                        )
                    });
                }
                stored.push(account.clone());
            }
            match store.save_provider(
                &expected,
                original_name.as_deref(),
                &provider,
                catalog.as_deref(),
            ) {
                Ok(saved) => Ok(saved),
                Err(error) => {
                    if !Self::take_back(&credentials, &stored) {
                        return Err(refused(
                            ErrorCode::StorageUnavailable,
                            "the settings could not be saved and the key that was stored could not be removed",
                        ));
                    }
                    Err(Failure::from(error))
                }
            }
        })
        .await?
    }

    /// A Claude provider's sign-in belongs to its name: the directory that holds it is named by the
    /// name. A rename whose old name holds a sign-in would sign the provider out (or, onto a name
    /// that holds one, into another account), so it is refused before anything is written.
    async fn check_rename_keeps_the_sign_in(
        &self,
        save: &workbench_protocol::namespaces::settings::SaveProvider,
    ) -> Result<(), Failure> {
        let Some(original) = save.original_name.clone() else {
            return Ok(());
        };
        let name = save.provider.name().to_owned();
        let claude = save.provider.draft_sign_in_method() == Some(LoginMethod::ClaudeAgentSdk);
        if original == name || !claude {
            return Ok(());
        }
        let dir = self.store.dir().to_path_buf();
        let held = Self::blocking(move || {
            [original, name].iter().any(|name| {
                std::fs::symlink_metadata(
                    providers::provider::claude_agent_sdk::ManagedProfile::locate(&dir, name).dir(),
                )
                .is_ok()
            })
        })
        .await?;
        if held {
            return Err(Failure {
                code: ErrorCode::Conflict,
                message: RENAME_KEEPS_SIGN_IN.into(),
            });
        }
        Ok(())
    }

    /// A sign-in kept for a provider that is not saved yet, before the save writes anything: it
    /// must be kept still, be of the kind of this provider, and be able to become the sign-in of
    /// the name it is saved under. The save's own checks (revision, name) come first. What was
    /// judged is returned: the save writes and takes exactly that.
    async fn check_sign_in(
        &self,
        save: &workbench_protocol::namespaces::settings::SaveProvider,
        login_id: &OperationId,
    ) -> Result<CheckedSignIn, Failure> {
        let store = self.store.clone();
        let (expected, original, provider) = (
            save.expected_revision.clone(),
            save.original_name.clone(),
            save.provider.clone(),
        );
        Self::blocking(move || store.precheck_save(&expected, original.as_deref(), &provider))
            .await?
            .map_err(Failure::from)?;
        let gone = || Failure {
            code: ErrorCode::NotFound,
            message: SIGN_IN_NOT_KEPT.into(),
        };
        let Some(drafts) = self.drafts.get().cloned() else {
            return Err(gone());
        };
        let (login_id, name) = (login_id.clone(), save.provider.name().to_owned());
        let expected_method = save.provider.draft_sign_in_method();
        let verdict = Self::blocking(move || {
            drafts.with_held(&login_id, |held| {
                let method = held.method();
                let account = held.target_account().map(str::to_owned);
                if Some(method) != expected_method
                    || (method == LoginMethod::Codex && account.is_none())
                {
                    return Err(None);
                }
                held.precheck(&name).map_err(Some)?;
                Ok(CheckedSignIn { method, account })
            })
        })
        .await?;
        match verdict {
            None => Err(gone()),
            Some(Ok(checked)) => Ok(checked),
            Some(Err(None)) => Err(Failure {
                code: ErrorCode::InvalidRequest,
                message: "the sign-in is not one of this kind of provider".into(),
            }),
            Some(Err(Some(auth::KeepRefusal::Failed))) => Err(Failure {
                code: ErrorCode::StorageUnavailable,
                message: "the sign-in could not be checked".into(),
            }),
            Some(Err(Some(_))) => Err(Failure {
                code: ErrorCode::Conflict,
                message: SIGN_IN_OTHER_ACCOUNT.into(),
            }),
        }
    }

    /// Makes the sign-in kept for `login_id` the sign-in of the provider `name` that was just
    /// saved, and drops it whatever happens. Only what `checked` judged is taken. The words of
    /// what went wrong, if anything did.
    async fn keep_sign_in(
        &self,
        login_id: &OperationId,
        name: &str,
        checked: CheckedSignIn,
    ) -> Option<String> {
        let held = self.drafts.get()?.take_if(login_id, |held| {
            held.method() == checked.method && held.target_account() == checked.account.as_deref()
        });
        let lost = || Some(SIGN_IN_NOT_SAVED.to_owned());
        let Some(held) = held else {
            return lost();
        };
        let name = name.to_owned();
        match Self::blocking(move || held.commit(&name)).await {
            Ok(Ok(())) => None,
            _ => lost(),
        }
    }

    /// The models the sign-in kept for `login_id` reported: nothing is started and nothing is
    /// asked of anyone.
    fn sign_in_models(
        &self,
        operation_id: OperationId,
        provider: String,
        login_id: &OperationId,
    ) -> Result<Done, Failure> {
        let models = self
            .drafts
            .get()
            .and_then(|drafts| drafts.models(login_id))
            .ok_or_else(|| Failure {
                code: ErrorCode::NotFound,
                message: SIGN_IN_NOT_KEPT.into(),
            })?;
        let candidates = provider_models::candidates(operation_id, provider, models.into());
        Ok(self.keep_candidates(candidates))
    }

    /// Keeps what a fetch found for as long as its operation is retained.
    fn keep_candidates(&self, candidates: ProviderModelCandidates) -> Done {
        let mut state = lock(&self.state);
        let State {
            operations, found, ..
        } = &mut *state;
        found.retain(|kept| operations.get(&kept.operation_id).is_some());
        found.push(candidates);
        Done {
            revision: None,
            message: None,
        }
    }

    /// Ask the provider of a draft that holds its own sign-in for its models. The wait ends,
    /// without an answer, once the host starts to stop.
    async fn held_sign_in_models(
        &self,
        operation_id: OperationId,
        provider: String,
        key: &str,
        store: Arc<dyn sandbox::CredentialStore>,
    ) -> Result<Done, Failure> {
        let stopping = || Failure {
            code: ErrorCode::Draining,
            message: "the core is stopping".into(),
        };
        let gate = self.tasks.producer_gate();
        if gate.is_closed() {
            return Err(stopping());
        }
        let profile = draft::held_codex_profile(key).ok_or_else(|| Failure {
            code: ErrorCode::Internal,
            message: "the provider could not be set up".into(),
        })?;
        let asked = (self.model_fetch.fetcher)(
            provider.clone(),
            profile,
            draft::FetchCredential::Held(store),
        );
        let answer = tokio::select! {
            biased;
            () = auth::producers_closed(gate) => return Err(stopping()),
            answer = tokio::time::timeout(self.model_fetch.timeout, asked) => answer,
        };
        let candidates =
            provider_models::candidates(operation_id, provider, answered_models(answer)?);
        Ok(self.keep_candidates(candidates))
    }

    /// Ask the provider for its models. The file is read once to take the
    /// profile; the network wait holds no lock, so saves go on meanwhile, and it
    /// ends at the deadline whatever the provider does.
    async fn fetch_provider_models(
        &self,
        fetch: workbench_protocol::namespaces::settings::FetchProviderModels,
    ) -> Result<Done, Failure> {
        if let Some(login_id) = &fetch.sign_in {
            let held = self.drafts.get().and_then(|drafts| {
                drafts
                    .with_held(login_id, |held| held.draft_credential())
                    .flatten()
            });
            let (operation_id, provider) = (fetch.operation_id.clone(), fetch.provider.clone());
            return match held {
                Some((key, store)) => {
                    self.held_sign_in_models(operation_id, provider, &key, store)
                        .await
                }
                None => self.sign_in_models(operation_id, provider, login_id),
            };
        }
        let store = self.store.clone();
        let (profile, credential, key) = match &fetch.draft {
            Some(draft) => {
                let Some(profile) = draft::profile_of(&draft.input) else {
                    return Err(Failure {
                        code: ErrorCode::InvalidRequest,
                        message: "the provider address must start with http:// or https://".into(),
                    });
                };
                let key = draft.api_key.expose().to_owned();
                (
                    profile,
                    draft::FetchCredential::Draft(sandbox::Secret::from(key.clone())),
                    Some(key),
                )
            }
            None => {
                let (expected, name) = (fetch.expected_revision.clone(), fetch.provider.clone());
                let profile = Self::blocking(move || store.provider_at(&expected, &name))
                    .await?
                    .map_err(Failure::from)?;
                (profile, draft::FetchCredential::Saved, None)
            }
        };
        let asked = (self.model_fetch.fetcher)(fetch.provider.clone(), profile, credential);
        let found = answered_models(tokio::time::timeout(self.model_fetch.timeout, asked).await)?;
        let mut candidates = provider_models::candidates(fetch.operation_id, fetch.provider, found);
        if let Some(key) = &key {
            draft::without_key(&mut candidates, key);
        }
        Ok(self.keep_candidates(candidates))
    }

    /// Keeps what the provider save `id` did to the routes until its operation leaves the table.
    fn keep_route_append(&self, id: OperationId, routes: store::RouteAppendPlan) {
        let entry = routes.into_report(id);
        let mut state = lock(&self.state);
        let State {
            operations,
            route_appends,
            ..
        } = &mut *state;
        route_appends.retain(|(_, kept)| operations.get(&kept.operation_id).is_some());
        route_appends.push(entry);
    }

    fn finish(
        &self,
        id: &OperationId,
        outcome: Result<Done, Failure>,
        written: Option<SettingsRevision>,
    ) {
        let view = {
            let mut state = lock(&self.state);
            let routes = state
                .route_appends
                .iter()
                .find(|(_, report)| &report.operation_id == id)
                .map(|(summary, _)| *summary);
            state.operations.update(id, |view| {
                view.route_append = routes;
                match outcome {
                    Ok(done) => {
                        view.operation.state = OperationState::Ready;
                        view.revision = done.revision;
                        view.message = done.message;
                    }
                    Err(failure) => {
                        view.operation.state = OperationState::Failed { code: failure.code };
                        view.message = Some(failure.message);
                        view.revision = written;
                    }
                }
            })
        };
        if let Some(view) = view {
            self.publish(SettingsEvent::SettingsOperationCompleted { operation: view });
        }
    }
}

/// Saves `text` as the configuration file of `dir` through the settings writer, as a verified
/// local human.
#[cfg(test)]
pub(crate) fn save_as_owner_for_test(dir: &std::path::Path, text: &str) {
    use workbench_protocol::{
        envelope::{Provenance, Surface},
        ids::ClientId,
    };
    let (authority, _lease) = workbench_authority::test_support::local();
    let person = Provenance::human(Surface::Desktop, ClientId::new("owner").unwrap());
    let proof = crate::issue_submission::verified_local(&workbench_authority::IngressContext::new(
        person, authority,
    ))
    .expect("a local proof");
    let store = ConfigStore::new(dir.to_path_buf(), Arc::new(config::Config::default()));
    let revision = store.revision().expect("revision");
    store
        .save_document(&revision, text, Some(&proof))
        .expect("save");
}

#[cfg(test)]
mod auto_apply_tests;
#[cfg(test)]
mod codex_sign_in_tests;
#[cfg(test)]
mod discord_tests;
#[cfg(test)]
mod tests;
