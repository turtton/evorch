//! Model discovery for one provider (settings PR 2).
//!
//! The client names a provider that is already in the saved file; the core asks
//! the provider's endpoint for its models with the credential it already holds.
//! Nothing here carries a URL, a header or a secret: a client cannot point the
//! core at an address, and the answer is only model ids.
//!
//! One exception: a client may attach a [`ProviderDraft`], a provider that is not saved
//! yet and the API key typed for it. The core then asks that provider's address with that
//! key, uses both only for this command (nothing is stored, kept or read from the
//! keychain or the environment) and answers only model ids.
//!
//! The query handler of a host cannot wait for the network, so discovery is a
//! command: `fetch_provider_models` starts a tracked operation (the shared
//! contract of [`crate::operation`]) and answers at once with it `pending`. When
//! the operation is `Ready`, `get_provider_models` reads what it found. The
//! result is kept as long as the operation is in the core's table. A provider
//! kind with no discovery ends the operation `Failed` with
//! `unsupported_capability`; a provider that does not answer in time ends it
//! `Failed` too. Discovery changes no setting: the client decides what to add
//! and saves it with `save_provider`.
use super::{MAX_MODELS, ProviderInput, SettingsRevision};
use crate::{
    ids::OperationId,
    limits::MAX_NAME_BYTES,
    namespaces::auth::SecretValue,
    validation::{ValidationError, check_count, check_line},
};
use serde::{Deserialize, Serialize};

/// Ask the provider `provider` of the file at `expected_revision` for its models.
/// A file that changed since is refused with `stale_revision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchProviderModels {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    /// The profile name in the saved file; with a `draft`, the name of the draft.
    pub provider: String,
    /// A provider that is not saved yet, asked with its own key. `expected_revision` is not
    /// checked then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<ProviderDraft>,
    /// The sign-in a form made with `start_login` and a `draft`: the core answers with the models
    /// the sign-in found, asking nobody. Not together with a `draft`; `provider` is the form's
    /// name; `expected_revision` is not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<OperationId>,
}

/// An unsaved API key provider and the key typed for it. Input only; the key is used for
/// the one command it arrives with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderDraft {
    pub input: ProviderInput,
    pub api_key: SecretValue,
}

impl FetchProviderModels {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        check_line("provider", &self.provider, MAX_NAME_BYTES, false)?;
        if self.sign_in.is_some() && self.draft.is_some() {
            return Err(ValidationError::Inconsistent {
                field: "sign_in",
                reason: "a draft with a key and a sign-in cannot be asked together",
            });
        }
        let Some(draft) = &self.draft else {
            return Ok(());
        };
        if !draft.input.is_api_key_kind() {
            return Err(ValidationError::OutOfRange {
                field: "draft",
                reason: "only an API key provider can be asked before it is saved",
            });
        }
        if draft.input.name() != self.provider {
            return Err(ValidationError::Inconsistent {
                field: "draft",
                reason: "the draft is not the provider named",
            });
        }
        draft.input.validate_for(true, false)?;
        draft.api_key.validate("api_key")
    }
}

/// The model ids a provider offered, sorted and without duplicates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderModelCandidates {
    pub operation_id: OperationId,
    pub provider: String,
    /// At most [`MAX_MODELS`] ids.
    pub models: Vec<String>,
    /// The provider offered more than `models` holds.
    pub truncated: bool,
    /// What the catalog says of each of `models`, for a provider whose catalog says more
    /// than ids (a Codex subscription); empty otherwise. At most [`MAX_MODELS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<ModelCapabilities>,
    /// What the whole catalog says of the account, counted before `models` was cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountCapabilities>,
}

/// Whether a catalog establishes that a value can be used. `Unknown` is not a refusal:
/// the catalog was silent, empty where emptiness proves nothing, or unreadable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    Supported,
    Unsupported,
    Unknown,
}

/// What the catalog says of one model. Standard speed and Daybreak off are always usable and
/// have no entry here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCapabilities {
    /// The model id, one of `models`.
    pub id: String,
    /// The catalog's display name, for labels only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// At most [`MAX_EFFORTS`] reasoning efforts the model accepts, as the catalog names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning_effort: Option<String>,
    /// The `priority` service tier (fast).
    pub fast: CapabilityState,
    /// The `ultrafast` service tier.
    pub ultrafast: CapabilityState,
    pub daybreak_blue: CapabilityState,
    pub daybreak_red: CapabilityState,
}

/// What the models of one account say, per Daybreak program: `Supported` when any model
/// advertises it, `Unsupported` when every model lists programs and none holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountCapabilities {
    pub daybreak_blue: CapabilityState,
    pub daybreak_red: CapabilityState,
}

/// The most reasoning efforts one model carries.
pub const MAX_EFFORTS: usize = 16;
/// The longest effort name.
pub const MAX_EFFORT_BYTES: usize = 32;

impl ModelCapabilities {
    fn validate(&self) -> Result<(), ValidationError> {
        check_line("details.id", &self.id, MAX_NAME_BYTES, false)?;
        if let Some(name) = &self.display_name {
            check_line("details.display_name", name, MAX_NAME_BYTES, false)?;
        }
        check_count(
            "details.reasoning_efforts",
            self.reasoning_efforts.len(),
            MAX_EFFORTS,
        )?;
        for effort in self
            .reasoning_efforts
            .iter()
            .chain(&self.default_reasoning_effort)
        {
            check_line("details.reasoning_effort", effort, MAX_EFFORT_BYTES, false)?;
        }
        Ok(())
    }
}

impl ProviderModelCandidates {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        check_line("provider", &self.provider, MAX_NAME_BYTES, false)?;
        check_count("models", self.models.len(), MAX_MODELS)?;
        for model in &self.models {
            check_line("model", model, MAX_NAME_BYTES, false)?;
        }
        check_count("details", self.details.len(), MAX_MODELS)?;
        self.details
            .iter()
            .try_for_each(ModelCapabilities::validate)
    }
}
