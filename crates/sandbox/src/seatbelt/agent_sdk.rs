//! The launch of the Claude Agent SDK child under its own Seatbelt profile on macOS (ADR 0053
//! D3). It is the counterpart of [`crate::inference::InferenceSandbox`]: the child sees its
//! paths by their real names, so nothing is remapped, and its one network path is the host
//! relay's loopback port. The launcher (`crate::owned::launcher`) runs outside the profile and
//! must not lie in any region the child can write.

use std::ffi::{OsStr, OsString};
use std::path::Path;

use super::launch::{SANDBOX_EXEC, probe};
use super::profile::{AgentSdkBoundary, SeatbeltProfile, system_arg_max};
use crate::error::SandboxError;
use crate::ledger::SpawnLedger;
use crate::owned::OwnedCommand;

/// A probed Seatbelt boundary for one launch of the child (see the [module documentation](self)).
#[derive(Debug, Clone)]
pub struct AgentSdkSandbox {
    profile: SeatbeltProfile,
    arg_max: usize,
}

impl AgentSdkSandbox {
    /// Compiles the profile, checks that the launcher lies outside every writable region and
    /// probes `sandbox-exec`, registered in `ledger`. Any failure is a refusal to start.
    ///
    /// # Errors
    /// The boundary does not compile, a writable region holds the launcher, or Seatbelt is
    /// unusable.
    pub fn detect(
        boundary: &AgentSdkBoundary,
        ledger: Option<&SpawnLedger>,
    ) -> Result<Self, SandboxError> {
        let profile = SeatbeltProfile::compile_agent_sdk(boundary)?;
        crate::owned::launcher::check_outside(
            boundary
                .writable
                .iter()
                .chain(&boundary.store)
                .map(std::path::PathBuf::as_path),
        )
        .map_err(|error| SandboxError::Unavailable {
            detail: error.to_string(),
        })?;
        let arg_max = system_arg_max().ok_or_else(|| SandboxError::Unavailable {
            detail: "the system argument limit (ARG_MAX) cannot be read".to_owned(),
        })?;
        probe(ledger)?;
        Ok(Self { profile, arg_max })
    }

    /// The host side of [`detect`](Self::detect) alone, for a check that starts no launch: the
    /// `sandbox-exec` probe, registered in `ledger`.
    ///
    /// # Errors
    /// Seatbelt is unusable.
    pub fn check_host(ledger: Option<&SpawnLedger>) -> Result<(), SandboxError> {
        probe(ledger)
    }

    /// A guard-ownable command that runs `program` with `args` in `cwd` under the profile. Its
    /// whole environment is `env`; nothing is inherited.
    ///
    /// # Errors
    /// The launch would exceed the system's argument limit.
    pub fn command(
        &self,
        program: &Path,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
    ) -> Result<OwnedCommand, SandboxError> {
        let target: Vec<OsString> = [OsString::from("--"), program.as_os_str().to_owned()]
            .into_iter()
            .chain(args.iter().map(OsString::from))
            .collect();
        let launcher =
            crate::owned::launcher::exec_prefix().map_err(|error| SandboxError::Unavailable {
                detail: error.to_string(),
            })?;
        self.profile.check_exec_size(
            &launcher,
            OsStr::new(SANDBOX_EXEC),
            &target,
            &env.iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect::<Vec<_>>(),
            self.arg_max,
        )?;
        let mut command = OwnedCommand::new(SANDBOX_EXEC);
        command
            .args(self.profile.sandbox_exec_args())
            .args(target)
            .env_clear()
            .envs(env.iter().cloned())
            .current_dir(cwd);
        Ok(command)
    }
}
