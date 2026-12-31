//! Host service of the `auth` area (PR 10): which credentials exist, saving and
//! deleting a key, and the browser logins of the subscription providers.
//!
//! The core is the only place a credential is written. A secret reaches this
//! service inside a command and goes straight to the credential store: it is
//! never put in an operation, an event, a log line or the digest that tells a
//! repeated request from a new one.
//!
//! A login has three sections. Preparing it (the URL, the loopback listener)
//! and exchanging the callback for credentials run under the restart permit
//! the command was accepted with, or one taken again for the exchange. The
//! section between them waits for a person and holds no permit: a planned
//! restart or shutdown ends it as `Cancelled(Restart | Shutdown)` without
//! waiting, and if the gate refuses at the exchange nothing is written.
mod claude_sdk;
mod cloud;
mod codex_draft;
mod discord;
mod draft_sign_ins;
mod login;
mod provider_logins;

pub use claude_sdk::{AdjustSignIn, ClaudeSdk};
pub use codex_draft::CODEX_DRAFT_LOG_TARGET;
#[cfg(any(test, feature = "test-support"))]
pub use codex_draft::RearmPause;
pub(crate) use codex_draft::producers_closed;
pub use draft_sign_ins::{DRAFT_LIFETIME, DraftSignIns, HeldSignIn, KeepRefusal};
pub use login::{
    BoxFuture, Callback, CodexDraftTarget, LoginFailure, LoginFlow, LoginStarter, SdkTarget,
};
pub use provider_logins::ProviderLogins;

use super::{
    AreaHandles, AreaTasks, ProjectionSource, StopSignal,
    settings::operations::{Lookup, Operations, Tracked, digest_of},
    settings::store::{credential_ref, provider_kind},
};
use crate::bootstrap::BootstrapError;
use crate::bootstrap::restart::{
    CommandAccess, HostCommandPermit, HostRestartGate, HostRestartPhase,
};
use codex_draft::{Before, DraftLoginGuard};
use login::Session;
use sandbox::{CredentialStore, Secret};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    events::UiEvent,
    ids::OperationId,
    namespaces::auth::{
        AuthCommand, AuthEvent, AuthOperationKind, AuthOperationView, AuthStatus, CloudTokenState,
        CredentialFingerprint, CredentialSlot, CredentialState, LoginInputOutcome,
        LoginInputRejection, LoginMethod, LoginPhase, LoginView, MAX_OPERATIONS, MAX_SLOTS,
        SdkSlotSource, SdkSlotView,
    },
    operation::{CancelReason, OperationState, OperationView},
    wire::Revision,
};

/// How long a login waits for the person.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

impl Tracked for AuthOperationView {
    fn operation(&self) -> &OperationView {
        &self.operation
    }

    fn operation_mut(&mut self) -> &mut OperationView {
        &mut self.operation
    }
}

/// The `auth` service, reached from `ingress/namespaces/auth.rs` as
/// `self.areas.auth`. Without handles (the unwired form) every operation is
/// refused.
#[derive(Default, Clone)]
pub struct AuthArea {
    inner: Option<Arc<Inner>>,
}

/// What a service needs, all of it from the bootstrap's handles except the
/// starter, which production fills with [`ProviderLogins`].
pub struct AuthParts {
    pub config_dir: std::path::PathBuf,
    /// The configuration the core started with.
    pub startup: Arc<config::Config>,
    pub credentials: Arc<dyn CredentialStore>,
    pub tasks: AreaTasks,
    pub source: ProjectionSource,
    pub starter: Arc<dyn LoginStarter>,
    pub login_timeout: Duration,
    /// What the Claude Agent SDK profiles of this core are signed in with; the one the starter
    /// drives (see [`ProviderLogins::with_claude_sdk`]).
    pub claude_sdk: Arc<ClaudeSdk>,
}

struct Profile {
    name: String,
    kind: config::ProviderTypeConfig,
    credential: config::CredentialRefConfig,
    /// The login this profile offers: that of its kind, but for a Claude subscription profile that
    /// uses the Agent SDK (the browser login of the pinned Claude Code, or none when its
    /// configuration file sets it up).
    login: Option<LoginMethod>,
    /// How the Agent SDK is set up for this Claude subscription profile (see [`sdk_class`]).
    sdk: Option<SdkClass>,
}

/// How a Claude subscription profile is set up, as the credential screens see it. A judgement of
/// its own, apart from the backend a new run starts on and the launch material a run already on
/// the SDK needs: the three read the same configuration and answer different questions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SdkClass {
    /// New runs use the SDK and the configuration file holds its launch material (`sdk_live` or
    /// `backend = agent-sdk`): nothing is signed in from here.
    ConfigFile,
    /// New runs use the SDK and nothing in the configuration sets it up: the managed sign-in.
    Managed,
}

fn sdk_class(profile: &config::ProviderProfileConfig) -> Option<SdkClass> {
    Some(match profile.new_run_backend()? {
        config::SubscriptionBackend::AgentSdk if profile.sdk_setup().is_some() => {
            SdkClass::ConfigFile
        }
        config::SubscriptionBackend::AgentSdk => SdkClass::Managed,
    })
}

impl Profile {
    /// Whether the credential of this profile is the SDK's own: never the keychain's.
    fn uses_sdk(&self) -> bool {
        self.sdk.is_some()
    }

    fn copy(&self) -> Self {
        Self {
            name: self.name.clone(),
            kind: self.kind,
            credential: self.credential.clone(),
            login: self.login,
            sdk: self.sdk,
        }
    }
}

struct Inner {
    config_dir: std::path::PathBuf,
    /// Names the targets and bots of the Discord token operations; absent in a core without it.
    discord_editor: std::sync::OnceLock<Arc<crate::discord::editor::DiscordEditor>>,
    startup: Arc<config::Config>,
    credentials: Arc<dyn CredentialStore>,
    tasks: AreaTasks,
    source: ProjectionSource,
    starter: Arc<dyn LoginStarter>,
    login_timeout: Duration,
    claude_sdk: Arc<ClaudeSdk>,
    fingerprint_key: Arc<FingerprintKey>,
    /// Where the sign-ins of providers that are not saved are kept; set by `bind_sign_in`.
    drafts: std::sync::OnceLock<Arc<DraftSignIns>>,
    state: Mutex<State>,
    /// Orders the cloud token operations (see `cloud.rs`). Held on a blocking thread only.
    cloud_lock: Mutex<()>,
}

struct State {
    operations: Operations<AuthOperationView>,
    status: AuthStatus,
    profiles: Vec<Profile>,
    sessions: HashMap<OperationId, Arc<Session>>,
    /// Logins accepted whose session is not built yet (the profile is being
    /// read and the flow prepared on the operation task).
    starting: HashMap<OperationId, Start>,
    /// The guards of the Codex draft logins, kept from before their operation is registered for
    /// as long as it is retained.
    codex_guards: HashMap<OperationId, Arc<DraftLoginGuard>>,
    /// What the last cloud token operation learned.
    cloud: CloudTokenState,
}

struct Start {
    profile: String,
    cancelled: bool,
}

/// What a login is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginTarget {
    Saved,
    DraftCodex,
    DraftClaude,
}

impl LoginTarget {
    fn of(draft: Option<&workbench_protocol::namespaces::settings::ProviderInput>) -> Self {
        match draft {
            None => Self::Saved,
            Some(draft) if draft.draft_sign_in_method() == Some(LoginMethod::Codex) => {
                Self::DraftCodex
            }
            Some(_) => Self::DraftClaude,
        }
    }

    /// Its part of the digest: the same id for another target is another request.
    const fn tag(self) -> &'static [u8] {
        match self {
            Self::Saved => b"saved",
            Self::DraftCodex => b"draft:codex",
            Self::DraftClaude => b"draft:claude",
        }
    }
}

/// Shown with a finished Codex sign-out when the provider could not confirm the revocation.
const REVOCATION_UNCONFIRMED: &str = "Signed out on this device, but evorch couldn't confirm that access was revoked. You can disconnect evorch in your ChatGPT settings.";

/// What an accepted command answers.
pub enum Submitted {
    Operation {
        view: AuthOperationView,
        /// The same operation id and request were accepted before.
        already_applied: bool,
    },
    LoginInput(LoginInputOutcome),
}

struct Failure {
    code: ErrorCode,
    message: &'static str,
}

fn error(code: ErrorCode, message: &str, retry: RetryAdvice) -> WorkbenchError {
    WorkbenchError::new(code, message, retry)
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn options(dir: &std::path::Path) -> config::LoadOptions {
    config::LoadOptions {
        user_config_dir: Some(dir.to_path_buf()),
        read_env: false,
        ..Default::default()
    }
}

/// The providers of the file at `dir`, or why it cannot be read. What the core started with is no
/// answer to "what does the file say now".
fn load_profiles(dir: &std::path::Path) -> Result<Vec<Profile>, config::ConfigError> {
    config::Config::load_unresolved(&options(dir)).map(|config| profiles_of(&config))
}

fn read_profiles(dir: &std::path::Path, startup: &config::Config) -> Vec<Profile> {
    load_profiles(dir).unwrap_or_else(|_| profiles_of(startup))
}

fn profiles_of(config: &config::Config) -> Vec<Profile> {
    config
        .providers
        .iter()
        .map(|(name, profile)| Profile {
            name: name.clone(),
            kind: profile.provider_type,
            credential: profile.credential.clone(),
            login: login_of(profile),
            sdk: sdk_class(profile),
        })
        .collect()
}

/// The login of `profile`: that of its kind, except that a Claude subscription profile that starts
/// new runs on the SDK signs in with the pinned Claude Code (managed) or offers none (set up by
/// hand in the configuration file): nothing here starts a keychain login or a token refresh for it.
fn login_of(profile: &config::ProviderProfileConfig) -> Option<LoginMethod> {
    match sdk_class(profile) {
        Some(SdkClass::Managed) => Some(LoginMethod::ClaudeAgentSdk),
        Some(SdkClass::ConfigFile) => None,
        None => login_method(profile.provider_type),
    }
}

/// What the subscription login of `kind` is, if it has one.
fn login_method(kind: config::ProviderTypeConfig) -> Option<LoginMethod> {
    match kind {
        config::ProviderTypeConfig::OpenAiCodex => Some(LoginMethod::Codex),
        config::ProviderTypeConfig::Cursor => Some(LoginMethod::Cursor),
        _ => None,
    }
}

fn account_of(credential: &config::CredentialRefConfig) -> Option<&str> {
    match credential {
        config::CredentialRefConfig::Keyring { account, .. } => Some(account),
        config::CredentialRefConfig::Env { .. } => None,
    }
}

/// The keychain account of the provider `name` among `profiles`, and its kind.
fn key_account_in(
    profiles: &[Profile],
    name: &str,
) -> Result<(String, config::ProviderTypeConfig), Failure> {
    let profile = profiles.iter().find(|p| p.name == name).ok_or(Failure {
        code: ErrorCode::NotFound,
        message: "unknown profile",
    })?;
    if profile.uses_sdk() {
        return Err(Failure {
            code: ErrorCode::InvalidRequest,
            message: "this provider signs in with its own Sign in, not with a stored key",
        });
    }
    let account = account_of(&profile.credential).ok_or(Failure {
        code: ErrorCode::InvalidRequest,
        message: "this profile reads its key from an environment variable",
    })?;
    Ok((account.to_owned(), profile.kind))
}

fn expiry(kind: config::ProviderTypeConfig, secret: &str) -> Option<u64> {
    if kind == config::ProviderTypeConfig::OpenAiCodex {
        // A stored session that can serve requests: a registration without a session, one without
        // the plan scope, an old-format or unreadable record is a login that has to be made again.
        return match providers::provider::codex::siwc::CodexRecord::parse(Some(secret)) {
            providers::provider::codex::siwc::CodexRecord::Some(record)
                if record.has_plan_scope() =>
            {
                record.tokens.map(|tokens| tokens.expires_at)
            }
            _ => None,
        };
    }
    let value: serde_json::Value = serde_json::from_str(secret).ok()?;
    match kind {
        config::ProviderTypeConfig::AnthropicSubscription | config::ProviderTypeConfig::Cursor => {
            value.get("expires_at")?.as_u64()
        }
        _ => None,
    }
}

/// The slot of a profile of the Agent SDK: its own sign-in, never a keychain entry. Nothing here
/// reads a credential store; the managed state is what its directory says now.
fn sdk_slot(profile: &Profile, sdk: &ClaudeSdk) -> CredentialSlot {
    let managed = profile.sdk == Some(SdkClass::Managed);
    let (state, problem) = if managed {
        match sdk.problem_of(&profile.name) {
            Some(problem) => (CredentialState::Missing, Some(problem)),
            None => match sdk.readiness(&profile.name) {
                providers::provider::claude_agent_sdk::Readiness::Ready(_) => (
                    CredentialState::Present {
                        expires_at_unix: None,
                    },
                    None,
                ),
                _ => (CredentialState::Missing, None),
            },
        }
    } else {
        (CredentialState::Unknown, None)
    };
    CredentialSlot {
        sdk: Some(SdkSlotView {
            source: if managed {
                SdkSlotSource::Managed
            } else {
                SdkSlotSource::ConfigFile
            },
            problem,
        }),
        profile: profile.name.clone(),
        kind: provider_kind(profile.kind),
        storage: credential_ref(&profile.credential),
        state,
        login: profile.login.filter(|_| problem.is_none()),
        fingerprint: None,
    }
}

/// Read the state of every slot. Blocks on the credential store. `key` is the core's
/// fingerprint key (see [`fingerprint`]).
fn read_slots(
    profiles: &[Profile],
    credentials: &dyn CredentialStore,
    key: &FingerprintKey,
    sdk: &ClaudeSdk,
) -> Vec<CredentialSlot> {
    profiles
        .iter()
        .take(MAX_SLOTS)
        .map(|profile| {
            if profile.uses_sdk() {
                return sdk_slot(profile, sdk);
            }
            let (state, fingerprint) = match &profile.credential {
                config::CredentialRefConfig::Keyring { account, .. } => {
                    match credentials.get(account) {
                        Ok(Some(secret)) => {
                            let expires_at_unix = expiry(profile.kind, secret.expose());
                            // Codex needs the ID token claims to identify the account.
                            if profile.kind == config::ProviderTypeConfig::OpenAiCodex
                                && expires_at_unix.is_none()
                            {
                                (CredentialState::Missing, None)
                            } else {
                                (
                                    CredentialState::Present { expires_at_unix },
                                    Some(fingerprint(
                                        key,
                                        StoredAt::Keyring(account),
                                        secret.expose().as_bytes(),
                                    )),
                                )
                            }
                        }
                        Ok(None) => (CredentialState::Missing, None),
                        Err(_) => (CredentialState::Unavailable, None),
                    }
                }
                config::CredentialRefConfig::Env { var } => {
                    match std::env::var_os(var).filter(|value| !value.is_empty()) {
                        Some(value) => (
                            CredentialState::Present {
                                expires_at_unix: None,
                            },
                            Some(fingerprint(
                                key,
                                StoredAt::Env(var),
                                value.as_encoded_bytes(),
                            )),
                        ),
                        None => (CredentialState::Missing, None),
                    }
                }
            };
            CredentialSlot {
                sdk: None,
                profile: profile.name.clone(),
                kind: provider_kind(profile.kind),
                storage: credential_ref(&profile.credential),
                state,
                login: profile.login,
                fingerprint,
            }
        })
        .collect()
}

/// The key of the credential fingerprints, drawn when the service is built: a fingerprint
/// only says whether the stored bytes changed within one run of the core, and cannot be
/// checked against a guessed secret by anyone without the key.
struct FingerprintKey([u8; 32]);

impl FingerprintKey {
    fn random() -> Self {
        let mut key = [0; 32];
        key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        Self(key)
    }
}

/// Where a credential is read from, as far as the store tells two apart: a keychain entry by
/// its account (the service is not part of the lookup), an environment variable by its name.
enum StoredAt<'a> {
    Keyring(&'a str),
    Env(&'a str),
}

/// Which credential `secret`, read from `at`, is: the first 64 bits of SHA-256 over the key,
/// the place and the bytes. The same bytes at the same place give the same value (two
/// profiles sharing one keychain account agree); any change to them (a sign-in, a renewed
/// token, another key) gives another, except by chance. The same bytes at another place give
/// another value too, so a client that can store a key cannot learn from the status whether it
/// equals the one stored elsewhere.
fn fingerprint(key: &FingerprintKey, at: StoredAt<'_>, secret: &[u8]) -> CredentialFingerprint {
    use sha2::{Digest, Sha256};
    let (kind, place): (&[u8], &str) = match at {
        StoredAt::Keyring(account) => (b"keyring", account),
        StoredAt::Env(var) => (b"env", var),
    };
    // Each variable-length part is preceded by its length, so no two inputs run together.
    let digest = Sha256::new()
        .chain_update(b"evorch credential fingerprint\0")
        .chain_update(key.0)
        .chain_update(kind)
        .chain_update((place.len() as u64).to_be_bytes())
        .chain_update(place.as_bytes())
        .chain_update((secret.len() as u64).to_be_bytes())
        .chain_update(secret)
        .finalize();
    CredentialFingerprint(u64::from_be_bytes(
        digest[..8]
            .try_into()
            .expect("a SHA-256 digest is 32 bytes"),
    ))
}

fn failure_code(failure: LoginFailure) -> ErrorCode {
    match failure {
        LoginFailure::PortBusy
        | LoginFailure::Network
        | LoginFailure::ClaudeUnreachable
        | LoginFailure::ClaudeBusy => ErrorCode::Busy,
        LoginFailure::Rejected
        | LoginFailure::Declined
        | LoginFailure::AccountMismatch
        | LoginFailure::PlanUsageNotAllowed
        | LoginFailure::ClaudeCodeRejected
        | LoginFailure::ClaudeExtraUsage
        | LoginFailure::ClaudeNoPlan
        | LoginFailure::ClaudeOtherAccount
        | LoginFailure::ClaudeRecordUnreadable
        | LoginFailure::ClaudeProviderChanged
        | LoginFailure::ClaudeNoBundle
        | LoginFailure::ClaudeUnsupportedSystem => ErrorCode::InvalidRequest,
        LoginFailure::Unavailable
        | LoginFailure::ClaudeCouldNotStart
        | LoginFailure::ClaudeNeedsRestart => ErrorCode::Internal,
        LoginFailure::ClaudeNotSaved => ErrorCode::StorageUnavailable,
        LoginFailure::StoreUnavailable | LoginFailure::StoreUnreadable => {
            ErrorCode::StorageUnavailable
        }
    }
}

impl AuthArea {
    pub(super) fn new(handles: &AreaHandles) -> Result<Self, BootstrapError> {
        let source = handles
            .source("auth")
            .map_err(|e| BootstrapError::from(e.message))?;
        let claude_sdk =
            ClaudeSdk::product(handles.config_dir.clone(), handles.spawn_ledger.clone());
        Ok(Self::with_parts(AuthParts {
            config_dir: handles.config_dir.clone(),
            startup: handles.config.clone(),
            credentials: handles.credentials.clone(),
            tasks: handles.tasks.clone(),
            source,
            starter: Arc::new(
                ProviderLogins::new(handles.credentials.clone())
                    .with_config_dir(handles.config_dir.clone())
                    .with_claude_sdk(claude_sdk.clone()),
            ),
            login_timeout: LOGIN_TIMEOUT,
            claude_sdk,
        }))
    }

    /// A service over `parts`; what the bootstrap does and what a test of the
    /// area does. The credential store is not read here: a keychain can stall,
    /// so the first `refresh_credentials` fills in the states. A profile of the Agent SDK has
    /// no keychain entry: its slot is what its own sign-in says.
    pub fn with_parts(parts: AuthParts) -> Self {
        let profiles = read_profiles(&parts.config_dir, &parts.startup);
        let slots = profiles
            .iter()
            .take(MAX_SLOTS)
            .map(|profile| {
                if profile.uses_sdk() {
                    return sdk_slot(profile, &parts.claude_sdk);
                }
                CredentialSlot {
                    sdk: None,
                    profile: profile.name.clone(),
                    kind: provider_kind(profile.kind),
                    storage: credential_ref(&profile.credential),
                    state: CredentialState::Unknown,
                    login: profile.login,
                    fingerprint: None,
                }
            })
            .collect();
        Self {
            inner: Some(Arc::new(Inner {
                config_dir: parts.config_dir,
                discord_editor: std::sync::OnceLock::new(),
                startup: parts.startup,
                credentials: parts.credentials,
                tasks: parts.tasks,
                source: parts.source,
                starter: parts.starter,
                login_timeout: parts.login_timeout,
                claude_sdk: parts.claude_sdk,
                fingerprint_key: Arc::new(FingerprintKey::random()),
                drafts: std::sync::OnceLock::new(),
                state: Mutex::new(State {
                    operations: Operations::new(MAX_OPERATIONS),
                    status: AuthStatus {
                        revision: Revision(0),
                        slots,
                    },
                    profiles,
                    sessions: HashMap::new(),
                    starting: HashMap::new(),
                    codex_guards: HashMap::new(),
                    cloud: CloudTokenState::Unchecked,
                }),
                cloud_lock: Mutex::new(()),
            })),
        }
    }

    /// Give the Discord token operations what they need to name targets and bots. Without it
    /// they are refused.
    pub fn set_discord_editor(&self, editor: Arc<crate::discord::editor::DiscordEditor>) {
        if let Some(inner) = &self.inner {
            let _ = inner.discord_editor.set(editor);
        }
    }

    fn inner(&self) -> Result<&Arc<Inner>, WorkbenchError> {
        self.inner.as_ref().ok_or_else(|| {
            error(
                ErrorCode::UnsupportedCapability,
                "credential management is not available in this host",
                RetryAdvice::Never,
            )
        })
    }

    /// Lets the Claude Agent SDK sign-in make a sign-in permanent under `writer` (the lock of the
    /// settings saves) and the sign-ins of providers that are not saved be kept in `drafts`.
    pub(crate) fn bind_sign_in(
        &self,
        writer: Arc<tokio::sync::Mutex<()>>,
        drafts: Arc<DraftSignIns>,
    ) {
        if let Some(inner) = &self.inner {
            let _ = inner.drafts.set(drafts.clone());
            inner
                .claude_sdk
                .bind(Arc::new(claude_sdk::Shared { writer, drafts }));
        }
    }

    /// Accept a command.
    ///
    /// # Errors
    /// `Conflict` for an id used by a different request or a second login of
    /// one profile, `NotFound` for an unknown profile or login,
    /// `InvalidRequest` for a profile the command does not fit,
    /// `LimitExceeded` when every retained operation is still running,
    /// `Draining` once the host is stopping.
    pub(crate) fn submit(
        &self,
        command: AuthCommand,
        accepted: Option<HostCommandPermit>,
        gate: HostRestartGate,
    ) -> Result<Submitted, WorkbenchError> {
        let inner = self.inner()?;
        match command {
            AuthCommand::SubmitLoginInput(input) => {
                let session = inner.session(&input.login_id);
                let outcome = match session {
                    Some(session) => {
                        let outcome = session.submit(input.input.expose(), Instant::now());
                        if outcome == LoginInputOutcome::Accepted {
                            inner.publish(AuthEvent::LoginChanged {
                                login_id: input.login_id,
                            });
                        }
                        outcome
                    }
                    None => LoginInputOutcome::Rejected {
                        reason: LoginInputRejection::UnknownLogin,
                    },
                };
                Ok(Submitted::LoginInput(outcome))
            }
            AuthCommand::CancelLogin(cancel) => inner.cancel(&cancel.login_id),
            AuthCommand::StartLogin(start) => inner.start_login(
                start.operation_id,
                &start.profile,
                start.draft,
                accepted,
                gate,
            ),
            AuthCommand::RefreshCredentials(refresh) => inner.start_operation(
                refresh.operation_id,
                AuthOperationKind::RefreshStatus,
                None,
                digest_of(&[b"refresh"]),
                accepted,
                Work::Refresh,
            ),
            AuthCommand::SaveApiKey(save) => inner.start_operation(
                save.operation_id,
                AuthOperationKind::SaveApiKey,
                Some(save.profile.clone()),
                // The value is left out: the same id with another value is the
                // same request, answered from the table, never run twice.
                digest_of(&[b"save_api_key", save.profile.as_bytes()]),
                accepted,
                Work::Save {
                    profile: save.profile,
                    value: Secret::from(save.value.expose().to_owned()),
                },
            ),
            // The Discord token commands name a project, whose root only the ingress resolves, and
            // need a live verified local human: they come in through `submit_project_discord`.
            AuthCommand::StoreProjectDiscordToken(_)
            | AuthCommand::RemoveProjectDiscordToken(_)
            | AuthCommand::RefreshProjectDiscordCredential(_) => Err(error(
                ErrorCode::InvalidRequest,
                "a Discord token operation needs its project",
                RetryAdvice::Never,
            )),
            // As for Discord: they need the verified local human, so they come in through
            // `submit_cloud`.
            AuthCommand::StoreCloudToken(_)
            | AuthCommand::RemoveCloudToken(_)
            | AuthCommand::RefreshCloudCredential(_) => Err(error(
                ErrorCode::InvalidRequest,
                "a cloud token operation needs a verified local human",
                RetryAdvice::Never,
            )),
            AuthCommand::DeleteCredential(delete) => {
                let mut shared = delete.shared_with;
                shared.sort();
                shared.dedup();
                let mut digest = vec![
                    b"delete_credential".as_slice(),
                    delete.profile.as_bytes(),
                    delete.account.as_bytes(),
                ];
                digest.extend(shared.iter().map(String::as_bytes));
                inner.start_operation(
                    delete.operation_id,
                    AuthOperationKind::DeleteCredential,
                    Some(delete.profile.clone()),
                    digest_of(&digest),
                    accepted,
                    Work::Delete {
                        profile: delete.profile,
                        account: delete.account,
                        shared_with: shared,
                    },
                )
            }
        }
    }

    /// The credential status the core holds.
    ///
    /// # Errors
    /// Only the unwired form refuses.
    pub fn status(&self) -> Result<AuthStatus, WorkbenchError> {
        Ok(lock(&self.inner()?.state).status.clone())
    }

    /// One login, running or finished.
    ///
    /// # Errors
    /// `NotFound` for a login the core does not hold.
    pub fn login(&self, id: &OperationId) -> Result<LoginView, WorkbenchError> {
        self.inner()?
            .session(id)
            .map(|session| session.view())
            .ok_or_else(|| error(ErrorCode::NotFound, "unknown login", RetryAdvice::Never))
    }

    /// One operation, running or finished.
    ///
    /// # Errors
    /// `NotFound` for an id the core does not hold.
    pub fn operation(&self, id: &OperationId) -> Result<AuthOperationView, WorkbenchError> {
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
    ) -> Result<AuthOperationView, WorkbenchError> {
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

    /// The retained operations, newest first.
    ///
    /// # Errors
    /// Only the unwired form refuses.
    pub fn operations(&self) -> Result<Vec<AuthOperationView>, WorkbenchError> {
        Ok(lock(&self.inner()?.state).operations.list())
    }
}

enum Work {
    Refresh,
    Save {
        profile: String,
        value: Secret,
    },
    /// A deletion the client confirmed against an account and the providers sharing it.
    Delete {
        profile: String,
        account: String,
        shared_with: Vec<String>,
    },
    /// A Discord token operation of a registered project (see `discord.rs`).
    Discord(discord::DiscordWork),
    /// A cloud provider token operation (see `cloud.rs`).
    Cloud(cloud::CloudWork),
}

enum Settle {
    Ready,
    Failed(LoginFailure),
    TimedOut,
    Cancelled(CancelReason),
}

enum Waited {
    Callback,
    Ended(Option<Settle>),
}

fn restart_reason(gate: &HostRestartGate) -> Option<CancelReason> {
    match gate.phase() {
        HostRestartPhase::Open => None,
        HostRestartPhase::ShuttingDown => Some(CancelReason::Shutdown),
        _ => Some(CancelReason::Restart),
    }
}

impl Inner {
    fn publish(&self, event: AuthEvent) {
        if let Err(error) = self.source.publish(UiEvent::Auth(event)) {
            tracing::warn!(code = ?error.code, "auth event could not be published");
        }
    }

    fn session(&self, id: &OperationId) -> Option<Arc<Session>> {
        lock(&self.state).sessions.get(id).cloned()
    }

    fn operation_view(&self, id: &OperationId) -> Option<AuthOperationView> {
        lock(&self.state).operations.get(id).cloned()
    }

    /// Register a new operation, or answer from the table.
    fn register(
        &self,
        id: &OperationId,
        kind: AuthOperationKind,
        profile: Option<String>,
        digest: [u8; 32],
    ) -> Result<Result<AuthOperationView, Submitted>, WorkbenchError> {
        let mut state = lock(&self.state);
        match state.operations.lookup(id, &digest) {
            Lookup::Same(view) => {
                return Ok(Err(Submitted::Operation {
                    view,
                    already_applied: true,
                }));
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
        let view = AuthOperationView {
            operation: OperationView {
                operation_id: id.clone(),
                state: OperationState::Pending,
                revision,
                result: None,
            },
            kind,
            profile,
            message: None,
        };
        state.operations.insert(view.clone(), digest)?;
        Ok(Ok(view))
    }

    fn start_operation(
        self: &Arc<Self>,
        id: OperationId,
        kind: AuthOperationKind,
        profile: Option<String>,
        digest: [u8; 32],
        accepted: Option<HostCommandPermit>,
        work: Work,
    ) -> Result<Submitted, WorkbenchError> {
        let view = match self.register(&id, kind, profile, digest)? {
            Ok(view) => view,
            Err(answer) => return Ok(answer),
        };
        let task = self.clone();
        let task_id = id.clone();
        let spawned = self
            .tasks
            .spawn_counted_tracked("auth-operation", accepted, move |_stop| {
                task.run_operation(task_id, work)
            });
        if let Err(refused) = spawned {
            lock(&self.state).operations.forget(&id);
            return Err(error(
                ErrorCode::Draining,
                &refused.to_string(),
                RetryAdvice::AfterReconnect,
            ));
        }
        Ok(Submitted::Operation {
            view,
            already_applied: false,
        })
    }

    async fn blocking<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Failure> {
        tokio::task::spawn_blocking(work)
            .await
            .map_err(|_| Failure {
                code: ErrorCode::Internal,
                message: "the credential task did not finish",
            })
    }

    async fn run_operation(
        self: Arc<Self>,
        id: OperationId,
        work: Work,
    ) -> Result<(), BootstrapError> {
        let outcome = self.execute(work).await;
        self.finish(&id, outcome);
        Ok(())
    }

    /// The profile `name`: from what is known, or from the file when it is
    /// not (read on the blocking pool, never on a handler).
    async fn profile(&self, name: &str) -> Option<Profile> {
        fn find(profiles: &[Profile], name: &str) -> Option<Profile> {
            profiles.iter().find(|p| p.name == name).map(Profile::copy)
        }
        let known = find(&lock(&self.state).profiles, name);
        if known.is_some() {
            return known;
        }
        let (dir, startup) = (self.config_dir.clone(), self.startup.clone());
        let fresh = tokio::task::spawn_blocking(move || read_profiles(&dir, &startup))
            .await
            .ok()?;
        let found = find(&fresh, name);
        lock(&self.state).profiles = fresh;
        found
    }

    /// Runs `work`. A success may carry a fixed note the operation shows with its result.
    async fn execute(self: &Arc<Self>, work: Work) -> Result<Option<&'static str>, Failure> {
        match work {
            Work::Discord(work) => return self.execute_discord(work).await.map(|()| None),
            Work::Cloud(work) => return self.execute_cloud(work).await.map(|()| None),
            Work::Refresh => {}
            Work::Save { profile, value } => {
                let (account, kind) = self.key_account(&profile).await?;
                match login_method(kind) {
                    // Cursor signs in with a dashboard API key too: the provider
                    // exchanges it, and the result is stored as the login is.
                    Some(LoginMethod::Cursor) => {
                        self.starter
                            .exchange_api_key(LoginMethod::Cursor, &account, value)
                            .await
                            .map_err(|failure| Failure {
                                code: failure_code(failure),
                                message: failure.message(),
                            })?;
                        return self.reread().await.map(|()| None);
                    }
                    Some(_) => {
                        return Err(Failure {
                            code: ErrorCode::InvalidRequest,
                            message: "this provider signs in with a login, not an API key",
                        });
                    }
                    None => {}
                }
                let store = self.credentials.clone();
                Self::blocking(move || store.set(&account, &value))
                    .await?
                    .map_err(|_| Failure {
                        code: ErrorCode::StorageUnavailable,
                        message: "the credential could not be saved",
                    })?;
            }
            Work::Delete {
                profile,
                account: confirmed,
                shared_with,
            } => {
                // The providers are read again now: the key that is deleted is the one the file
                // names at this moment, and the question the person answered must have named it
                // and everyone who loses it.
                let profiles = self.read_fresh().await?;
                let (account, kind) = key_account_in(&profiles, &profile)?;
                let mut sharing: Vec<String> = profiles
                    .iter()
                    .filter(|other| {
                        other.name != profile && account_of(&other.credential) == Some(&account)
                    })
                    .map(|other| other.name.clone())
                    .collect();
                sharing.sort();
                if account != confirmed || sharing != shared_with {
                    // Nothing is deleted; the status is brought up to what the file says now.
                    let _ = self.reread().await;
                    return Err(Failure {
                        code: ErrorCode::StaleRevision,
                        message: "the account or the providers sharing it changed since it was confirmed",
                    });
                }
                // A Codex sign-out ends the session at the provider and keeps the registration, so
                // the next login reuses it. Only a provider without one deletes the stored value.
                if kind == config::ProviderTypeConfig::OpenAiCodex
                    && let Some(report) = self
                        .starter
                        .sign_out(LoginMethod::Codex, &account)
                        .await
                        .map_err(|failure| Failure {
                            code: failure_code(failure),
                            message: failure.message(),
                        })?
                {
                    self.reread().await?;
                    return Ok(report
                        .revocation_unconfirmed
                        .then_some(REVOCATION_UNCONFIRMED));
                }
                let store = self.credentials.clone();
                Self::blocking(move || store.delete(&account))
                    .await?
                    .map_err(|_| Failure {
                        code: ErrorCode::StorageUnavailable,
                        message: "the credential could not be deleted",
                    })?;
            }
        }
        self.reread().await.map(|()| None)
    }

    /// The keychain account a profile's key lives under.
    async fn key_account(
        &self,
        name: &str,
    ) -> Result<(String, config::ProviderTypeConfig), Failure> {
        // Read from the file, not from what was known: a key is stored where the file names it now.
        let profiles = self.read_fresh().await?;
        key_account_in(&profiles, name)
    }

    /// Every provider of the file as it is now, kept as what the core knows.
    async fn read_fresh(&self) -> Result<Vec<Profile>, Failure> {
        let dir = self.config_dir.clone();
        // A file that cannot be read is a failure, never the configuration the core started with:
        // a deletion confirmed against that could remove what the file no longer says is unused.
        // The reason is fixed: an error from the loader may quote the file.
        let fresh = Self::blocking(move || load_profiles(&dir))
            .await?
            .map_err(|_| Failure {
                code: ErrorCode::StorageUnavailable,
                message: "the configuration file could not be read",
            })?;
        let copy = fresh.iter().map(Profile::copy).collect();
        lock(&self.state).profiles = copy;
        Ok(fresh)
    }

    /// Reads the slot of the saved Agent SDK profile `name` again from its own directory, and
    /// announces a change. Nothing else of the status is read, and no credential store is asked;
    /// a name that is not a saved SDK profile (a draft) changes nothing.
    async fn refresh_sdk_slot(&self, name: &str) {
        let Some(profile) = lock(&self.state)
            .profiles
            .iter()
            .find(|profile| profile.name == name && profile.uses_sdk())
            .map(Profile::copy)
        else {
            return;
        };
        let sdk = self.claude_sdk.clone();
        let Ok(slot) = Self::blocking(move || sdk_slot(&profile, &sdk)).await else {
            return;
        };
        let changed = {
            let mut state = lock(&self.state);
            let Some(current) = state
                .status
                .slots
                .iter_mut()
                .find(|current| current.profile == slot.profile)
            else {
                return;
            };
            if *current == slot {
                return;
            }
            *current = slot;
            state.status.revision = Revision(state.status.revision.0 + 1);
            state.status.revision
        };
        self.publish(AuthEvent::CredentialStatusChanged { revision: changed });
    }

    /// Read the profiles and the credential store again into the status, and
    /// announce a change.
    async fn reread(&self) -> Result<(), Failure> {
        let (dir, startup, credentials, key, sdk) = (
            self.config_dir.clone(),
            self.startup.clone(),
            self.credentials.clone(),
            self.fingerprint_key.clone(),
            self.claude_sdk.clone(),
        );
        let (profiles, slots) = Self::blocking(move || {
            let profiles = read_profiles(&dir, &startup);
            let slots = read_slots(&profiles, credentials.as_ref(), &key, &sdk);
            (profiles, slots)
        })
        .await?;
        let changed = {
            let mut state = lock(&self.state);
            state.profiles = profiles;
            let changed = state.status.slots != slots;
            if changed {
                state.status.revision = Revision(state.status.revision.0 + 1);
                state.status.slots = slots;
            }
            changed.then(|| state.status.revision)
        };
        if let Some(revision) = changed {
            self.publish(AuthEvent::CredentialStatusChanged { revision });
        }
        Ok(())
    }

    fn finish(&self, id: &OperationId, outcome: Result<Option<&'static str>, Failure>) {
        let view = lock(&self.state)
            .operations
            .update(id, |view| match outcome {
                Ok(note) => {
                    view.operation.state = OperationState::Ready;
                    view.message = note.map(str::to_owned);
                }
                Err(failure) => {
                    view.operation.state = OperationState::Failed { code: failure.code };
                    view.message = Some(failure.message.to_owned());
                }
            });
        if let Some(view) = view {
            self.publish(AuthEvent::AuthOperationCompleted { operation: view });
        }
    }

    // ---- logins -----------------------------------------------------------

    fn start_login(
        self: &Arc<Self>,
        id: OperationId,
        profile_name: &str,
        draft: Option<Box<workbench_protocol::namespaces::settings::ProviderInput>>,
        accepted: Option<HostCommandPermit>,
        gate: HostRestartGate,
    ) -> Result<Submitted, WorkbenchError> {
        let target = LoginTarget::of(draft.as_deref());
        let digest = digest_of(&[b"start_login", profile_name.as_bytes(), target.tag()]);
        match lock(&self.state).operations.lookup(&id, &digest) {
            Lookup::Same(view) => {
                return Ok(Submitted::Operation {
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
        // Only memory is looked at here. The profile is read from its file, the
        // flow prepared (a loopback port bound) and the session built by the
        // operation task, which keeps the accepted permit until the login waits
        // for the person.
        let guarded = {
            let mut state = lock(&self.state);
            let running = state.sessions.values().any(|session| {
                session.profile == profile_name && session.phase() != LoginPhase::Settled
            }) || state.starting.values().any(|s| s.profile == profile_name);
            if running {
                return Err(error(
                    ErrorCode::Conflict,
                    "a login for this profile is already running",
                    RetryAdvice::UserActionRequired,
                ));
            }
            // A cancel finds the guard from the moment it finds the login. An id already being
            // started keeps the guard it has.
            let mut guarded = false;
            if !state.starting.contains_key(&id) {
                state.codex_guards.remove(&id);
                if target == LoginTarget::DraftCodex {
                    state.codex_guards.insert(id.clone(), Arc::default());
                    guarded = true;
                }
            }
            state.starting.insert(
                id.clone(),
                Start {
                    profile: profile_name.to_owned(),
                    cancelled: false,
                },
            );
            guarded
        };
        // What this call added for a login that does not start.
        let withdraw = |state: &mut State| {
            state.starting.remove(&id);
            if guarded {
                state.codex_guards.remove(&id);
            }
        };
        let view = match self.register(
            &id,
            AuthOperationKind::Login,
            Some(profile_name.to_owned()),
            digest,
        ) {
            Ok(Ok(view)) => view,
            Ok(Err(answer)) => {
                withdraw(&mut lock(&self.state));
                return Ok(answer);
            }
            Err(refused) => {
                withdraw(&mut lock(&self.state));
                return Err(refused);
            }
        };
        {
            let mut state = lock(&self.state);
            let State {
                operations,
                starting,
                codex_guards,
                ..
            } = &mut *state;
            codex_guards
                .retain(|known, _| starting.contains_key(known) || operations.get(known).is_some());
        }
        let task = self.clone();
        let (task_id, name) = (id.clone(), profile_name.to_owned());
        let spawned = self.tasks.spawn("auth-login", move |stop| {
            task.run_login(task_id, name, target, gate, accepted, stop)
        });
        if let Err(refused) = spawned {
            let mut state = lock(&self.state);
            withdraw(&mut state);
            state.operations.forget(&id);
            return Err(error(
                ErrorCode::Draining,
                &refused.to_string(),
                RetryAdvice::AfterReconnect,
            ));
        }
        Ok(Submitted::Operation {
            view,
            already_applied: false,
        })
    }

    /// The first section of a login: read the profile, prepare the flow, build
    /// the session. Runs under the permit the command was accepted with.
    async fn prepare(
        &self,
        id: &OperationId,
        profile_name: &str,
        target: LoginTarget,
    ) -> Result<Arc<Session>, Failure> {
        let by = |failure: LoginFailure| Failure {
            code: failure_code(failure),
            message: failure.message(),
        };
        let build = |method, flow| {
            Arc::new(Session::new(
                id.clone(),
                profile_name.to_owned(),
                method,
                flow,
                Instant::now() + self.login_timeout,
            ))
        };
        if target == LoginTarget::DraftCodex {
            let unavailable = || by(LoginFailure::Unavailable);
            let guard = lock(&self.state).codex_guards.get(id).cloned();
            let draft = CodexDraftTarget {
                drafts: self.drafts.get().cloned().ok_or_else(unavailable)?,
                tasks: self.tasks.clone(),
                guard: guard.ok_or_else(unavailable)?,
            };
            let (starter, login_id) = (self.starter.clone(), id.clone());
            let flow = Self::blocking(move || starter.begin_codex_draft(login_id, draft))
                .await?
                .map_err(by)?;
            return Ok(build(LoginMethod::Codex, flow));
        }
        if target == LoginTarget::DraftClaude {
            // An Add form's provider is not in the file: it is a Claude subscription provider
            // with nothing in its configuration that sets up the SDK, which is a managed one.
            let flow = self
                .starter
                .begin_claude_sdk(id.clone(), SdkTarget::Draft)
                .await
                .map_err(by)?;
            return Ok(build(LoginMethod::ClaudeAgentSdk, flow));
        }
        let known = self.profile(profile_name).await.ok_or(Failure {
            code: ErrorCode::NotFound,
            message: "unknown profile",
        })?;
        // A Claude subscription profile is judged on the file as it is now, never on what was
        // known: the sign-in it starts is the SDK's or the keychain's by what the file says.
        let profile = if known.kind == config::ProviderTypeConfig::AnthropicSubscription {
            self.read_fresh()
                .await?
                .into_iter()
                .find(|p| p.name == profile_name)
                .ok_or(Failure {
                    code: ErrorCode::NotFound,
                    message: "unknown profile",
                })?
        } else {
            known
        };
        match profile.sdk {
            Some(SdkClass::Managed) => {
                let flow = self
                    .starter
                    .begin_claude_sdk(
                        id.clone(),
                        SdkTarget::Saved {
                            profile: profile_name.to_owned(),
                        },
                    )
                    .await
                    .map_err(by)?;
                return Ok(build(LoginMethod::ClaudeAgentSdk, flow));
            }
            Some(SdkClass::ConfigFile) => {
                return Err(Failure {
                    code: ErrorCode::InvalidRequest,
                    message: "this provider is set up in the configuration file",
                });
            }
            None => {}
        }
        let method = profile.login.ok_or(Failure {
            code: ErrorCode::InvalidRequest,
            message: "this provider has no login",
        })?;
        let account = account_of(&profile.credential)
            .ok_or(Failure {
                code: ErrorCode::InvalidRequest,
                message: "this profile has no keychain account for a login",
            })?
            .to_owned();
        let starter = self.starter.clone();
        let flow = Self::blocking(move || starter.begin(method, &account))
            .await?
            .map_err(by)?;
        Ok(build(method, flow))
    }

    fn cancel(&self, login_id: &OperationId) -> Result<Submitted, WorkbenchError> {
        let unknown = || error(ErrorCode::NotFound, "unknown login", RetryAdvice::Never);
        let guard = lock(&self.state).codex_guards.get(login_id).cloned();
        if let Some(guard) = guard {
            let (known, kept) = guard.cancel(|before| match before {
                Before::Open => (self.cancel_login_task(login_id), None),
                Before::Held => (
                    true,
                    self.drafts.get().and_then(|drafts| {
                        drafts.take_if(login_id, |held| held.method() == LoginMethod::Codex)
                    }),
                ),
                Before::Cancelled => (true, None),
            });
            // Dropping the kept sign-in revokes it.
            drop(kept);
            if !known {
                return Err(unknown());
            }
        } else {
            // A draft sign-in that was kept for a save is dropped, and one that is being
            // finished is dropped as soon as it is kept.
            self.claude_sdk.discard_draft(login_id);
            if !self.cancel_login_task(login_id) {
                return Err(unknown());
            }
        }
        let view = self.operation_view(login_id).ok_or_else(unknown)?;
        Ok(Submitted::Operation {
            view,
            already_applied: false,
        })
    }

    /// Tells the login `login_id` it is cancelled; its task writes the outcome once the
    /// listener is released. `false` for a login that is not known.
    fn cancel_login_task(&self, login_id: &OperationId) -> bool {
        // Judged under one hold of the lock: a login moving from `starting` to `sessions` is
        // in one of the two.
        let session = {
            let mut state = lock(&self.state);
            if let Some(session) = state.sessions.get(login_id) {
                Some(session.clone())
            } else if let Some(start) = state.starting.get_mut(login_id) {
                start.cancelled = true;
                None
            } else {
                return false;
            }
        };
        if let Some(session) = session {
            session.cancel();
        }
        true
    }

    /// A login cancelled while it was being prepared, whose preparation then failed.
    fn finish_cancelled(&self, id: &OperationId) {
        let view = lock(&self.state).operations.update(id, |view| {
            view.operation.state = OperationState::Cancelled {
                reason: CancelReason::Requested,
            };
        });
        if let Some(view) = view {
            self.publish(AuthEvent::AuthOperationCompleted { operation: view });
        }
    }

    async fn run_login(
        self: Arc<Self>,
        id: OperationId,
        profile_name: String,
        target: LoginTarget,
        gate: HostRestartGate,
        accepted: Option<HostCommandPermit>,
        mut stop: StopSignal,
    ) -> Result<(), BootstrapError> {
        let prepared = self.prepare(&id, &profile_name, target).await;
        let session = match prepared {
            Ok(session) => session,
            Err(failure) => {
                let start = lock(&self.state).starting.remove(&id);
                if start.is_some_and(|start| start.cancelled) {
                    self.finish_cancelled(&id);
                } else {
                    self.finish(&id, Err(failure));
                }
                return Ok(());
            }
        };
        let cancelled = {
            let mut state = lock(&self.state);
            let cancelled = state.starting.remove(&id).is_some_and(|s| s.cancelled);
            let State {
                operations,
                sessions,
                ..
            } = &mut *state;
            sessions.retain(|known, _| operations.get(known).is_some());
            sessions.insert(id.clone(), session.clone());
            cancelled
        };
        if cancelled {
            session.cancel();
        }
        self.publish(AuthEvent::LoginChanged {
            login_id: id.clone(),
        });
        // The first section is over: the session exists and the URL is
        // offered. What follows waits for a person and holds no permit.
        drop(accepted);
        loop {
            let waited = self.wait(&session, &gate, &mut stop).await;
            session
                .stop_listener
                .store(true, std::sync::atomic::Ordering::SeqCst);
            // Nothing is settled before the port is free again.
            session.flow.release().await;
            match waited {
                Waited::Ended(settle) => {
                    if let Some(settle) = settle {
                        self.settle(&session, settle);
                    }
                    break;
                }
                // A refused code whose provider says "authorize again" waits for the new callback.
                Waited::Callback => {
                    let draft = target != LoginTarget::Saved;
                    if !self.exchange(&session, &gate, draft).await {
                        break;
                    }
                }
            }
        }
        // Whatever way it ended, what the login still holds is given back.
        session.flow.end().await;
        Ok(())
    }

    async fn wait(
        &self,
        session: &Arc<Session>,
        gate: &HostRestartGate,
        stop: &mut StopSignal,
    ) -> Waited {
        let mut changes = gate.subscribe();
        if let Some(reason) = restart_reason(gate) {
            return self.end_waiting(session, Settle::Cancelled(reason));
        }
        // The login has one deadline for the whole attempt: a pasted input is checked against the
        // same one, also after an authorize that was started again.
        let timeout = tokio::time::sleep_until(tokio::time::Instant::from_std(session.deadline()));
        tokio::pin!(timeout);
        let loopback = session.flow.wait_loopback(session.stop_listener.clone());
        tokio::pin!(loopback);
        loop {
            tokio::select! {
                () = stop.stopped() => {
                    return self.end_waiting(session, Settle::Cancelled(CancelReason::Shutdown));
                }
                changed = changes.changed() => {
                    let reason = if changed.is_err() {
                        Some(CancelReason::Shutdown)
                    } else {
                        restart_reason(gate)
                    };
                    if let Some(reason) = reason {
                        return self.end_waiting(session, Settle::Cancelled(reason));
                    }
                }
                () = session.wake.notified() => match session.phase() {
                    LoginPhase::Waiting => {}
                    LoginPhase::Completing => return Waited::Callback,
                    LoginPhase::Settled => return Self::ended(session),
                },
                () = &mut timeout => return self.end_waiting(session, Settle::TimedOut),
                result = &mut loopback => {
                    return match result {
                        Ok(callback) => {
                            // Another source may have won: a pasted input, whose callback is
                            // then the one, or a cancel, whose outcome is written here.
                            if !session.commit_loopback(callback)
                                && session.phase() == LoginPhase::Settled
                            {
                                Self::ended(session)
                            } else {
                                Waited::Callback
                            }
                        }
                        Err(failure) => self.end_waiting(session, Settle::Failed(failure)),
                    };
                }
            }
        }
    }

    /// Ends the wait with `settle` unless a callback was committed meanwhile
    /// (then the exchange decides) or the login was settled already.
    fn end_waiting(&self, session: &Session, settle: Settle) -> Waited {
        if session.claim_while_waiting() {
            Waited::Ended(Some(settle))
        } else if session.phase() == LoginPhase::Settled {
            Self::ended(session)
        } else {
            Waited::Callback
        }
    }

    /// The wait ended because the login was settled by a person's cancel (whose
    /// outcome is written here, after the release) or by another section.
    fn ended(session: &Session) -> Waited {
        Waited::Ended(session.take_cancel().map(Settle::Cancelled))
    }

    /// The last section: take the gate again, exchange the callback, store the
    /// credentials, settle. A gate that refuses writes nothing. Returns `true` when the exchange
    /// failed and the flow prepared a new authorize: the login is waiting again, not settled.
    async fn exchange(&self, session: &Arc<Session>, gate: &HostRestartGate, draft: bool) -> bool {
        let Some(callback) = session.take_callback() else {
            if session.claim() {
                self.settle(session, Settle::Failed(LoginFailure::Unavailable));
            }
            return false;
        };
        self.publish(AuthEvent::LoginChanged {
            login_id: session.login_id.clone(),
        });
        let permit = match gate.enter(CommandAccess::NewWork) {
            Ok(permit) => permit,
            Err(_) => {
                // The code was accepted and the exchange will not happen: what the login holds is
                // given back before the outcome is written, so that a retry finds the slot free.
                session.flow.end().await;
                if session.claim() {
                    let reason = restart_reason(gate).unwrap_or(CancelReason::Restart);
                    self.settle(session, Settle::Cancelled(reason));
                }
                return false;
            }
        };
        let result = session.flow.complete(callback).await;
        if result.is_err() && session.flow.retry().await {
            if session.flow.rearm_with(&mut || session.rearm()) {
                self.publish(AuthEvent::LoginChanged {
                    login_id: session.login_id.clone(),
                });
                drop(permit);
                return true;
            }
            // The new authorize will not be waited for: its port is free before the outcome.
            session.flow.release().await;
        }
        if session.claim() {
            self.settle(
                session,
                match result {
                    Ok(_) => Settle::Ready,
                    Err(_) if session.flow.cancel_requested() => {
                        Settle::Cancelled(CancelReason::Requested)
                    }
                    Err(failure) => Settle::Failed(failure),
                },
            );
        }
        if result.is_ok() {
            // A sign-in of the Agent SDK touches no keychain: neither its status refresh nor a
            // draft (a provider that is not saved) reads the other providers' credentials.
            if session.method == LoginMethod::ClaudeAgentSdk {
                self.refresh_sdk_slot(&session.profile).await;
            } else if !draft {
                let _ = self.reread().await;
            }
        }
        drop(permit);
        false
    }

    /// Write the outcome of a login this caller claimed.
    fn settle(&self, session: &Session, settle: Settle) {
        let view = lock(&self.state)
            .operations
            .update(&session.login_id, |view| match settle {
                Settle::Ready => view.operation.state = OperationState::Ready,
                Settle::Failed(failure) => {
                    view.operation.state = OperationState::Failed {
                        code: failure_code(failure),
                    };
                    view.message = Some(failure.message().to_owned());
                }
                Settle::TimedOut => {
                    view.operation.state = OperationState::Failed {
                        code: ErrorCode::Busy,
                    };
                    view.message = Some("the login timed out; start it again".to_owned());
                }
                Settle::Cancelled(reason) => {
                    view.operation.state = OperationState::Cancelled { reason };
                }
            });
        self.publish(AuthEvent::LoginChanged {
            login_id: session.login_id.clone(),
        });
        if let Some(view) = view {
            self.publish(AuthEvent::AuthOperationCompleted { operation: view });
        }
    }
}

#[cfg(test)]
mod codex_draft_login_tests;
