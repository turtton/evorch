//! The one place that chooses the tool sandbox backend of this platform (ADR 0052).
//!
//! Linux uses bubblewrap. Every other platform, macOS included until its Seatbelt backend lands,
//! has no backend and fails closed: detection returns [`SandboxError::Unavailable`] without
//! starting anything, and there is no fallback to running unsandboxed.
//!
//! Callers that need the Linux PID namespace (evaluation measurement, benchmarks) keep using
//! [`crate::BwrapSandbox`] directly; they stay Linux-only.

use std::sync::Arc;

use crate::{config::SandboxConfig, error::SandboxError, exec::Sandbox};

/// The wording for the Seatbelt backend wherever it is named: its guarantee
/// level is explicitly weaker than the Linux sandbox (ADR 0052).
pub const SEATBELT_LEVEL: &str = "seatbelt (reduced guarantees)";

/// This platform's tool sandbox backend and its guarantee level, as the
/// core's startup log names it.
pub fn description() -> String {
    if cfg!(target_os = "linux") {
        "bubblewrap".to_owned()
    } else if cfg!(target_os = "macos") {
        format!("unavailable; the {SEATBELT_LEVEL} backend is not enabled yet")
    } else {
        "unavailable".to_owned()
    }
}

/// Detect this platform's backend for `config`, probing it without a spawn ledger.
pub fn detect(config: SandboxConfig) -> Result<Arc<dyn Sandbox>, SandboxError> {
    #[cfg(target_os = "linux")]
    {
        Ok(Arc::new(crate::BwrapSandbox::detect(config)?))
    }
    #[cfg(not(target_os = "linux"))]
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
    #[cfg(not(target_os = "linux"))]
    {
        drop((config, ledger));
        Err(unsupported())
    }
}

#[cfg(not(target_os = "linux"))]
fn unsupported() -> SandboxError {
    SandboxError::Unavailable {
        detail: format!(
            "no tool sandbox backend for {} yet (macOS: ADR 0052); tools stay disabled",
            std::env::consts::OS
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: this platform / When: its backend is described / Then: Linux names bubblewrap, and
    // macOS names Seatbelt with its reduced guarantee level and says it is not enabled.
    #[test]
    fn the_description_names_the_backend_and_its_level() {
        let description = description();
        if cfg!(target_os = "linux") {
            assert_eq!(description, "bubblewrap");
        } else if cfg!(target_os = "macos") {
            assert!(
                description.contains("seatbelt (reduced guarantees)"),
                "{description}"
            );
            assert!(description.starts_with("unavailable"), "{description}");
        }
    }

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
    #[cfg(not(target_os = "linux"))]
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
