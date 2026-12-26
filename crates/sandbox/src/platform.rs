//! The one place that chooses the tool sandbox backend of this platform (ADR 0052).
//!
//! Linux uses bubblewrap and macOS uses Seatbelt, an explicitly weaker guarantee level. Every other
//! platform has no backend and fails closed: detection returns [`SandboxError::Unavailable`]
//! without starting anything, and there is no fallback to running unsandboxed. Without a Unix
//! launch the typed owners and the preflight also refuse every process start, in one function
//! here (D-NOPROC, #1954).
//!
//! Callers that need the Linux PID namespace (evaluation measurement, benchmarks) keep using
//! [`crate::BwrapSandbox`] directly; they stay Linux-only.

use std::sync::Arc;

use crate::{config::SandboxConfig, error::SandboxError, exec::Sandbox};

/// The wording for the Seatbelt backend wherever it is named: its guarantee
/// level is explicitly weaker than the Linux sandbox (ADR 0052).
pub const SEATBELT_LEVEL: &str = "seatbelt (reduced guarantees)";

/// A tool sandbox backend; each is one guarantee level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Bubblewrap,
    Seatbelt,
}

/// This platform's backend, or `None` where there is none.
pub fn backend() -> Option<Backend> {
    if cfg!(target_os = "linux") {
        Some(Backend::Bubblewrap)
    } else if cfg!(target_os = "macos") {
        Some(Backend::Seatbelt)
    } else {
        None
    }
}

/// This platform's tool sandbox backend and its guarantee level, as the
/// core's startup log names it.
pub fn description() -> String {
    match backend() {
        Some(Backend::Bubblewrap) => "bubblewrap".to_owned(),
        Some(Backend::Seatbelt) => SEATBELT_LEVEL.to_owned(),
        None => "unavailable".to_owned(),
    }
}

/// Detect this platform's backend for `config`, probing it without a spawn ledger.
pub fn detect(config: SandboxConfig) -> Result<Arc<dyn Sandbox>, SandboxError> {
    #[cfg(target_os = "linux")]
    {
        Ok(Arc::new(crate::BwrapSandbox::detect(config)?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(crate::seatbelt::SeatbeltSandbox::detect(config)?))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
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
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(crate::seatbelt::SeatbeltSandbox::detect_owned(
            config, ledger,
        )?))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        drop((config, ledger));
        Err(unsupported())
    }
}

/// The one decision whether a process may start where the typed owners have no Unix launch
/// (#1954 D-NOPROC). There is no tool sandbox backend here ([`backend`] is `None`) and no mode
/// admits an unsandboxed launch yet, so it always refuses.
#[cfg(not(unix))]
pub(crate) fn process_start(
    program: &std::ffi::OsStr,
) -> Result<std::convert::Infallible, SandboxError> {
    Err(SandboxError::Unavailable {
        detail: format!(
            "no tool sandbox backend for {}; starting {} is refused (D-NOPROC)",
            std::env::consts::OS,
            program.to_string_lossy()
        ),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn unsupported() -> SandboxError {
    SandboxError::Unavailable {
        detail: format!(
            "no tool sandbox backend for {}; tools stay disabled",
            std::env::consts::OS
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: this platform / When: its backend is described / Then: Linux names bubblewrap, and
    // macOS names Seatbelt with its reduced guarantee level.
    #[test]
    fn the_description_names_the_backend_and_its_level() {
        let description = description();
        if cfg!(target_os = "linux") {
            assert_eq!(description, "bubblewrap");
        } else if cfg!(target_os = "macos") {
            assert_eq!(description, "seatbelt (reduced guarantees)");
        }
    }

    // Given: a platform without a backend / When: detection runs with a closed and an open
    // ledger fence / Then: both are unavailable and nothing is registered.
    #[cfg(not(unix))]
    #[test]
    fn a_platform_without_a_backend_detects_nothing() {
        assert_eq!(backend(), None);
        assert_eq!(description(), "unavailable");
        let dir = tempfile::tempdir().unwrap();
        let config = || SandboxConfig::new(dir.path().into());
        assert!(matches!(
            detect(config()),
            Err(SandboxError::Unavailable { .. })
        ));
        let closed = crate::SpawnLedger::new();
        closed.close_fence();
        for ledger in [closed, crate::SpawnLedger::new()] {
            assert!(matches!(
                detect_owned(config(), &ledger),
                Err(SandboxError::Unavailable { .. })
            ));
            assert_eq!(ledger.child_stats().registered, 0);
        }
    }

    // Given: a closed ledger fence and a recording bwrap first on PATH / When: the platform backend
    // is detected with that ledger / Then: detection fails and nothing ran (no bwrap, and no
    // probe registered with the ledger), so the probe went through the fenced ledger and not
    // through an unowned launch, on every platform.
    #[cfg(unix)]
    #[test]
    fn a_closed_fence_starts_nothing() {
        let fake = crate::fake_bwrap::FakeBwrap::run_isolated(
            "platform::tests::a_closed_fence_starts_nothing",
            || {
                let dir = tempfile::tempdir().unwrap();
                let ledger = crate::SpawnLedger::new();
                ledger.close_fence();
                let result = detect_owned(SandboxConfig::new(dir.path().into()), &ledger);
                assert!(result.is_err());
                assert_eq!(ledger.child_stats().registered, 0);
            },
        );
        if let Some(fake) = fake {
            assert!(!fake.ran(), "a probe ran despite the closed fence");
        }
    }
}
