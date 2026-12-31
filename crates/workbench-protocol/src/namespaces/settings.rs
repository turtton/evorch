//! Settings namespace: the user configuration file, provider profiles and the
//! reload that applies a saved configuration to the running core (ADR 0045,
//! PR 10).
//!
//! ## Shape
//!
//! * The file is the truth. The core reads `config.toml` of its user
//!   configuration directory and answers with its text, the provider profiles
//!   it holds and two [`SettingsRevision`]s: the one *saved* in the file and the
//!   one *applied* to the models the runs use. They differ while a save is being
//!   applied, after a failed apply, and after the file changed outside the
//!   settings saves.
//! * Every state-changing command carries a client-chosen
//!   [`OperationId`](crate::ids::OperationId) and is answered at once with the
//!   operation in state `pending` (the shared contract of
//!   [`crate::operation`]). The file is read and written on a worker, not in the
//!   handler; the end arrives as `operation_completed` and stays readable with
//!   `get_operation`.
//! * A save quotes the revision the client read ([`SettingsRevision`], the hash
//!   of the file). A save quoting an older one is refused with
//!   `StaleRevision` and writes nothing, so two clients cannot lose each other's
//!   update.
//! * `save_document` replaces the whole file; `save_provider` and
//!   `delete_provider` change one profile and leave the rest of the file as it
//!   is. Both go through the same checks the core applies when it starts.
//!   **`core.restart.targets`** (the executables a planned restart may start)
//!   is changed only by a `save_document` that the core received over a
//!   verified local connection (the Unix socket peer is the core's own OS
//!   user): the same save from the Web (loopback and Tailscale Serve
//!   included) or from any unverified connection that adds, removes, changes
//!   or omits a target is refused with `PermissionDenied` and writes nothing.
//!   A save that keeps them as they are needs no proof, and the provider saves
//!   never change them. The check runs against the file as it is when the
//!   revision is compared, inside the same critical section as the write, and
//!   the proof is checked again just before the file is replaced. A saved
//!   change is not a restart, nor its approval.
//! * No secret is part of this namespace. A credential is only a reference
//!   (environment variable name, keychain service and account); the secret
//!   itself belongs to the `auth` namespace.
mod bindings;
mod discord;
mod discord_settings;
mod feature_options;
mod generated_routes;
mod project_profile;
mod route_append;
pub use bindings::*;
pub use discord::*;
pub use discord_settings::*;
pub use feature_options::*;
pub use generated_routes::*;
pub use project_profile::*;
pub use route_append::*;

use crate::{
    handshake::{Capability, WireLimits},
    ids::OperationId,
    limits::MAX_NAME_BYTES,
    operation::OperationView,
    validation::{ValidationError, check_count, check_line, check_text},
};
use serde::{Deserialize, Serialize};

pub const COMMAND_OPERATIONS: &[&str] = &[
    "refresh_settings",
    "save_document",
    "save_provider",
    "save_provider_request_limit",
    "save_resident_session_limit",
    "delete_provider",
    "reload_models",
    "save_feature_settings",
    "fetch_provider_models",
    "prepare_initial_routing",
    "resolve_initial_routing",
    "prepare_generated_routes",
    "add_generated_routes",
    "save_routing",
    "delete_route",
    "save_role_binding",
    "create_role_profile",
    "delete_role_profile",
    "set_project_role_profile",
    "save_project_discord_settings",
    "set_project_discord_enabled",
    "resume_project_discord_writes",
];
pub const QUERY_OPERATIONS: &[&str] = &[
    "model_choices",
    "get_settings_snapshot",
    "get_feature_settings",
    "get_settings_operation",
    "list_settings_operations",
    "get_provider_models",
    "get_route_append_report",
    "get_initial_routing_preview",
    "get_generated_route_preview",
    "get_binding_settings",
    "get_project_role_profile",
    "get_project_discord_status",
    "get_project_discord_settings",
];
pub const EVENT_TYPES: &[&str] = &[
    "settings_snapshot_changed",
    "settings_operation_completed",
    "project_discord_status_changed",
];
/// The tagged choice inside `save_provider`'s payload that classification names.
pub const PROVIDER_INPUT_KINDS: &[&str] = &[
    "openai_compatible",
    "anthropic",
    "openai",
    "codex",
    "subscription",
];
pub const NESTED_COMMANDS: &[super::NestedOperation] = &[super::NestedOperation {
    operation: "save_provider",
    pointer: "/provider/type",
    known: PROVIDER_INPUT_KINDS,
}];

/// Largest configuration text, in bytes. Larger files are not shown or saved
/// through the wire (the frame budget doubles for JSON escaping).
pub mod provider_models;
pub use provider_models::{
    AccountCapabilities, CapabilityState, FetchProviderModels, ModelCapabilities, ProviderDraft,
    ProviderModelCandidates,
};

pub const MAX_DOCUMENT_BYTES: usize = 128 * 1024;

/// The most [`SettingsSnapshot::include_notices`] a snapshot carries.
pub const MAX_INCLUDE_NOTICES: usize = 4;
/// The most bytes of one of them.
pub const MAX_INCLUDE_NOTICE_BYTES: usize = 400;
pub const MAX_PROVIDERS: usize = 64;
pub const MAX_MODELS: usize = 256;
/// Most operations a core keeps and lists.
pub const MAX_OPERATIONS: usize = 64;
/// Longest text of an operation's message.
pub const MAX_MESSAGE_BYTES: usize = 1024;
const MAX_VALUE_BYTES: usize = 2048;

fn invalid(field: &'static str, reason: &'static str) -> ValidationError {
    ValidationError::OutOfRange { field, reason }
}

/// The identity of the file's content: the SHA-256 of its bytes, in lowercase
/// hex (an absent file hashes as an empty one). Compare for equality only.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SettingsRevision(String);

impl SettingsRevision {
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        Self(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }

    /// Parse lowercase hex of the fixed length.
    ///
    /// # Errors
    /// Anything else.
    pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        if value.len() != 64
            || !value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(invalid(
                "SettingsRevision",
                "expected 64 lowercase hex digits",
            ));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SettingsRevision {
    type Error = ValidationError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<SettingsRevision> for String {
    fn from(value: SettingsRevision) -> Self {
        value.0
    }
}

/// The kind of a provider profile, spelled as the configuration spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProviderKind {
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "anthropic_subscription")]
    AnthropicSubscription,
    #[serde(rename = "openai")]
    Openai,
    #[serde(rename = "openai_codex")]
    OpenaiCodex,
    #[serde(rename = "github_copilot")]
    GithubCopilot,
    #[serde(rename = "openrouter")]
    Openrouter,
    #[serde(rename = "openai_compatible")]
    OpenaiCompatible,
    #[serde(rename = "kimi_subscription")]
    KimiSubscription,
    #[serde(rename = "cursor")]
    Cursor,
    #[serde(rename = "opencode_go")]
    OpencodeGo,
    #[serde(rename = "neuralwatt")]
    Neuralwatt,
}

/// Where a provider's credential comes from. A reference, never a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CredentialRef {
    Env { var: String },
    Keyring { service: String, account: String },
}

impl CredentialRef {
    /// `auto_account`: an empty keychain account is accepted.
    fn validate_for(&self, auto_account: bool) -> Result<(), ValidationError> {
        match self {
            Self::Env { var } => check_line("credential.var", var, MAX_NAME_BYTES, false),
            Self::Keyring { service, account } => {
                check_line("credential.service", service, MAX_NAME_BYTES, false)?;
                check_line("credential.account", account, MAX_NAME_BYTES, auto_account)
            }
        }
    }

    /// The same for the Management key reference of an OpenRouter provider.
    fn validate_management(&self, auto_account: bool) -> Result<(), ValidationError> {
        match self {
            Self::Env { var } => {
                check_line("management_credential.var", var, MAX_NAME_BYTES, false)
            }
            Self::Keyring { service, account } => {
                check_line(
                    "management_credential.service",
                    service,
                    MAX_NAME_BYTES,
                    false,
                )?;
                check_line(
                    "management_credential.account",
                    account,
                    MAX_NAME_BYTES,
                    auto_account,
                )
            }
        }
    }
}

/// What a model is for. Spelled as the configuration spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    /// A conversation model.
    Chat,
    /// An image generator; it can never be a provider's default chat model.
    ImageGeneration,
}

/// Ids that start with one of these (case-insensitively) are image models when no kind is
/// written. The core's own inference (`config::ModelKind::infer`) is the truth; a test of the
/// host keeps the two equal.
pub const IMAGE_GENERATION_MODEL_PREFIXES: &[&str] = &["gpt-image-", "chatgpt-image-", "dall-e-"];

impl ModelKind {
    /// The kind the core gives a model whose kind is not written.
    pub fn infer(model_id: &str) -> Self {
        let id = model_id.trim();
        let image = IMAGE_GENERATION_MODEL_PREFIXES.iter().any(|prefix| {
            id.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        });
        if image {
            Self::ImageGeneration
        } else {
            Self::Chat
        }
    }
}

/// Largest context override a model may carry, in tokens.
pub const MAX_CONTEXT_OVERRIDE: u64 = 100_000_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelView {
    pub id: String,
    pub enabled: bool,
    /// The kind the model has now: the one written, else the one its id implies.
    pub kind: ModelKind,
    /// The context window written for this model, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_override: Option<u64>,
}

/// One provider profile as the effective configuration holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderView {
    pub name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub credential: CredentialRef,
    pub models: Vec<ModelView>,
    pub excluded_models: Vec<String>,
    pub default_model: String,
    /// Whether the footer shows this provider's quota: the value written, else
    /// the default of its kind. Always `false` when `quota_supported` is `false`.
    pub show_quota: bool,
    /// Whether the provider's kind has a quota to show (Codex, Claude
    /// subscription, Cursor, Kimi, OpenCode Go, Neuralwatt).
    pub quota_supported: bool,
    /// The cap on inference requests this provider has in flight at once; `None` is unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_requests: Option<u32>,
    /// Stop new runs at this quota used, in percent (`providers.<name>.stop_at_quota_used_percent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_at_quota_used_percent: Option<u8>,
    /// Stop new runs below this balance in whole dollars
    /// (`providers.<name>.stop_below_balance_usd`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_below_balance_usd: Option<u32>,
    /// OpenRouter only: where its Management key is read from, which lets the core read the account
    /// balance. A reference, never the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub management_credential: Option<CredentialRef>,
    /// Custom (`openai-compatible`) only: the endpoint accepts the `service_tier` Fast sends
    /// (`providers.<name>.supports_fast`, the effective value of all layers). Always `false` for
    /// any other kind.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_fast: bool,
}

impl ProviderKind {
    /// Whether a stop rule on quota used can be judged for the kind (Cursor and Neuralwatt
    /// report no used-percent the core judges on).
    pub const fn judges_quota_used(self) -> bool {
        matches!(
            self,
            Self::OpenaiCodex
                | Self::AnthropicSubscription
                | Self::KimiSubscription
                | Self::OpencodeGo
        )
    }

    /// Whether a stop rule on balance can be judged for the kind.
    pub const fn judges_balance(self) -> bool {
        matches!(self, Self::Neuralwatt | Self::Openrouter)
    }
}

/// Most provider templates a snapshot lists.
pub const MAX_PROVIDER_TEMPLATES: usize = 16;

/// What a new provider of one kind starts as: credential-free values the core owns, so a screen
/// shows them without keeping a copy of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderTemplate {
    pub kind: ProviderKind,
    /// The start of the name a new provider gets.
    pub name_prefix: String,
    pub base_url: String,
    pub models: Vec<String>,
    pub default_model: String,
    /// The environment variable a new provider of the kind reads its key from, when the kind
    /// has a documented one (the name, never a value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_env: Option<String>,
}

/// Why a snapshot carries no usable document or providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsProblem {
    /// The file could not be read.
    Unreadable,
    /// The file does not load as a configuration (the text is still shown).
    InvalidConfig,
    /// The file is larger than [`MAX_DOCUMENT_BYTES`]; its text is not shown.
    DocumentTooLarge,
}

/// What a client reads: the file, and how far the running core follows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsSnapshot {
    /// Saved in the file now.
    pub revision: SettingsRevision,
    /// Applied to the models the runs use. Differs from `revision` while a
    /// save is being applied, after a save whose apply failed (`apply_failure`),
    /// and after the file changed outside the settings saves, until a save or
    /// `reload_models` succeeds (or the core restarted). `None`
    /// when it is not known: a reload that failed may have replaced some of
    /// the models, so no file is known to be what the runs use (the reason is
    /// `apply_failure`). Saving a file whose hash equals an older one does not
    /// make it applied; only a reload that succeeds does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_revision: Option<SettingsRevision>,
    /// Why the last reload failed, while `applied_revision` is unknown. A
    /// bounded, secret-free sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply_failure: Option<String>,
    /// The text of `config.toml`. Empty when the file does not exist.
    pub document: String,
    pub providers: Vec<ProviderView>,
    /// What a new provider of each kind the screens offer starts as.
    pub provider_templates: Vec<ProviderTemplate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<SettingsProblem>,
    /// Things to know about the files the configuration is read from that do not make the saved
    /// file unusable: an included file that does not exist, or files of the old `config.d` the
    /// include list does not name (so they are not read). At most [`MAX_INCLUDE_NOTICES`]
    /// bounded, secret-free sentences, kept apart from `problem`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_notices: Vec<String>,
    /// The core-wide limit on resident Claude Agent SDK sessions. `None` when no saved profile
    /// runs on the Agent SDK.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident_sessions: Option<ResidentSessionsView>,
}

/// The limit on resident Claude Agent SDK sessions: the value the saved file gives and the one
/// the running core uses, which differ after a save until the models are reloaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResidentSessionsView {
    /// The limit the saved file gives: the value a profile sets, else the default (10).
    pub saved: u32,
    /// The limit the running core uses, read when the snapshot is answered. `None`: cannot tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<u32>,
    /// The profiles that set the limit in the saved file; saving changes each of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub set_by: Vec<String>,
    /// The saved profiles that run on the Agent SDK and so share the limit.
    pub profiles: Vec<String>,
}

impl SettingsSnapshot {
    /// Whether the saved file is not known to be what the runs use: a save is
    /// being applied, the last apply failed, or the file changed outside the
    /// settings saves.
    pub fn pending_apply(&self) -> bool {
        self.applied_revision.as_ref() != Some(&self.revision)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsOperationKind {
    Refresh,
    SaveDocument,
    SaveProvider,
    SaveProviderRequestLimit,
    SaveResidentSessionLimit,
    DeleteProvider,
    ReloadModels,
    SaveFeatureSettings,
    FetchProviderModels,
    PrepareInitialRouting,
    ResolveInitialRouting,
    PrepareGeneratedRoutes,
    AddGeneratedRoutes,
    SaveRouting,
    DeleteRoute,
    SaveRoleBinding,
    CreateRoleProfile,
    DeleteRoleProfile,
    SetProjectRoleProfile,
    SaveProjectDiscordSettings,
    SetProjectDiscordEnabled,
    ResumeProjectDiscordWrites,
}

/// An operation with what a settings client needs to explain its end. The
/// `message` is a bounded, secret-free sentence (a validation failure, say);
/// the state itself carries only the failure class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsOperationView {
    pub operation: OperationView,
    pub kind: SettingsOperationKind,
    /// The revision a `Ready` save wrote (`reload_models`: the one it applied).
    /// On a failed save of the user configuration (`save_document`, `save_provider`,
    /// `save_provider_request_limit`, `delete_provider`, the routing and role saves,
    /// `save_resident_session_limit`, `resolve_initial_routing`), present only if the
    /// file was already written: it is saved but not applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<SettingsRevision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// For a `save_provider` that newly enabled a model: what became of the routes. The rows
    /// are read with `get_route_append_report`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_append: Option<RouteAppendSummary>,
}

impl SettingsOperationView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.operation.validate()?;
        if let Some(message) = &self.message {
            check_text("message", message, MAX_MESSAGE_BYTES, true)?;
        }
        Ok(())
    }
}

// ---- commands -------------------------------------------------------------

/// Read the file and the effective configuration again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshSettings {
    pub operation_id: OperationId,
}

/// Replace the whole file with `text`. The text must load exactly as the core
/// loads its configuration at start. It may change `core.restart.targets` only
/// when the core verified the connection as local (same OS user); otherwise it
/// must keep them as they are in the file, or the save is refused with
/// `PermissionDenied`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveDocument {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelInput {
    pub id: String,
    pub enabled: bool,
    /// Set the kind. Without it a model the profile already has keeps its kind
    /// and a new one gets the kind its id implies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ModelKind>,
    /// The context window written for the model; without it none is written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_override: Option<u64>,
}

/// The profile a `save_provider` writes. A model that the profile already has
/// keeps its other settings (preset, prices, effort levels, edit tool); only
/// what the input names (`enabled`, `kind`, `context_override`) follows it.
/// `show_quota` is written in the same save: `None` writes nothing, which is
/// the default of the provider's kind. `max_concurrent_requests` is written in the same save too:
/// `None` removes the key (no limit); `Some(0)` is refused. `stop_at_quota_used_percent` and
/// `stop_below_balance_usd` (the stop rules of a quota-reporting kind) are written in the same
/// save when the kind judges them; `None` removes the key. A value for a kind that cannot judge it
/// is refused, and a field of such a kind is left as the file has it. `management_credential` is
/// OpenRouter's: it is written in the same save, `None` removes it, and any other kind is refused a
/// value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderInput {
    /// An OpenAI-compatible endpoint (or Kimi, OpenCode Go, Neuralwatt, OpenRouter) with an
    /// environment variable or keychain entry as credential.
    OpenaiCompatible {
        name: String,
        kind: OpenaiCompatibleKind,
        base_url: String,
        credential: CredentialRef,
        models: Vec<ModelInput>,
        excluded_models: Vec<String>,
        default_model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        show_quota: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_concurrent_requests: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_at_quota_used_percent: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_below_balance_usd: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        management_credential: Option<CredentialRef>,
        /// Custom (`openai-compatible`) only: turn on Fast (`providers.<name>.supports_fast`).
        /// `true` for any other kind is refused.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_fast: bool,
    },
    /// The Anthropic Messages API with an API key (the `Claude API` entry, not
    /// the Claude subscription): an environment variable or keychain entry as
    /// credential. It has no `show_quota`: the API has no quota to show.
    Anthropic {
        name: String,
        base_url: String,
        credential: CredentialRef,
        models: Vec<ModelInput>,
        excluded_models: Vec<String>,
        default_model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_concurrent_requests: Option<u32>,
    },
    /// The OpenAI API with an API key (the `OpenAI` entry, not the Codex subscription): an
    /// environment variable or keychain entry as credential. Like `Anthropic`, it has no
    /// `show_quota`.
    Openai {
        name: String,
        base_url: String,
        credential: CredentialRef,
        models: Vec<ModelInput>,
        excluded_models: Vec<String>,
        default_model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_concurrent_requests: Option<u32>,
    },
    /// OpenAI Codex (ChatGPT subscription); the keychain account holds the login.
    Codex {
        name: String,
        account: String,
        base_url: String,
        models: Vec<ModelInput>,
        default_model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        show_quota: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_concurrent_requests: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_at_quota_used_percent: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_below_balance_usd: Option<u32>,
    },
    /// Claude or Cursor subscription; the keychain account holds the login.
    Subscription {
        name: String,
        kind: SubscriptionKind,
        account: String,
        base_url: String,
        models: Vec<ModelInput>,
        excluded_models: Vec<String>,
        default_model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        show_quota: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_concurrent_requests: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_at_quota_used_percent: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_below_balance_usd: Option<u32>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenaiCompatibleKind {
    OpenaiCompatible,
    KimiSubscription,
    OpencodeGo,
    Neuralwatt,
    Openrouter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionKind {
    AnthropicSubscription,
    Cursor,
}

impl ProviderInput {
    /// The profile name the input writes.
    pub fn name(&self) -> &str {
        match self {
            Self::OpenaiCompatible { name, .. }
            | Self::Anthropic { name, .. }
            | Self::Openai { name, .. }
            | Self::Codex { name, .. }
            | Self::Subscription { name, .. } => name,
        }
    }

    /// The cap on in-flight inference requests the input writes; `None` is unlimited.
    pub const fn max_concurrent_requests(&self) -> Option<u32> {
        match self {
            Self::OpenaiCompatible {
                max_concurrent_requests,
                ..
            }
            | Self::Anthropic {
                max_concurrent_requests,
                ..
            }
            | Self::Openai {
                max_concurrent_requests,
                ..
            }
            | Self::Codex {
                max_concurrent_requests,
                ..
            }
            | Self::Subscription {
                max_concurrent_requests,
                ..
            } => *max_concurrent_requests,
        }
    }

    /// The kind of profile the input writes.
    pub const fn provider_kind(&self) -> ProviderKind {
        match self {
            Self::OpenaiCompatible { kind, .. } => match kind {
                OpenaiCompatibleKind::OpenaiCompatible => ProviderKind::OpenaiCompatible,
                OpenaiCompatibleKind::KimiSubscription => ProviderKind::KimiSubscription,
                OpenaiCompatibleKind::OpencodeGo => ProviderKind::OpencodeGo,
                OpenaiCompatibleKind::Neuralwatt => ProviderKind::Neuralwatt,
                OpenaiCompatibleKind::Openrouter => ProviderKind::Openrouter,
            },
            Self::Anthropic { .. } => ProviderKind::Anthropic,
            Self::Openai { .. } => ProviderKind::Openai,
            Self::Codex { .. } => ProviderKind::OpenaiCodex,
            Self::Subscription { kind, .. } => match kind {
                SubscriptionKind::AnthropicSubscription => ProviderKind::AnthropicSubscription,
                SubscriptionKind::Cursor => ProviderKind::Cursor,
            },
        }
    }

    /// The stop rules the input writes: quota used in percent, and balance in whole dollars.
    pub const fn stop_rules(&self) -> (Option<u8>, Option<u32>) {
        match self {
            Self::OpenaiCompatible {
                stop_at_quota_used_percent,
                stop_below_balance_usd,
                ..
            }
            | Self::Codex {
                stop_at_quota_used_percent,
                stop_below_balance_usd,
                ..
            }
            | Self::Subscription {
                stop_at_quota_used_percent,
                stop_below_balance_usd,
                ..
            } => (*stop_at_quota_used_percent, *stop_below_balance_usd),
            Self::Anthropic { .. } | Self::Openai { .. } => (None, None),
        }
    }

    fn validate(&self) -> Result<(), ValidationError> {
        self.validate_for(false, false)
    }

    /// Whether the input turns Fast on (Custom only). `None` for a kind that has no such field.
    pub const fn supports_fast(&self) -> Option<bool> {
        match self {
            Self::OpenaiCompatible { supports_fast, .. } => Some(*supports_fast),
            _ => None,
        }
    }

    fn check_supports_fast(&self) -> Result<(), ValidationError> {
        if self.supports_fast() == Some(true)
            && self.provider_kind() != ProviderKind::OpenaiCompatible
        {
            return Err(invalid(
                "supports_fast",
                "only a Custom (openai-compatible) provider takes it",
            ));
        }
        Ok(())
    }

    /// The Management key reference the input writes (OpenRouter only).
    pub const fn management_credential(&self) -> Option<&CredentialRef> {
        match self {
            Self::OpenaiCompatible {
                management_credential,
                ..
            } => management_credential.as_ref(),
            _ => None,
        }
    }

    fn check_management_credential(&self, auto_account: bool) -> Result<(), ValidationError> {
        let Some(reference) = self.management_credential() else {
            return Ok(());
        };
        if self.provider_kind() != ProviderKind::Openrouter {
            return Err(invalid(
                "management_credential",
                "only an OpenRouter provider has a management key",
            ));
        }
        reference.validate_management(auto_account)
    }

    fn check_stop_rules(&self) -> Result<(), ValidationError> {
        let (percent, balance) = self.stop_rules();
        let kind = self.provider_kind();
        if let Some(percent) = percent {
            if !(1..=100).contains(&percent) {
                return Err(invalid(
                    "stop_at_quota_used_percent",
                    "must be between 1 and 100",
                ));
            }
            if !kind.judges_quota_used() {
                return Err(invalid(
                    "stop_at_quota_used_percent",
                    "this provider's quota cannot be judged by used percent",
                ));
            }
        }
        if balance.is_some() && !kind.judges_balance() {
            return Err(invalid(
                "stop_below_balance_usd",
                "this provider reports no balance to judge",
            ));
        }
        Ok(())
    }

    /// Whether the input is an API key kind: a credential the person types a key for.
    fn is_api_key_kind(&self) -> bool {
        matches!(
            self,
            Self::OpenaiCompatible { .. } | Self::Anthropic { .. } | Self::Openai { .. }
        )
    }

    /// The sign-in that can be made for this input before it is saved (an Add form) and kept for
    /// `save_provider`: a Claude subscription provider or a Codex provider.
    pub const fn draft_sign_in_method(&self) -> Option<super::auth::LoginMethod> {
        match self {
            Self::Subscription {
                kind: SubscriptionKind::AnthropicSubscription,
                ..
            } => Some(super::auth::LoginMethod::ClaudeAgentSdk),
            Self::Codex { .. } => Some(super::auth::LoginMethod::Codex),
            _ => None,
        }
    }

    /// Whether [`Self::draft_sign_in_method`] names a sign-in.
    pub const fn is_draft_sign_in_kind(&self) -> bool {
        self.draft_sign_in_method().is_some()
    }

    /// `auto_account`: the keychain account may be empty, for the core to pick one when a key
    /// is saved with the provider. `auto_management` is the same for the Management key.
    fn validate_for(
        &self,
        auto_account: bool,
        auto_management: bool,
    ) -> Result<(), ValidationError> {
        check_request_limit(self.max_concurrent_requests())?;
        self.check_stop_rules()?;
        self.check_supports_fast()?;
        self.check_management_credential(auto_management)?;
        let (name, base_url, models, excluded, default_model) = match self {
            Self::OpenaiCompatible {
                name,
                base_url,
                credential,
                models,
                excluded_models,
                default_model,
                ..
            }
            | Self::Anthropic {
                name,
                base_url,
                credential,
                models,
                excluded_models,
                default_model,
                ..
            }
            | Self::Openai {
                name,
                base_url,
                credential,
                models,
                excluded_models,
                default_model,
                ..
            } => {
                credential.validate_for(auto_account)?;
                (
                    name,
                    base_url,
                    models,
                    excluded_models.as_slice(),
                    default_model,
                )
            }
            Self::Codex {
                name,
                account,
                base_url,
                models,
                default_model,
                ..
            } => {
                check_line("account", account, MAX_NAME_BYTES, false)?;
                (name, base_url, models, &[][..], default_model)
            }
            Self::Subscription {
                name,
                account,
                base_url,
                models,
                excluded_models,
                default_model,
                ..
            } => {
                check_line("account", account, MAX_NAME_BYTES, auto_account)?;
                (
                    name,
                    base_url,
                    models,
                    excluded_models.as_slice(),
                    default_model,
                )
            }
        };
        check_line("name", name, MAX_NAME_BYTES, false)?;
        // A Codex provider always goes to its fixed endpoint: its address may be empty.
        let address_optional = matches!(self, Self::Codex { .. });
        check_line("base_url", base_url, MAX_VALUE_BYTES, address_optional)?;
        check_line("default_model", default_model, MAX_NAME_BYTES, true)?;
        check_count("models", models.len(), MAX_MODELS)?;
        for model in models {
            check_line("model", &model.id, MAX_NAME_BYTES, false)?;
            if model
                .context_override
                .is_some_and(|window| window == 0 || window > MAX_CONTEXT_OVERRIDE)
            {
                return Err(invalid("context_override", "out of range"));
            }
        }
        check_count("excluded_models", excluded.len(), MAX_MODELS)?;
        for model in excluded {
            check_line("excluded_model", model, MAX_NAME_BYTES, false)?;
        }
        Ok(())
    }
}

/// Save a new `provider` or edit/rename the profile named `original_name`.
/// A conflicting provider name is rejected rather than replacing another profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveProvider {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_name: Option<String>,
    pub provider: ProviderInput,
    /// The API key to store together with a new provider. Accepted only for a new API key
    /// provider whose credential is a keychain entry with an empty `account`: the core picks
    /// the account, stores the key there and writes the reference. Never stored or echoed
    /// anywhere else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<super::auth::SecretValue>,
    /// The Management key to store with an OpenRouter provider, a new one or an edited one. The
    /// provider's `management_credential` must be a keychain entry with an empty `account`: the
    /// core picks the account, stores the key there and writes the reference (the account an
    /// earlier save of this kind named is removed when nothing refers to it any more). Never
    /// stored or echoed anywhere else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub management_key: Option<super::auth::SecretValue>,
    /// The sign-in of the form, kept by `start_login` with a `draft`: it becomes this provider's
    /// in the same save. Only for a new provider of a kind that
    /// [`ProviderInput::is_draft_sign_in_kind`] names, and not together with a key. For a Claude
    /// subscription provider the managed profile is bound to the account the sign-in showed, and
    /// the keychain account may be empty: the core writes the name. For a Codex provider the core
    /// writes the sign-in under a keychain account of its own, which replaces the given one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<OperationId>,
}

impl SaveProvider {
    fn validate(&self) -> Result<(), ValidationError> {
        if self.sign_in.is_some() {
            if self.original_name.is_some() {
                return Err(invalid(
                    "sign_in",
                    "a sign-in is saved only with a new provider",
                ));
            }
            if self.api_key.is_some() || self.management_key.is_some() {
                return Err(invalid("sign_in", "a sign-in is saved without a key"));
            }
            if !self.provider.is_draft_sign_in_kind() {
                return Err(invalid(
                    "sign_in",
                    "this provider has no sign-in to keep before it is saved",
                ));
            }
            return self.provider.validate_for(true, false);
        }
        if self.api_key.is_none() && self.management_key.is_none() {
            return self.provider.validate();
        }
        if let Some(key) = &self.management_key {
            key.validate("management_key")?;
            let kept = matches!(
                self.provider.management_credential(),
                Some(CredentialRef::Keyring { account, .. }) if account.is_empty()
            );
            if !kept || self.provider.provider_kind() != ProviderKind::Openrouter {
                return Err(invalid(
                    "management_key",
                    "a management key is saved only with an OpenRouter provider and a keychain account the core picks",
                ));
            }
        }
        let auto_management = self.management_key.is_some();
        let Some(key) = &self.api_key else {
            return self.provider.validate_for(false, auto_management);
        };
        key.validate("api_key")?;
        let (ProviderInput::OpenaiCompatible { credential, .. }
        | ProviderInput::Anthropic { credential, .. }
        | ProviderInput::Openai { credential, .. }) = &self.provider
        else {
            return Err(invalid("api_key", "this provider has no API key"));
        };
        if self.original_name.is_some() {
            return Err(invalid(
                "api_key",
                "only a new provider can be saved with a key",
            ));
        }
        match credential {
            CredentialRef::Keyring { account, .. } if account.is_empty() => {}
            _ => {
                return Err(invalid(
                    "api_key",
                    "a key is saved only with a keychain account the core picks",
                ));
            }
        }
        self.provider.validate_for(true, auto_management)
    }
}

/// Set or remove `max_concurrent_requests` of the saved provider `name`, whatever its type, and
/// nothing else of it: this is how a provider the form cannot write back (an OpenAI API,
/// OpenRouter or GitHub Copilot profile) gets its limit. `None` removes the key (no limit). The
/// provider must be defined by the file itself, and no other layer may define the key; an
/// unchanged value writes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveProviderRequestLimit {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_requests: Option<u32>,
}

impl SaveProviderRequestLimit {
    fn validate(&self) -> Result<(), ValidationError> {
        check_line("name", &self.name, MAX_NAME_BYTES, false)?;
        check_request_limit(self.max_concurrent_requests)
    }
}

/// A cap on in-flight requests is a positive whole number.
fn check_request_limit(limit: Option<u32>) -> Result<(), ValidationError> {
    if limit == Some(0) {
        return Err(invalid(
            "max_concurrent_requests",
            "must be a positive whole number",
        ));
    }
    Ok(())
}

/// Set the limit on resident Claude Agent SDK sessions (one value for the whole core) and apply
/// it: the file is written, then the models are reloaded, in one operation. The reload applies
/// the whole saved file, other saved changes included. A limit the saved configuration already
/// has writes nothing (the reload still runs when the saved file is not applied). `revision` of
/// a failed operation is present only when this operation wrote the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveResidentSessionLimit {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub max_resident_sessions: u32,
}

impl SaveResidentSessionLimit {
    fn validate(&self) -> Result<(), ValidationError> {
        if self.max_resident_sessions == 0 {
            return Err(invalid(
                "max_resident_sessions",
                "must be a positive whole number",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteProvider {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub name: String,
}

/// Apply the saved file to the models the requests that follow use, the next
/// request of a running conversation included. What was already sent is kept:
/// the reload never rewrites a provider prefix. Saves apply themselves; this
/// retries after a failed apply, or applies a file changed outside the settings
/// saves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReloadModels {
    pub operation_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum SettingsCommand {
    RefreshSettings(RefreshSettings),
    SaveDocument(SaveDocument),
    SaveProvider(Box<SaveProvider>),
    SaveProviderRequestLimit(SaveProviderRequestLimit),
    SaveResidentSessionLimit(SaveResidentSessionLimit),
    DeleteProvider(DeleteProvider),
    ReloadModels(ReloadModels),
    SaveFeatureSettings(SaveFeatureSettings),
    FetchProviderModels(FetchProviderModels),
    PrepareInitialRouting(PrepareInitialRouting),
    ResolveInitialRouting(ResolveInitialRouting),
    PrepareGeneratedRoutes(PrepareGeneratedRoutes),
    AddGeneratedRoutes(AddGeneratedRoutes),
    SaveRouting(SaveRouting),
    DeleteRoute(DeleteRoute),
    SaveRoleBinding(Box<SaveRoleBinding>),
    CreateRoleProfile(CreateRoleProfile),
    DeleteRoleProfile(DeleteRoleProfile),
    SetProjectRoleProfile(SetProjectRoleProfile),
    SaveProjectDiscordSettings(SaveProjectDiscordSettings),
    SetProjectDiscordEnabled(SetProjectDiscordEnabled),
    ResumeProjectDiscordWrites(ResumeProjectDiscordWrites),
}

impl SettingsCommand {
    pub fn required_capability(&self) -> Capability {
        Capability::Commands
    }

    /// The operation this command names.
    pub fn operation_id(&self) -> &OperationId {
        match self {
            Self::RefreshSettings(c) => &c.operation_id,
            Self::SaveDocument(c) => &c.operation_id,
            Self::SaveProvider(c) => &c.operation_id,
            Self::SaveProviderRequestLimit(c) => &c.operation_id,
            Self::SaveResidentSessionLimit(c) => &c.operation_id,
            Self::DeleteProvider(c) => &c.operation_id,
            Self::ReloadModels(c) => &c.operation_id,
            Self::SaveFeatureSettings(c) => &c.operation_id,
            Self::FetchProviderModels(c) => &c.operation_id,
            Self::PrepareInitialRouting(c) => &c.operation_id,
            Self::ResolveInitialRouting(c) => &c.operation_id,
            Self::PrepareGeneratedRoutes(c) => &c.operation_id,
            Self::AddGeneratedRoutes(c) => &c.operation_id,
            Self::SaveRouting(c) => &c.operation_id,
            Self::DeleteRoute(c) => &c.operation_id,
            Self::SaveRoleBinding(c) => &c.operation_id,
            Self::CreateRoleProfile(c) => &c.operation_id,
            Self::DeleteRoleProfile(c) => &c.operation_id,
            Self::SetProjectRoleProfile(c) => &c.operation_id,
            Self::SaveProjectDiscordSettings(c) => &c.operation_id,
            Self::SetProjectDiscordEnabled(c) => &c.operation_id,
            Self::ResumeProjectDiscordWrites(c) => &c.operation_id,
        }
    }

    pub fn kind(&self) -> SettingsOperationKind {
        match self {
            Self::RefreshSettings(_) => SettingsOperationKind::Refresh,
            Self::SaveDocument(_) => SettingsOperationKind::SaveDocument,
            Self::SaveProvider(_) => SettingsOperationKind::SaveProvider,
            Self::SaveProviderRequestLimit(_) => SettingsOperationKind::SaveProviderRequestLimit,
            Self::SaveResidentSessionLimit(_) => SettingsOperationKind::SaveResidentSessionLimit,
            Self::DeleteProvider(_) => SettingsOperationKind::DeleteProvider,
            Self::ReloadModels(_) => SettingsOperationKind::ReloadModels,
            Self::SaveFeatureSettings(_) => SettingsOperationKind::SaveFeatureSettings,
            Self::FetchProviderModels(_) => SettingsOperationKind::FetchProviderModels,
            Self::PrepareInitialRouting(_) => SettingsOperationKind::PrepareInitialRouting,
            Self::ResolveInitialRouting(_) => SettingsOperationKind::ResolveInitialRouting,
            Self::PrepareGeneratedRoutes(_) => SettingsOperationKind::PrepareGeneratedRoutes,
            Self::AddGeneratedRoutes(_) => SettingsOperationKind::AddGeneratedRoutes,
            Self::SaveRouting(_) => SettingsOperationKind::SaveRouting,
            Self::DeleteRoute(_) => SettingsOperationKind::DeleteRoute,
            Self::SaveRoleBinding(_) => SettingsOperationKind::SaveRoleBinding,
            Self::CreateRoleProfile(_) => SettingsOperationKind::CreateRoleProfile,
            Self::DeleteRoleProfile(_) => SettingsOperationKind::DeleteRoleProfile,
            Self::SetProjectRoleProfile(_) => SettingsOperationKind::SetProjectRoleProfile,
            Self::SaveProjectDiscordSettings(_) => {
                SettingsOperationKind::SaveProjectDiscordSettings
            }
            Self::SetProjectDiscordEnabled(_) => SettingsOperationKind::SetProjectDiscordEnabled,
            Self::ResumeProjectDiscordWrites(_) => {
                SettingsOperationKind::ResumeProjectDiscordWrites
            }
        }
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::RefreshSettings(_) | Self::ReloadModels(_) => Ok(()),
            Self::SaveDocument(c) => {
                check_text("text", &c.text, MAX_DOCUMENT_BYTES, true)?;
                // A NUL byte is a control character check_text already refuses.
                Ok(())
            }
            Self::SaveProvider(c) => {
                if let Some(original) = &c.original_name {
                    check_line("original_name", original, MAX_NAME_BYTES, false)?;
                }
                c.validate()
            }
            Self::SaveProviderRequestLimit(c) => c.validate(),
            Self::SaveResidentSessionLimit(c) => c.validate(),
            Self::DeleteProvider(c) => check_line("name", &c.name, MAX_NAME_BYTES, false),
            Self::SaveFeatureSettings(c) => c.changes.validate(),
            Self::FetchProviderModels(c) => c.validate(),
            Self::PrepareInitialRouting(c) => {
                check_line("provider", &c.provider, MAX_NAME_BYTES, false)
            }
            Self::ResolveInitialRouting(_) => Ok(()),
            Self::PrepareGeneratedRoutes(c) => c.validate(),
            Self::AddGeneratedRoutes(c) => c.validate(),
            Self::SaveRouting(c) => c.validate(),
            Self::DeleteRoute(c) => c.validate(),
            Self::SaveRoleBinding(c) => c.validate(),
            Self::CreateRoleProfile(c) => c.validate(),
            Self::DeleteRoleProfile(c) => c.validate(),
            Self::SetProjectRoleProfile(c) => c.validate(),
            Self::SaveProjectDiscordSettings(c) => c.validate(),
            Self::SetProjectDiscordEnabled(_) => Ok(()),
            Self::ResumeProjectDiscordWrites(c) => c.validate(),
        }
    }
}

/// Prepare a preview from the saved settings, never from client-supplied TOML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareInitialRouting {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub provider: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveInitialRouting {
    pub operation_id: OperationId,
    pub prepare_id: OperationId,
    pub approved: bool,
}

/// What a command answers: the operation it started, in the state it has now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum SettingsResult {
    Operation(SettingsOperationView),
}

// ---- queries --------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum SettingsQuery {
    /// The snapshot the core holds (`refresh` reads the file again).
    GetSettingsSnapshot {},
    /// The Features screen's settings: saved, running and waiting for a restart.
    GetFeatureSettings {},
    ModelChoices {
        project: crate::ids::ProjectId,
    },
    GetSettingsOperation {
        operation_id: OperationId,
    },
    /// The retained operations, newest first.
    ListSettingsOperations {},
    /// What a finished `fetch_provider_models` found. It lives as long as the
    /// operation does.
    GetProviderModels {
        operation_id: OperationId,
    },
    /// What a finished `save_provider` did to the routes. It lives as long as the operation
    /// does.
    GetRouteAppendReport {
        operation_id: OperationId,
    },
    GetInitialRoutingPreview {
        operation_id: OperationId,
    },
    /// What a finished `prepare_generated_routes` proposes. It lives as long as the operation
    /// does.
    GetGeneratedRoutePreview {
        operation_id: OperationId,
    },
    /// One role profile of the saved file as the Routing and Agent roles screens edit it
    /// (`None`: `default`). An unknown named profile is `not_found`.
    GetBindingSettings {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
    },
    /// The role configuration a project selects, read from the project's own file; only the
    /// project dialog asks for it.
    GetProjectRoleProfile {
        project: crate::ids::ProjectId,
    },
    /// The Discord connection, reply and sync status of a registered project. Read-only: it
    /// starts no check and changes nothing.
    GetProjectDiscordStatus {
        project: crate::ids::ProjectId,
    },
    /// The Discord form of a registered project: the values of its binding, where it is defined
    /// and the keyring account of its token. Read-only; no secret and no keyring access.
    GetProjectDiscordSettings {
        project: crate::ids::ProjectId,
    },
}

impl SettingsQuery {
    pub fn required_capability(&self) -> Capability {
        Capability::Queries
    }

    pub fn validate(&self, _limits: &WireLimits) -> Result<(), ValidationError> {
        if let Self::GetBindingSettings {
            profile: Some(profile),
        } = self
        {
            check_line("profile", profile, MAX_NAME_BYTES, false)?;
        }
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
pub enum SettingsReply {
    ModelChoices(ProjectModelChoices),
    Settings(Box<SettingsSnapshot>),
    FeatureSettings(Box<FeatureSettingsView>),
    Operation(SettingsOperationView),
    Operations {
        operations: Vec<SettingsOperationView>,
    },
    ProviderModels(ProviderModelCandidates),
    RouteAppendReport(Box<RouteAppendReport>),
    InitialRoutingPreview(InitialRoutingPreview),
    GeneratedRoutePreview(Box<GeneratedRoutePreview>),
    BindingSettings(Box<BindingSettingsView>),
    ProjectRoleProfile(ProjectRoleProfileReply),
    ProjectDiscordStatus(ProjectDiscordStatus),
    ProjectDiscordSettings(Box<ProjectDiscordSettingsReply>),
}

/// A bounded, credential-free view. The host alone holds the proposed bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitialRoutingPreview {
    pub prepare_id: OperationId,
    pub revision: SettingsRevision,
    pub destination: String,
    pub provider: String,
    pub default_model: String,
    pub started_without_providers: bool,
    pub rows: Vec<InitialRoutingRow>,
    pub problems: Vec<String>,
}

impl InitialRoutingPreview {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("destination", &self.destination, MAX_VALUE_BYTES, false)?;
        check_line("provider", &self.provider, MAX_NAME_BYTES, false)?;
        check_line("default_model", &self.default_model, MAX_NAME_BYTES, true)?;
        check_count("rows", self.rows.len(), 9)?;
        check_count("problems", self.problems.len(), 4)?;
        for row in &self.rows {
            check_line("role", &row.role, MAX_NAME_BYTES, false)?;
            check_line("before", &row.before, MAX_MESSAGE_BYTES, false)?;
            check_line("after", &row.after, MAX_MESSAGE_BYTES, false)?;
            check_line("reason", &row.reason, MAX_MESSAGE_BYTES, false)?;
        }
        for problem in &self.problems {
            check_line("problem", problem, MAX_MESSAGE_BYTES, false)?;
        }
        Ok(())
    }

    pub fn can_approve(&self) -> bool {
        self.problems.is_empty()
            && !self
                .rows
                .iter()
                .any(|row| row.status == InitialRoutingStatus::Conflict)
            && self
                .rows
                .iter()
                .any(|row| row.status == InitialRoutingStatus::Add)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitialRoutingRow {
    pub role: String,
    pub status: InitialRoutingStatus,
    pub before: String,
    pub after: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitialRoutingStatus {
    Keep,
    Add,
    Conflict,
}

/// Credential-free metadata from one applied project-model snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectModelChoices {
    pub project: crate::ids::ProjectId,
    pub profiles: Vec<ModelProfileChoice>,
    pub worker: RoleModelChoice,
    pub orchestrator: RoleModelChoice,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelProfileChoice {
    pub name: String,
    pub provider_type: ProviderKind,
    pub models: Vec<String>,
    pub default_model: Option<String>,
    pub effort_levels: std::collections::BTreeMap<String, Vec<String>>,
    /// The speeds and Daybreak programs the profile's adapter can carry; absent: only
    /// standard and off. What each model offers within it is read from the provider's model
    /// list (`fetch_provider_models`), the one discovery path.
    #[serde(
        default,
        skip_serializing_if = "crate::model_attributes::AttributeReach::is_none"
    )]
    pub attributes: crate::model_attributes::AttributeReach,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleModelChoice {
    pub model: String,
    pub reasoning_effort: Option<String>,
    /// The speed the role's member sends; absent means standard.
    #[serde(
        default,
        skip_serializing_if = "crate::model_attributes::ModelSpeed::is_default"
    )]
    pub speed: crate::model_attributes::ModelSpeed,
    /// The Daybreak the role's member sends; absent means off.
    #[serde(
        default,
        skip_serializing_if = "crate::model_attributes::DaybreakAccess::is_default"
    )]
    pub daybreak: crate::model_attributes::DaybreakAccess,
}

impl SettingsReply {
    pub fn validate(&self, _limits: &WireLimits) -> Result<(), ValidationError> {
        match self {
            Self::ModelChoices(catalog) => {
                check_count("profiles", catalog.profiles.len(), MAX_PROVIDERS)?;
                for profile in &catalog.profiles {
                    check_line("profile.name", &profile.name, MAX_NAME_BYTES, false)?;
                    check_count("profile.models", profile.models.len(), MAX_MODELS)?;
                    for model in &profile.models {
                        check_line("profile.model", model, MAX_NAME_BYTES, false)?;
                    }
                    if let Some(model) = &profile.default_model {
                        check_line("profile.default_model", model, MAX_NAME_BYTES, false)?;
                    }
                    check_count(
                        "profile.effort_levels",
                        profile.effort_levels.len(),
                        MAX_MODELS,
                    )?;
                    for (model, efforts) in &profile.effort_levels {
                        check_line("profile.effort_model", model, MAX_NAME_BYTES, false)?;
                        check_count("profile.efforts", efforts.len(), MAX_MODELS)?;
                        for effort in efforts {
                            check_line("profile.effort", effort, MAX_NAME_BYTES, false)?;
                        }
                    }
                }
                for role in [&catalog.worker, &catalog.orchestrator] {
                    check_line("role.model", &role.model, MAX_VALUE_BYTES, true)?;
                    if let Some(effort) = &role.reasoning_effort {
                        check_line("role.reasoning_effort", effort, MAX_NAME_BYTES, false)?;
                    }
                }
                Ok(())
            }
            Self::Settings(snapshot) => {
                check_text("document", &snapshot.document, MAX_DOCUMENT_BYTES, true)?;
                check_count("providers", snapshot.providers.len(), MAX_PROVIDERS)?;
                check_count(
                    "include_notices",
                    snapshot.include_notices.len(),
                    MAX_INCLUDE_NOTICES,
                )?;
                for notice in &snapshot.include_notices {
                    check_line("include_notice", notice, MAX_INCLUDE_NOTICE_BYTES, false)?;
                }
                if let Some(resident) = &snapshot.resident_sessions {
                    if resident.saved == 0 || resident.running == Some(0) {
                        return Err(invalid(
                            "resident_sessions",
                            "a session limit is a positive whole number",
                        ));
                    }
                    check_count(
                        "resident_sessions.profiles",
                        resident.profiles.len(),
                        MAX_PROVIDERS,
                    )?;
                    check_count(
                        "resident_sessions.set_by",
                        resident.set_by.len(),
                        MAX_PROVIDERS,
                    )?;
                    for name in resident.profiles.iter().chain(&resident.set_by) {
                        check_line("resident_sessions.name", name, MAX_NAME_BYTES, false)?;
                    }
                }
                check_count(
                    "provider_templates",
                    snapshot.provider_templates.len(),
                    MAX_PROVIDER_TEMPLATES,
                )?;
                for template in &snapshot.provider_templates {
                    check_line(
                        "template.name_prefix",
                        &template.name_prefix,
                        MAX_NAME_BYTES,
                        false,
                    )?;
                    check_line(
                        "template.base_url",
                        &template.base_url,
                        MAX_VALUE_BYTES,
                        true,
                    )?;
                    check_line(
                        "template.default_model",
                        &template.default_model,
                        MAX_NAME_BYTES,
                        true,
                    )?;
                    check_count("template.models", template.models.len(), MAX_MODELS)?;
                    for model in &template.models {
                        check_line("template.model", model, MAX_NAME_BYTES, false)?;
                    }
                }
                Ok(())
            }
            Self::FeatureSettings(view) => {
                check_count(
                    "restart_pending",
                    view.restart_pending.len(),
                    MAX_FEATURE_SECTIONS,
                )?;
                view.validate_web_access()?;
                view.validate_run_js()
            }
            Self::ProviderModels(found) => found.validate(),
            Self::RouteAppendReport(report) => report.validate(),
            Self::InitialRoutingPreview(preview) => preview.validate(),
            Self::GeneratedRoutePreview(preview) => preview.validate(),
            Self::BindingSettings(view) => view.validate(),
            Self::ProjectRoleProfile(reply) => reply.validate(),
            Self::ProjectDiscordStatus(status) => status.validate(),
            Self::ProjectDiscordSettings(reply) => reply.validate(),
            Self::Operation(operation) => operation.validate(),
            Self::Operations { operations } => {
                check_count("operations", operations.len(), MAX_OPERATIONS)?;
                operations
                    .iter()
                    .try_for_each(SettingsOperationView::validate)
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
pub enum SettingsEvent {
    /// The saved or the applied revision changed; query the snapshot.
    SettingsSnapshotChanged {
        revision: SettingsRevision,
        /// `None`: not known after a failed reload; see the snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        applied_revision: Option<SettingsRevision>,
    },
    /// An operation ended; also readable with `get_operation`.
    SettingsOperationCompleted { operation: SettingsOperationView },
    /// The Discord status of a project may have changed; query it again. Ordered by `revision`
    /// within one core connection only.
    ProjectDiscordStatusChanged {
        project: crate::ids::ProjectId,
        revision: u64,
    },
}

impl SettingsEvent {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::SettingsOperationCompleted { operation } => operation.validate(),
            Self::SettingsSnapshotChanged { .. } | Self::ProjectDiscordStatusChanged { .. } => {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_provider_input_kind_is_listed_for_classification() {
        let credential = CredentialRef::Env { var: "KEY".into() };
        for input in [
            ProviderInput::OpenaiCompatible {
                name: "p".into(),
                kind: OpenaiCompatibleKind::OpenaiCompatible,
                base_url: "https://x.test".into(),
                credential,
                models: vec![],
                excluded_models: vec![],
                default_model: "m".into(),
                show_quota: None,
                max_concurrent_requests: None,
                stop_at_quota_used_percent: None,
                stop_below_balance_usd: None,
                management_credential: None,
                supports_fast: false,
            },
            ProviderInput::Anthropic {
                name: "a".into(),
                base_url: "https://x.test".into(),
                credential: CredentialRef::Keyring {
                    service: "evorch".into(),
                    account: "claude-api".into(),
                },
                models: vec![],
                excluded_models: vec![],
                default_model: "m".into(),
                max_concurrent_requests: None,
            },
            ProviderInput::Openai {
                name: "o".into(),
                base_url: "https://x.test/v1".into(),
                credential: CredentialRef::Keyring {
                    service: "evorch".into(),
                    account: String::new(),
                },
                models: vec![],
                excluded_models: vec![],
                default_model: "m".into(),
                max_concurrent_requests: None,
            },
            ProviderInput::Codex {
                name: "c".into(),
                account: "codex".into(),
                base_url: "https://x.test".into(),
                models: vec![],
                default_model: String::new(),
                show_quota: None,
                max_concurrent_requests: None,
                stop_at_quota_used_percent: None,
                stop_below_balance_usd: None,
            },
            ProviderInput::Subscription {
                name: "s".into(),
                kind: SubscriptionKind::Cursor,
                account: "cursor".into(),
                base_url: "https://x.test".into(),
                models: vec![],
                excluded_models: vec![],
                default_model: "m".into(),
                show_quota: None,
                max_concurrent_requests: None,
                stop_at_quota_used_percent: None,
                stop_below_balance_usd: None,
            },
        ] {
            let wire = serde_json::to_value(&input).unwrap();
            assert!(PROVIDER_INPUT_KINDS.contains(&wire["type"].as_str().unwrap()));
            assert_eq!(
                serde_json::from_value::<ProviderInput>(wire).unwrap(),
                input
            );
        }
    }

    /// A reload that failed part-way leaves the applied state unknown: a value of
    /// its own on the wire (the field is absent, never an old-looking revision),
    /// which survives a round trip with its reason.
    #[test]
    fn an_unknown_applied_state_is_absent_on_the_wire_and_round_trips() {
        let revision = SettingsRevision::from_bytes(&[0x22; 32]);
        let unknown = SettingsSnapshot {
            include_notices: Vec::new(),
            resident_sessions: None,
            revision: revision.clone(),
            applied_revision: None,
            apply_failure: Some("a project did not load".into()),
            document: String::new(),
            providers: vec![],
            provider_templates: vec![],
            problem: None,
        };
        let wire = serde_json::to_value(&unknown).unwrap();
        assert!(wire.get("applied_revision").is_none(), "{wire}");
        assert_eq!(wire["apply_failure"], "a project did not load");
        assert_eq!(
            serde_json::from_value::<SettingsSnapshot>(wire).unwrap(),
            unknown
        );
        assert!(unknown.pending_apply());

        let known = SettingsSnapshot {
            include_notices: Vec::new(),
            resident_sessions: None,
            applied_revision: Some(revision.clone()),
            apply_failure: None,
            ..unknown
        };
        let wire = serde_json::to_value(&known).unwrap();
        assert!(wire.get("apply_failure").is_none(), "{wire}");
        assert_eq!(wire["applied_revision"], wire["revision"]);
        assert!(!known.pending_apply());

        let event = SettingsEvent::SettingsSnapshotChanged {
            revision,
            applied_revision: None,
        };
        let wire = serde_json::to_value(&event).unwrap();
        assert!(wire["payload"].get("applied_revision").is_none(), "{wire}");
        assert_eq!(
            serde_json::from_value::<SettingsEvent>(wire).unwrap(),
            event
        );
    }

    // Given: the session-limit command and snapshot view
    // When: a zero limit is sent, or a snapshot carries a zero saved or running limit
    // Then: the command and the reply are refused, and positive values are accepted
    #[test]
    fn a_resident_session_limit_is_a_positive_whole_number() {
        let save = |limit| {
            SettingsCommand::SaveResidentSessionLimit(SaveResidentSessionLimit {
                operation_id: OperationId::new("op").unwrap(),
                expected_revision: SettingsRevision::from_bytes(&[0; 32]),
                max_resident_sessions: limit,
            })
        };
        assert!(save(0).validate().is_err());
        assert!(save(1).validate().is_ok());
        assert!(save(u32::MAX).validate().is_ok());

        let reply = |saved, running| {
            SettingsReply::Settings(Box::new(SettingsSnapshot {
                revision: SettingsRevision::from_bytes(&[1; 32]),
                applied_revision: None,
                apply_failure: None,
                document: String::new(),
                providers: vec![],
                provider_templates: vec![],
                problem: None,
                include_notices: vec![],
                resident_sessions: Some(ResidentSessionsView {
                    saved,
                    running,
                    set_by: vec![],
                    profiles: vec!["claude".into()],
                }),
            }))
        };
        let limits = WireLimits::default();
        assert!(reply(4, Some(10)).validate(&limits).is_ok());
        assert!(reply(4, None).validate(&limits).is_ok());
        assert!(reply(0, Some(10)).validate(&limits).is_err());
        assert!(reply(4, Some(0)).validate(&limits).is_err());
    }

    #[test]
    fn a_revision_is_fixed_lowercase_hex_and_a_document_is_bounded() {
        assert!(SettingsRevision::new("AB".repeat(32)).is_err());
        assert!(SettingsRevision::new("ab".repeat(31)).is_err());
        assert!(SettingsRevision::new("ab".repeat(32)).is_ok());
        let command = SettingsCommand::SaveDocument(SaveDocument {
            operation_id: OperationId::new("op").unwrap(),
            expected_revision: SettingsRevision::from_bytes(&[0; 32]),
            text: "x".repeat(MAX_DOCUMENT_BYTES + 1),
        });
        assert!(command.validate().is_err());
    }

    #[test]
    fn an_anthropic_provider_input_is_checked_like_the_other_api_key_providers() {
        let save = |credential| {
            SettingsCommand::SaveProvider(Box::new(SaveProvider {
                sign_in: None,
                api_key: None,
                operation_id: OperationId::new("op").unwrap(),
                expected_revision: SettingsRevision::from_bytes(&[0; 32]),
                original_name: None,
                provider: ProviderInput::Anthropic {
                    name: "claude-api".into(),
                    base_url: "https://api.anthropic.com/v1".into(),
                    credential,
                    models: vec![],
                    excluded_models: vec![],
                    default_model: "claude-sonnet-4-6".into(),
                    max_concurrent_requests: None,
                },
                management_key: None,
            }))
        };
        assert!(
            save(CredentialRef::Env {
                var: "ANTHROPIC_API_KEY".into()
            })
            .validate()
            .is_ok()
        );
        assert!(
            save(CredentialRef::Env { var: String::new() })
                .validate()
                .is_err()
        );
    }

    #[test]
    fn a_key_is_accepted_only_for_a_new_api_key_provider_whose_account_the_core_picks() {
        let keyring = |account: &str| CredentialRef::Keyring {
            service: "evorch".into(),
            account: account.into(),
        };
        let openai = |credential| ProviderInput::Openai {
            name: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            credential,
            models: vec![],
            excluded_models: vec![],
            default_model: "m".into(),
            max_concurrent_requests: None,
        };
        let save = |provider, original: Option<&str>, key: Option<&str>| {
            SettingsCommand::SaveProvider(Box::new(SaveProvider {
                sign_in: None,
                api_key: key.map(crate::namespaces::auth::SecretValue::new),
                operation_id: OperationId::new("op").unwrap(),
                expected_revision: SettingsRevision::from_bytes(&[0; 32]),
                original_name: original.map(Into::into),
                provider,
                management_key: None,
            }))
        };
        assert!(
            save(openai(keyring("")), None, Some("test-draft-key-1"))
                .validate()
                .is_ok()
        );
        let refused = [
            // An account typed by the person is the existing route: no key rides with it.
            save(openai(keyring("mine")), None, Some("test-draft-key-1")),
            save(
                openai(CredentialRef::Env { var: "K".into() }),
                None,
                Some("test-draft-key-1"),
            ),
            save(
                openai(keyring("")),
                Some("openai"),
                Some("test-draft-key-1"),
            ),
            save(openai(keyring("")), None, Some("   ")),
            save(openai(keyring("")), None, Some("test-draft\nkey")),
            save(
                ProviderInput::Codex {
                    name: "c".into(),
                    account: "codex".into(),
                    base_url: "https://x.test".into(),
                    models: vec![],
                    default_model: String::new(),
                    show_quota: None,
                    max_concurrent_requests: None,
                    stop_at_quota_used_percent: None,
                    stop_below_balance_usd: None,
                },
                None,
                Some("test-draft-key-1"),
            ),
            // An empty account without a key is refused as before.
            save(openai(keyring("")), None, None),
        ];
        for command in refused {
            assert!(command.validate().is_err(), "{command:?}");
        }
        let too_long = "k".repeat(crate::namespaces::auth::MAX_SECRET_BYTES + 1);
        assert!(
            save(openai(keyring("")), None, Some(&too_long))
                .validate()
                .is_err()
        );
    }

    #[test]
    fn a_draft_is_an_api_key_provider_named_like_the_fetch_and_carries_a_usable_key() {
        let fetch = |input, provider: &str, key: &str| {
            SettingsCommand::FetchProviderModels(FetchProviderModels {
                sign_in: None,
                operation_id: OperationId::new("op").unwrap(),
                expected_revision: SettingsRevision::from_bytes(&[0; 32]),
                provider: provider.into(),
                draft: Some(ProviderDraft {
                    input,
                    api_key: crate::namespaces::auth::SecretValue::new(key),
                }),
            })
        };
        let custom = || ProviderInput::OpenaiCompatible {
            name: "work".into(),
            kind: OpenaiCompatibleKind::OpenaiCompatible,
            base_url: "https://x.test/v1".into(),
            credential: CredentialRef::Keyring {
                service: "evorch".into(),
                account: String::new(),
            },
            models: vec![],
            excluded_models: vec![],
            default_model: String::new(),
            show_quota: None,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            supports_fast: false,
        };
        assert!(
            fetch(custom(), "work", "test-draft-key-1")
                .validate()
                .is_ok()
        );
        assert!(
            fetch(custom(), "other", "test-draft-key-1")
                .validate()
                .is_err()
        );
        assert!(fetch(custom(), "work", " ").validate().is_err());
        let codex = ProviderInput::Codex {
            name: "work".into(),
            account: "codex".into(),
            base_url: "https://x.test".into(),
            models: vec![],
            default_model: String::new(),
            show_quota: None,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
        };
        assert!(fetch(codex, "work", "test-draft-key-1").validate().is_err());
    }

    #[test]
    fn a_request_limit_must_be_positive() {
        let save = |limit| {
            SettingsCommand::SaveProvider(Box::new(SaveProvider {
                sign_in: None,
                api_key: None,
                operation_id: OperationId::new("op").unwrap(),
                expected_revision: SettingsRevision::from_bytes(&[0; 32]),
                original_name: None,
                provider: ProviderInput::Codex {
                    name: "c".into(),
                    account: "codex".into(),
                    base_url: "https://x.test".into(),
                    models: vec![],
                    default_model: String::new(),
                    show_quota: None,
                    max_concurrent_requests: limit,
                    stop_at_quota_used_percent: None,
                    stop_below_balance_usd: None,
                },
                management_key: None,
            }))
        };
        assert!(save(None).validate().is_ok());
        assert!(save(Some(1)).validate().is_ok());
        assert!(save(Some(0)).validate().is_err());
    }

    #[test]
    fn a_request_limit_command_is_checked_like_the_provider_input() {
        let command = |name: &str, limit| {
            SettingsCommand::SaveProviderRequestLimit(SaveProviderRequestLimit {
                operation_id: OperationId::new("op").unwrap(),
                expected_revision: SettingsRevision::from_bytes(&[0; 32]),
                name: name.into(),
                max_concurrent_requests: limit,
            })
        };
        assert!(command("openai", None).validate().is_ok());
        assert!(command("openai", Some(8)).validate().is_ok());
        assert!(command("openai", Some(0)).validate().is_err());
        assert!(command("", Some(8)).validate().is_err());
    }

    #[test]
    fn a_stop_rule_is_accepted_only_for_a_kind_that_judges_it() {
        let compatible = |kind, percent, usd| ProviderInput::OpenaiCompatible {
            name: "p".into(),
            kind,
            base_url: "https://x.test/v1".into(),
            credential: CredentialRef::Env { var: "K".into() },
            models: vec![],
            excluded_models: vec![],
            default_model: String::new(),
            show_quota: None,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: percent,
            stop_below_balance_usd: usd,
            management_credential: None,
            supports_fast: false,
        };
        let codex = |percent| ProviderInput::Codex {
            name: "p".into(),
            account: "codex".into(),
            base_url: "https://x.test".into(),
            models: vec![],
            default_model: String::new(),
            show_quota: None,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: percent,
            stop_below_balance_usd: None,
        };
        let subscription = |kind, percent| ProviderInput::Subscription {
            name: "p".into(),
            kind,
            account: "acct".into(),
            base_url: "https://x.test".into(),
            models: vec![],
            excluded_models: vec![],
            default_model: String::new(),
            show_quota: None,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: percent,
            stop_below_balance_usd: None,
        };
        use OpenaiCompatibleKind::{Neuralwatt, OpenaiCompatible, OpencodeGo};
        // Quota used: Kimi, OpenCode Go, Codex and Claude subscription; never Cursor, Neuralwatt
        // or an endpoint that reports no quota.
        for kind in [OpenaiCompatibleKind::KimiSubscription, OpencodeGo] {
            assert!(compatible(kind, Some(90), None).validate().is_ok());
            assert!(compatible(kind, Some(0), None).validate().is_err());
            assert!(compatible(kind, Some(101), None).validate().is_err());
            assert!(compatible(kind, None, Some(5)).validate().is_err());
        }
        assert!(
            compatible(OpenaiCompatible, Some(90), None)
                .validate()
                .is_err()
        );
        assert!(
            compatible(OpenaiCompatible, None, Some(5))
                .validate()
                .is_err()
        );
        assert!(compatible(Neuralwatt, Some(90), None).validate().is_err());
        assert!(compatible(Neuralwatt, None, Some(5)).validate().is_ok());
        assert!(compatible(Neuralwatt, None, Some(0)).validate().is_ok());
        assert!(compatible(Neuralwatt, None, None).validate().is_ok());
        assert!(codex(Some(100)).validate().is_ok());
        assert!(codex(Some(101)).validate().is_err());
        let claude = SubscriptionKind::AnthropicSubscription;
        assert!(subscription(claude, Some(95)).validate().is_ok());
        assert!(
            subscription(SubscriptionKind::Cursor, Some(95))
                .validate()
                .is_err()
        );
        assert!(
            subscription(SubscriptionKind::Cursor, None)
                .validate()
                .is_ok()
        );
    }

    fn openrouter(
        credential: CredentialRef,
        management: Option<CredentialRef>,
        percent: Option<u8>,
        usd: Option<u32>,
    ) -> ProviderInput {
        ProviderInput::OpenaiCompatible {
            name: "or".into(),
            kind: OpenaiCompatibleKind::Openrouter,
            base_url: "https://openrouter.ai/api/v1".into(),
            credential,
            models: vec![],
            excluded_models: vec![],
            default_model: String::new(),
            show_quota: None,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: percent,
            stop_below_balance_usd: usd,
            management_credential: management,
            supports_fast: false,
        }
    }

    fn save_with(
        provider: ProviderInput,
        management_key: Option<&str>,
        original_name: Option<&str>,
    ) -> SaveProvider {
        SaveProvider {
            sign_in: None,
            operation_id: OperationId::new("op").unwrap(),
            expected_revision: SettingsRevision::new("0".repeat(64)).unwrap(),
            original_name: original_name.map(str::to_owned),
            provider,
            api_key: None,
            management_key: management_key.map(super::super::auth::SecretValue::new),
        }
    }

    // Given: an input that turns Fast on, of each OpenAI-compatible kind
    // When: it is validated
    // Then: only a Custom provider takes it; any other kind is refused, and off is always accepted
    #[test]
    fn supports_fast_is_refused_for_any_kind_but_custom() {
        let with = |kind, supports_fast| {
            let mut input = openrouter(CredentialRef::Env { var: "K".into() }, None, None, None);
            if let ProviderInput::OpenaiCompatible {
                kind: slot,
                supports_fast: flag,
                ..
            } = &mut input
            {
                *slot = kind;
                *flag = supports_fast;
            }
            input
        };
        assert!(
            with(OpenaiCompatibleKind::OpenaiCompatible, true)
                .validate()
                .is_ok()
        );
        for kind in [
            OpenaiCompatibleKind::KimiSubscription,
            OpenaiCompatibleKind::Openrouter,
            OpenaiCompatibleKind::OpencodeGo,
            OpenaiCompatibleKind::Neuralwatt,
        ] {
            assert!(with(kind, true).validate().is_err(), "{kind:?}");
            assert!(with(kind, false).validate().is_ok(), "{kind:?}");
        }
    }

    // Given: an OpenRouter input and the same Management key reference on other kinds
    // When: they are validated
    // Then: OpenRouter takes a reference and a balance rule (never a quota used rule); another kind
    //       refuses the reference
    #[test]
    fn only_openrouter_has_a_management_key_and_a_balance_rule() {
        let env = || CredentialRef::Env { var: "K".into() };
        let named = || CredentialRef::Keyring {
            service: "evorch".into(),
            account: "evorch-1".into(),
        };
        assert!(
            openrouter(env(), Some(named()), None, Some(5))
                .validate()
                .is_ok()
        );
        assert!(openrouter(env(), None, None, Some(0)).validate().is_ok());
        assert!(openrouter(env(), None, Some(90), None).validate().is_err());
        let mut compatible = openrouter(env(), Some(named()), None, None);
        if let ProviderInput::OpenaiCompatible { kind, .. } = &mut compatible {
            *kind = OpenaiCompatibleKind::OpenaiCompatible;
        }
        assert!(compatible.validate().is_err());
    }

    // Given: a save that carries a Management key
    // When: it is validated
    // Then: it is accepted for a new or an edited OpenRouter provider whose reference is a keychain
    //       entry with an empty account, and refused for any other shape; an empty account is
    //       refused when no key comes with it
    #[test]
    fn a_management_key_is_saved_only_with_an_empty_keychain_account_of_an_openrouter_provider() {
        let env = || CredentialRef::Env { var: "K".into() };
        let unset = || CredentialRef::Keyring {
            service: "evorch".into(),
            account: String::new(),
        };
        let named = || CredentialRef::Keyring {
            service: "evorch".into(),
            account: "evorch-1".into(),
        };
        let with = |management| openrouter(env(), management, None, None);
        for original in [None, Some("or")] {
            assert!(
                save_with(with(Some(unset())), Some("key"), original)
                    .validate()
                    .is_ok()
            );
        }
        assert!(
            save_with(with(Some(named())), Some("key"), None)
                .validate()
                .is_err()
        );
        assert!(
            save_with(with(Some(env())), Some("key"), None)
                .validate()
                .is_err()
        );
        assert!(save_with(with(None), Some("key"), None).validate().is_err());
        assert!(
            save_with(with(Some(unset())), Some(""), None)
                .validate()
                .is_err()
        );
        assert!(
            save_with(with(Some(unset())), None, None)
                .validate()
                .is_err()
        );
        let mut other = with(Some(unset()));
        if let ProviderInput::OpenaiCompatible { kind, .. } = &mut other {
            *kind = OpenaiCompatibleKind::Neuralwatt;
        }
        assert!(save_with(other, Some("key"), None).validate().is_err());
        let anthropic = ProviderInput::Anthropic {
            name: "a".into(),
            base_url: "https://x.test".into(),
            credential: env(),
            models: vec![],
            excluded_models: vec![],
            default_model: String::new(),
            max_concurrent_requests: None,
        };
        assert!(save_with(anthropic, Some("key"), None).validate().is_err());
    }
}
