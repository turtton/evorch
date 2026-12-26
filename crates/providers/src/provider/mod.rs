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
#[cfg(unix)]
pub mod claude_agent_sdk;

/// A run reached a terminal state: ends its Claude Agent SDK session, process
/// group and transcript copy. A no-op for a run that never used the SDK, and on
/// platforms without the backend.
pub fn release_agent_sdk_run(run_id: &str) {
    // With the platform switch off nothing of the backend runs, and nothing is recorded for
    // the run either (ADR 0053).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if claude_agent_sdk::PLATFORM_ENABLED {
        claude_agent_sdk::release_run(run_id);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = run_id;
}

/// A child run finished naturally and its parent may ask it again: as
/// [`release_agent_sdk_run`], except that an idle session keeps its transcript copy and a
/// binding that releases it (processes, resident slot and scratch directories always go), so
/// that the next request resumes the same SDK session. A no-op for a run that never used the
/// SDK, and on platforms without the backend.
pub fn finish_agent_sdk_run(run_id: &str) {
    // With the platform switch off nothing of the backend runs, and nothing is recorded for
    // the run either (ADR 0053).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if claude_agent_sdk::PLATFORM_ENABLED {
        claude_agent_sdk::finish_run(run_id);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = run_id;
}

/// Whether the next terminal end of the run ([`release_agent_sdk_run`] or
/// [`finish_agent_sdk_run`]) keeps its session record and transcript copy: `true` when the
/// host could not save the run's terminal history. Its processes and resident slot go all the
/// same. A no-op for a run that never used the SDK, and on platforms without the backend.
pub fn keep_agent_sdk_record(run_id: &str, keep: bool) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if claude_agent_sdk::PLATFORM_ENABLED {
        claude_agent_sdk::keep_record(run_id, keep);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = (run_id, keep);
}

/// A run's thread was deleted: as [`release_agent_sdk_run`], and nothing of the run stays,
/// not even the record that keeps a terminal run from sending again a first request whose
/// outcome is unknown.
pub fn forget_agent_sdk_run(run_id: &str) {
    // With the platform switch off nothing of the backend runs, and nothing is recorded for
    // the run either (ADR 0053).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if claude_agent_sdk::PLATFORM_ENABLED {
        claude_agent_sdk::forget_run(run_id);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = run_id;
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod agent_sdk_run_tests {
    // Given: a run whose thread is deleted
    // When: the deletion reaches the Agent SDK backend
    // Then: the backend records the run as deleted only where the platform switch is on; with it
    //       off (macOS until ADR 0053 step 6) nothing of the run is kept
    #[test]
    fn a_deleted_run_is_recorded_only_where_the_backend_is_on() {
        let run_id = "run-platform-switch-deleted";

        super::forget_agent_sdk_run(run_id);

        assert_eq!(
            super::claude_agent_sdk::run_is_deleted(run_id),
            super::claude_agent_sdk::PLATFORM_ENABLED
        );
    }
}
