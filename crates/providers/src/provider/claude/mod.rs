//! Claude reasoning profile shared by the API-key client and the Agent SDK.

mod api_key;
mod capabilities;
mod profile;

pub(super) use api_key::{ApiKeyInput, DEFAULT_TEMPERATURE_ONLY, resolve_api_key};
pub(crate) use capabilities::{
    CapabilityMap, EFFORTS, ModelCapabilities, fetch_failure, models_api_error,
};
pub use profile::effort_levels;
pub(super) use profile::{ClaudeReasoningControls, ClaudeWireProfile};
