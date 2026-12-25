//! Claude reasoning: the API-key backend decides from the Models API (`capabilities`, `api_key`);
//! the Agent SDK decides from what its launched Claude Code reports (`claude_agent_sdk::efforts`).

mod api_key;
mod capabilities;
mod profile;

pub(super) use api_key::{ApiKeyInput, ApiKeyResolution, resolve_api_key};
pub(crate) use api_key::{level_list, short};
pub(crate) use capabilities::{CapabilityMap, EFFORTS, fetch_failure, models_api_error};
pub(super) use profile::ClaudeReasoningControls;
