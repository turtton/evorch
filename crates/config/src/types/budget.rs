//! run ごとのツール実行予算設定。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Limits for tool execution and stall detection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetConfig {
    /// Maximum number of tool executions per run (default: 1000).
    pub max_tool_calls: u32,
    /// Optional cumulative usage guard for operators who explicitly want a run-level cap.
    /// This is not a context-window limit and is disabled by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Optional cap, in seconds, on a run's active elapsed time (time spent waiting is excluded).
    /// Unset by default: runs have no elapsed-time cap. Lane roots are never capped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_elapsed_secs: Option<u64>,
    /// Number of rounds without a successful non-meta tool result that is tolerated (default: 100).
    pub max_no_progress_rounds: u32,
    /// Number of re-reads of the same file after the first that is tolerated (default: 20).
    pub max_file_rereads: u32,
    /// Stops when consecutive calls with the same name and arguments reach this count (default: 10).
    /// The ID is not compared. Even 0 stops at the first call.
    pub max_identical_tool_call_repeats: u32,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            max_tool_calls: 1000,
            max_tokens: None,
            max_elapsed_secs: None,
            max_no_progress_rounds: 100,
            max_file_rereads: 20,
            max_identical_tool_call_repeats: 10,
        }
    }
}
