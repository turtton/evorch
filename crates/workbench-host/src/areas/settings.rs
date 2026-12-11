//! Host service of the `settings` area (PR 10): the configuration file as a
//! client sees it, the saves that change it and the reload that makes the
//! running core follow it.
//!
//! A client never writes the file or the credential store. It quotes the
//! revision it read; the core compares that with the file inside one writer
//! lock, together with the restart-target guard and the write, so two saves
//! quoting the same revision end as one success and one `stale_revision`.
//! *Saved* (the file) and *applied* (the models the runs use) are kept apart:
//! a save does not touch what a run already sent, and
//! `reload_models` recomposes the models the requests that follow use (the next
//! request of a running conversation included).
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
pub(crate) mod initial_routing;
pub(in crate::areas) mod operations;
mod project_profile;
pub mod provider_models;
pub(in crate::areas) mod store;

use super::{AreaHandles, ProjectionSource, ReloadModels};
use crate::bootstrap::BootstrapError;
use crate::bootstrap::restart::HostCommandPermit;
use operations::{Lookup, Operations, Tracked, digest_of};
use provider_models::{FetchFailure, ModelFetch};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use store::{ConfigStore, SaveError, revision_of};
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    events::UiEvent,
    ids::OperationId,
    namespaces::settings::{
        MAX_MESSAGE_BYTES, MAX_OPERATIONS, ProviderModelCandidates, SettingsCommand, SettingsEvent,
        SettingsOperationView, SettingsRevision, SettingsSnapshot,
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
}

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
    state: Mutex<State>,
    quota_changed: tokio::sync::watch::Sender<u64>,
    /// One writer at a time, held across compare, check and write.
    writer: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    before_snapshot_publish: Mutex<Option<tests::PublishHook>>,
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

fn unstored() -> Failure {
    Failure {
        code: ErrorCode::StorageUnavailable,
        message: "the key could not be stored; the settings were not saved".into(),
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

/// `provider` with `account` as the keychain account of its Management key.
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

/// Whether `account` is spelled as [`new_key_account`] spells the accounts the core names.
fn is_core_named(account: &str) -> bool {
    account.strip_prefix("evorch-").is_some_and(|id| {
        id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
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
            SaveError::IncludeList => Self {
                code: ErrorCode::PermissionDenied,
                message: "Changing the include list of config.toml requires a verified local human"
                    .into(),
            },
            SaveError::Io(message) => Self {
                code: ErrorCode::StorageUnavailable,
                message,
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
            model_fetch: ModelFetch::production(handles.credentials.clone()),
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
        let bindings = bindings::SavedBindings::of(&saved);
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
                }),
                writer: Arc::default(),
                quota_changed: tokio::sync::watch::channel(0).0,
                #[cfg(test)]
                before_snapshot_publish: Mutex::default(),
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
            };
            state.operations.insert(view.clone(), digest)?;
            if state
                .initial_routing
                .as_ref()
                .is_some_and(|preview| state.operations.get(&preview.view.prepare_id).is_none())
            {
                state.initial_routing = None;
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
        Ok(lock(&self.inner()?.state).snapshot.clone())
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
            SettingsCommand::SaveDocument(save) => {
                let store = self.store.clone();
                let guard = self.writer.clone().lock_owned().await;
                let revision = Self::blocking(move || {
                    let _writer = guard;
                    store.save_document(&save.expected_revision, &save.text, verified.as_ref())
                })
                .await?
                .map_err(Failure::from)?;
                self.reread().await?;
                Ok(Done {
                    revision: Some(revision),
                    message: None,
                })
            }
            SettingsCommand::SaveProvider(save) => {
                let store = self.store.clone();
                // Held through the re-read: a reload (which needs this lock) cannot
                // change what is applied between the write and the decision below.
                let _writer = self.writer.clone().lock_owned().await;
                let expected = save.expected_revision.clone();
                let replaced = self.replaced_management_account(&save).await;
                let saved = if save.api_key.is_some() || save.management_key.is_some() {
                    self.save_provider_with_keys(*save).await?
                } else {
                    Self::blocking(move || {
                        store.save_provider(
                            &save.expected_revision,
                            save.original_name.as_deref(),
                            &save.provider,
                        )
                    })
                    .await?
                    .map_err(Failure::from)?
                };
                self.forget_management_key(replaced, &saved.revision).await;
                // A save that changes nothing the runs use (the quota switch) leaves
                // them as applied as they were: no reload is waiting for it.
                self.reread_applying(
                    saved
                        .models_unchanged
                        .then(|| (expected, saved.revision.clone())),
                )
                .await?;
                Ok(Done {
                    revision: Some(saved.revision),
                    message: None,
                })
            }
            SettingsCommand::SaveProviderRequestLimit(save) => {
                let store = self.store.clone();
                let _writer = self.writer.clone().lock_owned().await;
                let expected = save.expected_revision.clone();
                let saved = Self::blocking(move || {
                    store.save_request_limit(
                        &save.expected_revision,
                        &save.name,
                        save.max_concurrent_requests,
                    )
                })
                .await?
                .map_err(Failure::from)?;
                self.reread_applying(
                    saved
                        .models_unchanged
                        .then(|| (expected, saved.revision.clone())),
                )
                .await?;
                Ok(Done {
                    revision: Some(saved.revision),
                    message: None,
                })
            }
            SettingsCommand::FetchProviderModels(fetch) => self.fetch_provider_models(fetch).await,
            SettingsCommand::PrepareInitialRouting(_) => unreachable!("handled in run"),
            SettingsCommand::ResolveInitialRouting(_) => unreachable!("handled in run"),
            SettingsCommand::DeleteProvider(delete) => {
                let store = self.store.clone();
                let guard = self.writer.clone().lock_owned().await;
                let revision = Self::blocking(move || {
                    let _writer = guard;
                    store.delete_provider(&delete.expected_revision, &delete.name)
                })
                .await?
                .map_err(Failure::from)?;
                self.reread().await?;
                Ok(Done {
                    revision: Some(revision),
                    message: None,
                })
            }
            SettingsCommand::ReloadModels(_) => self.reload_models().await,
            SettingsCommand::SaveFeatureSettings(save) => {
                self.save_feature_settings(save, verified).await
            }
            SettingsCommand::SaveRouting(save) => {
                let expected = save.expected_revision.clone();
                self.save_binding_edit(
                    &expected,
                    verified,
                    vec![save.profile.clone()],
                    move |text| bindings::save_routing_text(text, &save),
                )
                .await
            }
            SettingsCommand::DeleteRoute(delete) => {
                let expected = delete.expected_revision.clone();
                self.save_binding_edit(
                    &expected,
                    verified,
                    vec![delete.profile.clone()],
                    move |text| bindings::delete_route_text(text, &delete),
                )
                .await
            }
            SettingsCommand::SaveRoleBinding(save) => {
                let expected = save.expected_revision.clone();
                self.save_binding_edit(
                    &expected,
                    verified,
                    vec![save.profile.clone()],
                    move |text| bindings::save_role_text(text, &save),
                )
                .await
            }
            SettingsCommand::CreateRoleProfile(create) => {
                let expected = create.expected_revision.clone();
                self.save_binding_edit(
                    &expected,
                    verified,
                    vec![create.name.trim().to_owned()],
                    move |text| bindings::create_profile_text(text, &create),
                )
                .await
            }
            SettingsCommand::DeleteRoleProfile(delete) => {
                let expected = delete.expected_revision.clone();
                self.save_binding_edit(
                    &expected,
                    verified,
                    vec![delete.name.clone()],
                    move |text| bindings::delete_profile_text(text, &delete),
                )
                .await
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

    /// One edit of the text of the file by a Routing, Agent roles or role profile command. It
    /// takes the checks of every settings save and adds none: the writer lock, the revision,
    /// the restart targets and the strict load of the layered result, then the re-read. It
    /// does not apply anything.
    async fn save_binding_edit(
        &self,
        expected: &SettingsRevision,
        verified: Option<crate::issue_submission::VerifiedLocal>,
        guarded_profiles: Vec<String>,
        edit: impl FnOnce(&str) -> Result<String, SaveError> + Send + 'static,
    ) -> Result<Done, Failure> {
        let store = self.store.clone();
        let guard = self.writer.clone().lock_owned().await;
        let quoted = expected.clone();
        let revision = Self::blocking(move || {
            let _writer = guard;
            store.save_edited(
                &quoted,
                verified.as_ref(),
                |text, _| {
                    store.refuse_included_profiles(text, &guarded_profiles)?;
                    edit(text)
                },
                |_| Ok(()),
            )
        })
        .await?
        .map_err(Failure::from)?;
        self.reread().await?;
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
            (
                store.snapshot_of(&saved, applied.as_ref()),
                bindings::SavedBindings::of(&saved),
                store.profile_names(),
            )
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

    /// Save a provider together with the keys typed for it, under the writer lock the caller holds:
    /// the API key of a new provider, and the Management key of an OpenRouter provider (a new or
    /// an edited one).
    ///
    /// The core names each keychain account (a fresh 128-bit name, so nothing else knows it
    /// yet) and refuses one that holds a value or that a profile already references. The keys are
    /// stored before the file is written, so the file never names an account without a key. A
    /// failed or unknown store leaves the file alone and removes only what this save stored; a
    /// failed write of the file removes the keys this save stored.
    async fn save_provider_with_keys(
        &self,
        save: workbench_protocol::namespaces::settings::SaveProvider,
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
        for key in [&save.api_key, &save.management_key].into_iter().flatten() {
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
            named.push((account, sandbox::Secret::from(key.expose().to_owned())));
        }
        if named.len() == 2 && named[0].0 == named[1].0 {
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
                    let removed = stored.iter().all(|done| credentials.delete(done).is_ok());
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
            match store.save_provider(&expected, original_name.as_deref(), &provider) {
                Ok(saved) => Ok(saved),
                Err(error) => {
                    if !stored.iter().all(|done| credentials.delete(done).is_ok()) {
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

    /// The keychain account the Management key of the provider a save replaces names, when the
    /// core named it: after the save, that key is removed unless a profile still refers to it.
    async fn replaced_management_account(
        &self,
        save: &workbench_protocol::namespaces::settings::SaveProvider,
    ) -> Option<String> {
        use workbench_protocol::namespaces::settings::ProviderKind;
        let name = save.original_name.clone()?;
        if save.provider.provider_kind() != ProviderKind::Openrouter {
            return None;
        }
        let (store, expected) = (self.store.clone(), save.expected_revision.clone());
        let profile = Self::blocking(move || store.provider_at(&expected, &name))
            .await
            .ok()?
            .ok()?;
        match profile.management_credential? {
            config::CredentialRefConfig::Keyring { account, .. } if is_core_named(&account) => {
                Some(account)
            }
            _ => None,
        }
    }

    /// Remove the Management key a save replaced or removed, once no profile refers to its
    /// account. A key that is kept or that a person named is left alone; a failure leaves the key
    /// where it is (the settings are saved either way).
    async fn forget_management_key(&self, replaced: Option<String>, revision: &SettingsRevision) {
        let (Some(account), Some(credentials)) = (replaced, self.credentials.get().cloned()) else {
            return;
        };
        let (store, revision) = (self.store.clone(), revision.clone());
        let _ = Self::blocking(move || {
            if store.account_in_use(&revision, &account).unwrap_or(true) {
                return;
            }
            let _ = credentials.delete(&account);
        })
        .await;
    }

    /// Ask the provider for its models. The file is read once to take the
    /// profile; the network wait holds no lock, so saves go on meanwhile, and it
    /// ends at the deadline whatever the provider does.
    async fn fetch_provider_models(
        &self,
        fetch: workbench_protocol::namespaces::settings::FetchProviderModels,
    ) -> Result<Done, Failure> {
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
        let found = match tokio::time::timeout(self.model_fetch.timeout, asked).await {
            Ok(Ok(models)) => models,
            Ok(Err(FetchFailure::Unsupported)) => {
                return Err(Failure {
                    code: ErrorCode::UnsupportedCapability,
                    message: "this kind of provider cannot list its models".into(),
                });
            }
            Ok(Err(FetchFailure::Failed(message))) => {
                return Err(Failure {
                    code: ErrorCode::Internal,
                    message: sanitize(&message),
                });
            }
            Err(_) => {
                return Err(Failure {
                    code: ErrorCode::Internal,
                    message: "the provider did not answer in time".into(),
                });
            }
        };
        let mut candidates = provider_models::candidates(fetch.operation_id, fetch.provider, found);
        if let Some(key) = &key {
            draft::without_key(&mut candidates, key);
        }
        let mut state = lock(&self.state);
        let State {
            operations, found, ..
        } = &mut *state;
        found.retain(|kept| operations.get(&kept.operation_id).is_some());
        found.push(candidates);
        Ok(Done {
            revision: None,
            message: None,
        })
    }

    fn finish(
        &self,
        id: &OperationId,
        outcome: Result<Done, Failure>,
        written: Option<SettingsRevision>,
    ) {
        let view = {
            let mut state = lock(&self.state);
            state.operations.update(id, |view| match outcome {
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
            })
        };
        if let Some(view) = view {
            self.publish(SettingsEvent::SettingsOperationCompleted { operation: view });
        }
    }
}

#[cfg(test)]
mod discord_tests;
#[cfg(test)]
mod tests;
