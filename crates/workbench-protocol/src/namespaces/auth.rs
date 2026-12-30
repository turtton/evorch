//! Auth namespace: credentials of the provider profiles and the browser logins
//! that create them (ADR 0045, PR 10).
//!
//! ## Shape
//!
//! * A *slot* is the credential of one provider profile of the configuration.
//!   `get_credential_status` answers from the status the core holds (`refresh_credentials`
//!   reads the keychain again); a status never contains a secret, only whether
//!   one is present, when a login expires, and a [`CredentialFingerprint`] that
//!   tells a replaced credential from the one before without revealing either.
//! * Every state-changing command is an operation with a client-chosen
//!   [`OperationId`](crate::ids::OperationId), answered at once in state
//!   `pending` (see [`crate::operation`]). Keychain access runs on a worker.
//! * A secret is input only: [`SecretValue`] appears in exactly four commands
//!   (`save_api_key`, `submit_login_input`, `store_project_discord_token` and
//!   `store_cloud_token`) and, as the key of a
//!   provider that is saved or asked for models together with it, in the `settings` commands
//!   `save_provider` and `fetch_provider_models`. It serializes only there, and has no `Debug`
//!   output. No reply, event, query result, operation view, receipt
//!   or log line carries one.
//! * **A login waits for a person.** `start_login` begins it and returns the
//!   operation `pending`; the address to open is read with `get_login` (it is
//!   not part of any event). The core listens for the browser's redirect on the
//!   loopback address of the host it runs on. A browser on another host (the
//!   web client, say) cannot reach that address, so the redirect address it
//!   ends up on (or the code) is pasted with `submit_login_input`. The first of
//!   the two that completes wins; the other is refused as used. A pasted value
//!   must carry the `state` of this very login, and is refused after use or
//!   after the login expired. While the login waits, **it holds no restart
//!   permit**: a planned restart or a shutdown ends the wait and the operation
//!   settles as `Cancelled` with `restart` or `shutdown`; the credential is
//!   written only after the operation entered the restart gate again.
use crate::{
    handshake::{Capability, WireLimits},
    ids::{OperationId, ProjectId},
    limits::MAX_NAME_BYTES,
    namespaces::settings::{CredentialRef, ProviderInput, ProviderKind},
    operation::OperationView,
    validation::{ValidationError, check_count, check_line, check_text},
    wire::Revision,
};
use serde::{Deserialize, Serialize};
use std::fmt;

pub const COMMAND_OPERATIONS: &[&str] = &[
    "refresh_credentials",
    "save_api_key",
    "delete_credential",
    "start_login",
    "submit_login_input",
    "cancel_login",
    "store_project_discord_token",
    "remove_project_discord_token",
    "refresh_project_discord_credential",
    "store_cloud_token",
    "remove_cloud_token",
    "refresh_cloud_credential",
];
pub const QUERY_OPERATIONS: &[&str] = &[
    "get_credential_status",
    "get_login",
    "get_auth_operation",
    "list_auth_operations",
    "get_project_discord_credential",
    "get_cloud_credential",
];
pub const EVENT_TYPES: &[&str] = &[
    "credential_status_changed",
    "login_changed",
    "auth_operation_completed",
    "project_discord_credential_changed",
    "cloud_credential_changed",
];
pub const NESTED_COMMANDS: &[super::NestedOperation] = &[];

/// Most slots a status lists.
pub const MAX_SLOTS: usize = 64;
/// Most operations a core keeps and lists.
pub const MAX_OPERATIONS: usize = 64;
/// Longest secret or pasted login input, in bytes.
pub const MAX_SECRET_BYTES: usize = 16 * 1024;
/// Longest authorize address.
pub const MAX_URL_BYTES: usize = 4096;
/// Longest text of an operation's message.
pub const MAX_MESSAGE_BYTES: usize = 512;

/// A secret typed or pasted by a person. Input only.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretValue(String);

impl SecretValue {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The typed text; the only way to read it.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// The same checks a saved key goes through (not blank, bounded, no control character).
    pub fn validate(&self, field: &'static str) -> Result<(), ValidationError> {
        if self.0.trim().is_empty() {
            return Err(ValidationError::Empty { field });
        }
        if self.0.len() > MAX_SECRET_BYTES {
            return Err(ValidationError::TooLong {
                field,
                max: MAX_SECRET_BYTES,
                actual: self.0.len(),
            });
        }
        if self.0.chars().any(char::is_control) {
            return Err(ValidationError::InvalidChars { field });
        }
        Ok(())
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue(<redacted>)")
    }
}

/// How a profile logs in, when it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginMethod {
    Codex,
    Claude,
    Cursor,
    /// The browser sign-in of a Claude subscription profile that runs on the Agent SDK: the
    /// pinned Claude Code's own login, with the code the page shows pasted back
    /// (`submit_login_input`). It never touches a keychain.
    ClaudeAgentSdk,
}

/// What the core knows about a credential. Never the credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CredentialState {
    /// Not read yet.
    Unknown,
    Missing,
    /// Present; a login also tells when it expires (Unix seconds).
    Present {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at_unix: Option<u64>,
    },
    /// The store could not be read (a locked keychain, say).
    Unavailable,
}

/// Tells one stored credential from another without revealing it: a keyed digest of the
/// stored bytes, cut to 64 bits, under a key the core draws each time it starts. It stays the
/// same while the same bytes are stored (whoever reads them again) and differs once they are
/// replaced (a sign-in, a renewal, a new key), even when the state and expiry read the same.
/// Compare for equality only, and only within one run of the core.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CredentialFingerprint(#[serde(with = "crate::wire")] pub u64);

/// Where the Agent SDK of a Claude subscription profile gets its sign-in from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SdkSlotSource {
    /// The managed profile of this core: signed in from here (`start_login`). `state` of the
    /// slot says whether it holds a credential.
    Managed,
    /// Set up by hand in the configuration file (`sdk_live` or `backend = agent-sdk`): nothing
    /// is signed in from here.
    ConfigFile,
}

/// Why a managed profile cannot be signed in from here. A closed set; no text of a disk or a
/// process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SdkProblem {
    /// This evorch carries no Claude Code (it is not the Nix build).
    NoBundledClaudeCode,
    /// The platform is not Linux x86_64.
    UnsupportedPlatform,
    /// The saved sign-in lost the record of its account: only a new provider can use it.
    BindingLost,
    /// The record of the saved sign-in cannot be read: only a new provider can use it.
    RecordUnreadable,
}

/// What a slot of an Agent SDK profile shows instead of a keychain entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SdkSlotView {
    pub source: SdkSlotSource,
    /// Why a sign-in is not offered; none when it is, or for a hand-set-up profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<SdkProblem>,
}

/// The credential of one provider profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialSlot {
    pub profile: String,
    pub kind: ProviderKind,
    pub storage: CredentialRef,
    pub state: CredentialState,
    /// The way to create it by logging in; none for a key a person types.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<LoginMethod>,
    /// Which credential is stored, when one is `Present`; none otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<CredentialFingerprint>,
    /// Present for a Claude subscription profile whose new runs use the Agent SDK. Then the
    /// slot says nothing of a keychain: `state` is that of the managed sign-in, and a client
    /// shows no key field, no sign-out and no delete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk: Option<SdkSlotView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthStatus {
    /// Changes whenever the status does; compare for equality only.
    pub revision: Revision,
    pub slots: Vec<CredentialSlot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthOperationKind {
    RefreshStatus,
    SaveApiKey,
    DeleteCredential,
    Login,
    StoreDiscordToken,
    RemoveDiscordToken,
    RefreshDiscordCredential,
    StoreCloudToken,
    RemoveCloudToken,
    RefreshCloudCredential,
}

/// An operation with what an auth client needs to explain its end. The
/// `message` is one of a few fixed, secret-free sentences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthOperationView {
    pub operation: OperationView,
    pub kind: AuthOperationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl AuthOperationView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.operation.validate()?;
        if let Some(message) = &self.message {
            check_text("message", message, MAX_MESSAGE_BYTES, true)?;
        }
        Ok(())
    }
}

/// Where a login stands. The operation's own state says how it ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginPhase {
    /// Waiting for a person; no restart permit is held.
    Waiting,
    /// The redirect arrived; the code is being exchanged and saved.
    Completing,
    Settled,
}

/// What a person needs to finish a login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginView {
    pub login_id: OperationId,
    pub profile: String,
    pub method: LoginMethod,
    pub phase: LoginPhase,
    /// The address to open in a browser; only while the login waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorize_url: Option<String>,
    /// Whether a pasted redirect address or code finishes this login.
    pub accepts_input: bool,
}

impl LoginView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("profile", &self.profile, MAX_NAME_BYTES, false)?;
        if let Some(url) = &self.authorize_url {
            check_line("authorize_url", url, MAX_URL_BYTES, false)?;
        }
        Ok(())
    }
}

/// Why a pasted value was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginInputRejection {
    /// No such login.
    UnknownLogin,
    /// The login is not waiting for input (it ended, or takes none).
    NotWaiting,
    /// Another input or the redirect already completed this login.
    AlreadyUsed,
    /// The login is past its deadline.
    Expired,
    /// The value names another login (its `state` differs).
    StateMismatch,
    /// Neither a redirect address nor a code.
    Malformed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LoginInputOutcome {
    /// The login takes it; its end is the operation's.
    Accepted,
    Rejected {
        reason: LoginInputRejection,
    },
}

// ---- commands -------------------------------------------------------------

/// Read every credential again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshCredentials {
    pub operation_id: OperationId,
}

/// Store `value` in the keychain entry of `profile`. The value is never repeated
/// anywhere, and the same operation id with another value does not run again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveApiKey {
    pub operation_id: OperationId,
    pub profile: String,
    pub value: SecretValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteCredential {
    pub operation_id: OperationId,
    pub profile: String,
    /// The keychain account the client's confirmation named. The core deletes only when the
    /// provider still uses this account.
    pub account: String,
    /// The other providers whose credential is that account, as the confirmation listed them.
    /// The core deletes only when this is the set it finds now (in any order).
    pub shared_with: Vec<String>,
}

/// Store the bot token of the Discord binding of `project` in the OS keyring, and only there.
/// The core names the keyring account and checks the token with Discord first; when the project
/// already has a binding, the token must be that binding's bot. The value is never repeated
/// anywhere, and the same operation id with another value does not run again. Storing a token
/// does not save, enable or resume anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreProjectDiscordToken {
    pub operation_id: OperationId,
    pub project: ProjectId,
    pub value: SecretValue,
    /// The keyring account the form showed (and the confirmation named). The core stores only
    /// while that is still the account of the project's binding, as for
    /// [`RemoveProjectDiscordToken::account`].
    pub account: String,
    /// The other bindings and providers that use the keyring account, as the form listed them
    /// (`ProjectDiscordSettingsView::shared_with`). The core stores only when this is the set it
    /// finds now (in any order); empty when nobody else uses it.
    #[serde(default)]
    pub shared_with: Vec<String>,
}

/// Remove the bot token of the Discord binding of `project` from the OS keyring. `account` is
/// the keyring account the confirmation named; the core removes only while that is still the
/// account of the project's binding and `shared_with` is the set of other users it finds now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveProjectDiscordToken {
    pub operation_id: OperationId,
    pub project: ProjectId,
    pub account: String,
    /// As [`StoreProjectDiscordToken::shared_with`].
    #[serde(default)]
    pub shared_with: Vec<String>,
}

/// Read the OS keyring for the token of the Discord binding of `project`, which may make the
/// keyring ask the person, and keep what it says (never the token) for
/// `get_project_discord_credential`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshProjectDiscordCredential {
    pub operation_id: OperationId,
    pub project: ProjectId,
}

/// What the core knows of the bot token of a project's Discord binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordTokenState {
    /// Nobody asked the keyring since this core started (or since the account changed). The
    /// sidebar and a status read never ask it, because it can prompt the person.
    Unchecked,
    Missing,
    Present,
    /// The keyring is locked.
    Locked,
    /// The keyring request was denied or cancelled.
    Denied,
    /// There is no usable OS keyring.
    Unavailable,
    /// The stored value cannot be a bot token.
    Malformed,
}

/// The answer to `get_project_discord_credential`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectDiscordCredential {
    pub project: ProjectId,
    /// The keyring account the state is about.
    pub account: String,
    pub state: DiscordTokenState,
}

impl ProjectDiscordCredential {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("account", &self.account, MAX_NAME_BYTES, false)
    }
}

/// A cloud lane provider whose token the core can hold (ADR 0056 §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudProvider {
    Fly,
}

/// What the core knows of a cloud provider token. `set` means that a value is stored; it was
/// not checked with the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudTokenState {
    /// Nobody asked the credential store since this core started. A status read never asks it,
    /// because it can prompt the person.
    Unchecked,
    Unset,
    Set,
    /// The credential store could not be used.
    Unavailable,
}

/// The answer to `get_cloud_credential`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloudCredential {
    pub provider: CloudProvider,
    pub state: CloudTokenState,
}

/// Store the token of `provider` in the core's credential store, and only there. The core does
/// not ask the provider about it. Needs a live verified local human.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreCloudToken {
    pub operation_id: OperationId,
    pub provider: CloudProvider,
    pub value: SecretValue,
}

/// Remove the token of `provider` from the core's credential store. Needs a live verified local
/// human.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveCloudToken {
    pub operation_id: OperationId,
    pub provider: CloudProvider,
}

/// Read the core's credential store for the token of `provider`, which may make the keyring
/// prompt. The outcome is read with `get_cloud_credential`. Needs a live verified local human.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshCloudCredential {
    pub operation_id: OperationId,
    pub provider: CloudProvider,
}

/// Begin a browser login for `profile`. `operation_id` names the login too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartLogin {
    pub operation_id: OperationId,
    pub profile: String,
    /// A provider that is not saved yet (an Add form): the sign-in is kept for it until
    /// `save_provider` names this operation (`sign_in`), `cancel_login` or a time limit drops
    /// it. `draft.name()` is `profile`. Only a kind of
    /// [`ProviderInput::is_draft_sign_in_kind`] is accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<Box<ProviderInput>>,
}

impl StartLogin {
    fn validate(&self) -> Result<(), ValidationError> {
        check_line("profile", &self.profile, MAX_NAME_BYTES, false)?;
        let Some(draft) = &self.draft else {
            return Ok(());
        };
        if draft.name() != self.profile {
            return Err(ValidationError::Inconsistent {
                field: "draft",
                reason: "the draft is not the profile named",
            });
        }
        if !draft.is_draft_sign_in_kind() {
            return Err(ValidationError::OutOfRange {
                field: "draft",
                reason: "only a Claude subscription or Codex provider can be signed in before it is saved",
            });
        }
        Ok(())
    }
}

/// Finish the login `login_id` with the redirect address the browser ended on,
/// or with the code it shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitLoginInput {
    pub login_id: OperationId,
    pub input: SecretValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelLogin {
    pub login_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AuthCommand {
    RefreshCredentials(RefreshCredentials),
    SaveApiKey(SaveApiKey),
    DeleteCredential(DeleteCredential),
    StartLogin(StartLogin),
    SubmitLoginInput(SubmitLoginInput),
    CancelLogin(CancelLogin),
    StoreProjectDiscordToken(StoreProjectDiscordToken),
    RemoveProjectDiscordToken(RemoveProjectDiscordToken),
    RefreshProjectDiscordCredential(RefreshProjectDiscordCredential),
    StoreCloudToken(StoreCloudToken),
    RemoveCloudToken(RemoveCloudToken),
    RefreshCloudCredential(RefreshCloudCredential),
}

fn check_shared(shared_with: &[String]) -> Result<(), ValidationError> {
    check_count("shared_with", shared_with.len(), MAX_SLOTS)?;
    shared_with
        .iter()
        .try_for_each(|name| check_line("shared_with", name, MAX_NAME_BYTES + 16, false))
}

impl AuthCommand {
    pub fn required_capability(&self) -> Capability {
        Capability::Commands
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::RefreshCredentials(_)
            | Self::CancelLogin(_)
            | Self::RefreshProjectDiscordCredential(_)
            | Self::RemoveCloudToken(_)
            | Self::RefreshCloudCredential(_) => Ok(()),
            Self::StoreCloudToken(c) => c.value.validate("value"),
            Self::StoreProjectDiscordToken(c) => {
                check_line("account", &c.account, MAX_NAME_BYTES, false)?;
                check_shared(&c.shared_with)?;
                c.value.validate("value")
            }
            Self::RemoveProjectDiscordToken(c) => {
                check_line("account", &c.account, MAX_NAME_BYTES, false)?;
                check_shared(&c.shared_with)
            }
            Self::SaveApiKey(c) => {
                check_line("profile", &c.profile, MAX_NAME_BYTES, false)?;
                c.value.validate("value")
            }
            Self::DeleteCredential(c) => {
                check_line("profile", &c.profile, MAX_NAME_BYTES, false)?;
                check_line("account", &c.account, MAX_NAME_BYTES, false)?;
                check_count("shared_with", c.shared_with.len(), MAX_SLOTS)?;
                c.shared_with
                    .iter()
                    .try_for_each(|name| check_line("shared_with", name, MAX_NAME_BYTES, false))
            }
            Self::StartLogin(c) => c.validate(),
            Self::SubmitLoginInput(c) => c.input.validate("input"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AuthResult {
    /// The operation a command started (or, for `cancel_login`, ended).
    Operation(AuthOperationView),
    /// The answer to `submit_login_input`.
    LoginInput(LoginInputOutcome),
}

// ---- queries --------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AuthQuery {
    GetCredentialStatus {},
    GetLogin {
        login_id: OperationId,
    },
    GetAuthOperation {
        operation_id: OperationId,
    },
    /// The retained operations, newest first.
    ListAuthOperations {},
    /// What the core last learned of the bot token of a project's Discord binding. It never
    /// reads the keyring: a state nobody asked for is `unchecked`.
    GetProjectDiscordCredential {
        project: ProjectId,
    },
    /// What the core last learned of a cloud provider token. It never reads the credential
    /// store: a state nobody asked for is `unchecked`. Needs a live verified local human.
    GetCloudCredential {
        provider: CloudProvider,
    },
}

impl AuthQuery {
    pub fn required_capability(&self) -> Capability {
        Capability::Queries
    }

    pub fn validate(&self, _limits: &WireLimits) -> Result<(), ValidationError> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AuthReply {
    Status(AuthStatus),
    Login(LoginView),
    Operation(AuthOperationView),
    Operations { operations: Vec<AuthOperationView> },
    ProjectDiscordCredential(ProjectDiscordCredential),
    CloudCredential(CloudCredential),
}

impl AuthReply {
    pub fn validate(&self, _limits: &WireLimits) -> Result<(), ValidationError> {
        match self {
            Self::Status(status) => check_count("slots", status.slots.len(), MAX_SLOTS),
            Self::CloudCredential(_) => Ok(()),
            Self::Login(login) => login.validate(),
            Self::ProjectDiscordCredential(credential) => credential.validate(),
            Self::Operation(operation) => operation.validate(),
            Self::Operations { operations } => {
                check_count("operations", operations.len(), MAX_OPERATIONS)?;
                operations.iter().try_for_each(AuthOperationView::validate)
            }
        }
    }
}

// ---- events ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AuthEvent {
    /// The status has a new revision; query it.
    CredentialStatusChanged { revision: Revision },
    /// A login started, changed phase or ended; query it. The address to open
    /// is never part of the event.
    LoginChanged { login_id: OperationId },
    /// An operation ended; also readable with `get_operation`.
    AuthOperationCompleted { operation: AuthOperationView },
    /// What the core knows of a project's Discord token changed; query it again.
    ProjectDiscordCredentialChanged { project: ProjectId },
    /// What the core knows of a cloud provider token may have changed; query it again.
    CloudCredentialChanged { provider: CloudProvider },
}

impl AuthEvent {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::AuthOperationCompleted { operation } => operation.validate(),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_has_no_readable_debug_output_anywhere_it_is_embedded() {
        let command = AuthCommand::SubmitLoginInput(SubmitLoginInput {
            login_id: OperationId::new("login").unwrap(),
            input: SecretValue::new("sentinel-secret-value"),
        });
        assert!(!format!("{command:?}").contains("sentinel"));
        let command = AuthCommand::SaveApiKey(SaveApiKey {
            operation_id: OperationId::new("op").unwrap(),
            profile: "p".into(),
            value: SecretValue::new("sentinel-secret-value"),
        });
        assert!(!format!("{command:?}").contains("sentinel"));
        let command = AuthCommand::StoreCloudToken(StoreCloudToken {
            operation_id: OperationId::new("op").unwrap(),
            provider: CloudProvider::Fly,
            value: SecretValue::new("sentinel-secret-value"),
        });
        assert!(!format!("{command:?}").contains("sentinel"));
    }

    #[test]
    fn a_secret_must_be_one_non_empty_line_within_the_limit() {
        for bad in ["", "   ", "a\nb", &"x".repeat(MAX_SECRET_BYTES + 1)] {
            let command = AuthCommand::SubmitLoginInput(SubmitLoginInput {
                login_id: OperationId::new("login").unwrap(),
                input: SecretValue::new(bad),
            });
            assert!(command.validate().is_err(), "{bad:?}");
            let command = AuthCommand::StoreCloudToken(StoreCloudToken {
                operation_id: OperationId::new("op").unwrap(),
                provider: CloudProvider::Fly,
                value: SecretValue::new(bad),
            });
            assert!(command.validate().is_err(), "{bad:?}");
        }
    }
}
