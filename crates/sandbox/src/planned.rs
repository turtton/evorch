//! Planned bootstrap cannot spawn a child until control Ready is durable.

use std::sync::{Arc, Mutex};

use crate::{
    config::SandboxConfig,
    error::SandboxError,
    exec::{CommandSpec, Sandbox, WrappedCommand},
};

/// The tool sandbox of a planned core: configured now, detected on this platform only after the
/// caller's Ready gate.
pub struct PlannedSandbox {
    config: SandboxConfig,
    ledger: crate::SpawnLedger,
    ready: Mutex<Option<Arc<dyn Sandbox>>>,
}

impl PlannedSandbox {
    /// Configuration only: even a failed or accidental tool call cannot probe.
    pub fn new(config: SandboxConfig, ledger: crate::SpawnLedger) -> Self {
        Self {
            config,
            ledger,
            ready: Mutex::new(None),
        }
    }

    /// The caller must hold its Ready gate; failure leaves execution disabled.
    pub fn initialize(&self) -> Result<(), SandboxError> {
        let mut ready = self.ready.lock().unwrap();
        if ready.is_none() {
            *ready = Some(crate::platform::detect_owned(
                self.config.clone(),
                &self.ledger,
            )?);
        }
        Ok(())
    }

    pub fn ledger(&self) -> &crate::SpawnLedger {
        &self.ledger
    }

    fn active(&self) -> Result<Arc<dyn Sandbox>, SandboxError> {
        self.ready
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| SandboxError::Unavailable {
                detail: "planned sandbox has not passed its post-Ready probe".into(),
            })
    }
}

impl Sandbox for PlannedSandbox {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        self.active()?.wrap(spec)
    }

    fn prepare_shell(
        &self,
        spec: crate::exec::ShellSpec,
    ) -> Result<crate::exec::ShellLaunch, SandboxError> {
        self.active()?.prepare_shell(spec)
    }

    fn prepare_process(
        &self,
        spec: crate::exec::ProcessSpec,
    ) -> Result<crate::exec::ProcessLaunch, SandboxError> {
        self.active()?.prepare_process(spec)
    }

    fn with_network_access(&self) -> Result<Arc<dyn Sandbox>, SandboxError> {
        self.active()?.with_network_access()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: a planned sandbox before its Ready gate, then a closed fence / When: tools try to run
    // and initialization is attempted / Then: nothing is registered and every attempt fails.
    #[test]
    fn before_initialization_even_execution_attempts_cannot_probe() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = crate::SpawnLedger::new();
        let sandbox = PlannedSandbox::new(SandboxConfig::new(dir.path().into()), ledger.clone());
        assert!(
            sandbox
                .wrap(CommandSpec {
                    program: "true".into(),
                    args: vec![],
                    cwd: None,
                    extra_env: vec![],
                })
                .is_err()
        );
        assert!(sandbox.with_network_access().is_err());
        assert_eq!(ledger.child_stats().registered, 0);
        ledger.close_fence();
        assert!(sandbox.initialize().is_err());
        assert_eq!(ledger.child_stats().registered, 0);
    }
}
