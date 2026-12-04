//! ProviderClient の各プロバイダ実装を提供します。

pub mod anthropic;
pub mod codex;
pub mod openai;
pub mod openai_compatible;

pub mod kimi_quota;
pub mod neuralwatt_quota;
pub mod opencode_go_quota;

mod api_key_quota;
pub use api_key_quota::ApiKeyQuotaWindow;

pub mod claude;
pub mod cursor;

// ADR 0048: resident Claude Agent SDK backend of `anthropic-subscription`.
#[cfg(target_os = "linux")]
pub mod claude_agent_sdk;

/// What the runtime tells the Claude Agent SDK backend when it consumes a restart's
/// tools-only evidence for a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSdkCatalogChange {
    pub reason: String,
    pub old_build: String,
    pub new_build: String,
    pub old_effective_fingerprint: String,
    pub new_effective_fingerprint: String,
}

/// The runtime consumed the restart's tools-only evidence for `run_id`: the run's next
/// resume of a Claude Agent SDK session may start under the changed tool catalog, once.
/// A no-op on platforms without the backend, and for a run that never used it.
pub fn authorize_agent_sdk_catalog_change(run_id: &str, change: AgentSdkCatalogChange) {
    #[cfg(target_os = "linux")]
    claude_agent_sdk::authorize_catalog_change(
        run_id,
        claude_agent_sdk::CatalogAuthorization {
            reason: change.reason,
            old_build: change.old_build,
            new_build: change.new_build,
            old_effective_fingerprint: change.old_effective_fingerprint,
            new_effective_fingerprint: change.new_effective_fingerprint,
        },
    );
    #[cfg(not(target_os = "linux"))]
    let _ = (run_id, change);
}

/// A run reached a terminal state: ends its Claude Agent SDK session, process
/// group and transcript copy. A no-op for a run that never used the SDK, and on
/// platforms without the backend.
pub fn release_agent_sdk_run(run_id: &str) {
    #[cfg(target_os = "linux")]
    claude_agent_sdk::release_run(run_id);
    #[cfg(not(target_os = "linux"))]
    let _ = run_id;
}
