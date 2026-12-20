//! ProviderClient の各プロバイダ実装を提供します。

pub mod anthropic;
pub mod codex;
pub mod openai;
pub mod openai_compatible;

pub mod kimi_quota;
pub mod neuralwatt_quota;
pub mod opencode_go_quota;
pub mod openrouter_balance;

mod api_key_quota;
pub use api_key_quota::{ApiKeyQuotaWindow, format_usd_cents, usd_cents};

pub mod claude;
pub mod cursor;

// ADR 0048: resident Claude Agent SDK backend of `anthropic-subscription`.
// Keep the common lifecycle, cache and recovery contracts on Windows, even
// though the Unix-only bridge cannot consume the launch and sign-in helpers.
#[cfg(any(unix, windows))]
#[cfg_attr(windows, allow(dead_code))]
pub mod claude_agent_sdk;

/// A run reached a terminal state: ends its Claude Agent SDK session, process
/// group and transcript copy. A no-op for a run that never used the SDK, and on
/// platforms without the backend.
pub fn release_agent_sdk_run(run_id: &str) {
    #[cfg(target_os = "linux")]
    claude_agent_sdk::release_run(run_id);
    #[cfg(not(target_os = "linux"))]
    let _ = run_id;
}

/// A child run finished naturally and its parent may ask it again: as
/// [`release_agent_sdk_run`], except that an idle session keeps its transcript copy and a
/// binding that releases it (processes, resident slot and scratch directories always go), so
/// that the next request resumes the same SDK session. A no-op for a run that never used the
/// SDK, and on platforms without the backend.
pub fn finish_agent_sdk_run(run_id: &str) {
    #[cfg(target_os = "linux")]
    claude_agent_sdk::finish_run(run_id);
    #[cfg(not(target_os = "linux"))]
    let _ = run_id;
}

/// A run's thread was deleted: as [`release_agent_sdk_run`], and nothing of the run stays,
/// not even the record that keeps a terminal run from sending again a first request whose
/// outcome is unknown.
pub fn forget_agent_sdk_run(run_id: &str) {
    #[cfg(target_os = "linux")]
    claude_agent_sdk::forget_run(run_id);
    #[cfg(not(target_os = "linux"))]
    let _ = run_id;
}
