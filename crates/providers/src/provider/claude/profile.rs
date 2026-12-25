//! The wire form of Claude reasoning controls. No model table lives here: the API-key backend
//! decides from the Models API (see `capabilities.rs` and `api_key.rs`) and the Claude Agent SDK
//! from what its own launched Claude Code reports (see `claude_agent_sdk::efforts`).

use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(crate) struct ClaudeReasoningControls {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_management: Option<Value>,
}
