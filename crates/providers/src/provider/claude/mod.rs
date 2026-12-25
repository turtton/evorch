//! Claude reasoning: the API-key backend decides from the Models API (`capabilities`, `api_key`);
//! the interim effort table in `profile` is read by the Agent SDK only.

mod api_key;
mod capabilities;
mod profile;

pub(super) use api_key::{ApiKeyInput, ApiKeyResolution, resolve_api_key};
pub(crate) use api_key::{level_list, short};
pub(crate) use capabilities::{CapabilityMap, EFFORTS, fetch_failure, models_api_error};
pub(super) use profile::ClaudeReasoningControls;
pub use profile::effort_levels;
