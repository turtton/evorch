//! The one place that chooses the tool sandbox backend of this platform (ADR 0052).
//!
//! Linux uses bubblewrap and Windows uses a Less Privileged AppContainer.
//! Every other platform, macOS included until its Seatbelt backend lands,
//! has no backend and fails closed: detection returns [`SandboxError::Unavailable`] without
//! starting anything, and there is no fallback to running unsandboxed.
//!
//! Benchmark tools additionally require private processes. Evaluation measurement
//! still needs the Linux PID namespace until its typed backend is available.

use std::sync::Arc;

#[cfg(windows)]
pub use crate::windows::verifier::detect_benchmark_verifier;

use crate::{config::SandboxConfig, error::SandboxError, exec::Sandbox};

/// Benchmark agents cannot opt into network or shared host processes.
/// The Windows launch also requires a private, canonical directory and
/// an owner for every Job. Call this probe from a blocking worker.
pub fn detect_benchmark(
    root: std::path::PathBuf,
    ledger: Option<&crate::SpawnLedger>,
) -> Result<Arc<dyn Sandbox>, SandboxError> {
    #[cfg(windows)]
    return crate::windows::verifier::detect_agent(root, ledger);
    #[cfg(not(windows))]
    {
        let config = SandboxConfig::new(root)
            .isolate_processes()
            .allow_network(false);
        match ledger {
            Some(ledger) => detect_owned(config, ledger),
            None => detect(config),
        }
    }
}

/// Detect this platform's backend for `config`, probing it without a spawn ledger.
pub fn detect(config: SandboxConfig) -> Result<Arc<dyn Sandbox>, SandboxError> {
    #[cfg(target_os = "linux")]
    {
        Ok(Arc::new(crate::BwrapSandbox::detect(config)?))
    }
    #[cfg(windows)]
    {
        crate::windows::detect(config, None)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        drop(config);
        Err(unsupported())
    }
}

/// Like [`detect`], with the probe owned by `ledger`: a closed fence starts nothing.
pub fn detect_owned(
    config: SandboxConfig,
    ledger: &crate::SpawnLedger,
) -> Result<Arc<dyn Sandbox>, SandboxError> {
    #[cfg(target_os = "linux")]
    {
        Ok(Arc::new(crate::BwrapSandbox::detect_owned(config, ledger)?))
    }
    #[cfg(windows)]
    {
        crate::windows::detect(config, Some(ledger))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        drop((config, ledger));
        Err(unsupported())
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn unsupported() -> SandboxError {
    SandboxError::Unavailable {
        detail: format!(
            "no tool sandbox backend for {} yet (macOS: ADR 0052); tools stay disabled",
            std::env::consts::OS
        ),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // Given: a closed ledger fence and a recording bwrap first on PATH / When: the platform backend
    // is detected with that ledger / Then: detection fails and no bwrap ran, so the probe went
    // through the fenced ledger and not through an unowned launch, on every platform.
    #[test]
    fn a_closed_fence_starts_nothing() {
        let fake = crate::fake_bwrap::FakeBwrap::run_isolated(
            "platform::tests::a_closed_fence_starts_nothing",
            || {
                let dir = tempfile::tempdir().unwrap();
                let ledger = crate::SpawnLedger::new();
                ledger.close_fence();
                let result = detect_owned(SandboxConfig::new(dir.path().into()), &ledger);
                assert!(matches!(result, Err(SandboxError::Unavailable { .. })));
                assert_eq!(ledger.child_stats().registered, 0);
            },
        );
        if let Some(fake) = fake {
            assert!(!fake.ran(), "a probe ran despite the closed fence");
        }
    }

    // Given: a platform without a backend and a recording bwrap first on PATH / When: detecting,
    // with or without a ledger / Then: it fails closed and no bwrap ran, not even a probe whose
    // result was then discarded.
    #[cfg(not(any(target_os = "linux", windows)))]
    #[test]
    fn platforms_without_a_backend_fail_closed() {
        let fake = crate::fake_bwrap::FakeBwrap::run_isolated(
            "platform::tests::platforms_without_a_backend_fail_closed",
            || {
                let dir = tempfile::tempdir().unwrap();
                let ledger = crate::SpawnLedger::new();
                for result in [
                    detect(SandboxConfig::new(dir.path().into())),
                    detect_owned(SandboxConfig::new(dir.path().into()), &ledger),
                ] {
                    assert!(matches!(result, Err(SandboxError::Unavailable { .. })));
                }
                assert_eq!(ledger.child_stats().registered, 0);
            },
        );
        if let Some(fake) = fake {
            assert!(!fake.ran(), "a bwrap ran on a platform without a backend");
        }
    }
}
