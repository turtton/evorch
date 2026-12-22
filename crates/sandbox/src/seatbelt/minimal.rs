//! The run_js worker's sandbox on macOS (ADR 0039, ADR 0052 step 10).
//!
//! The worker sees its own executable, the libraries its load commands name
//! and the dyld shared cache, and a private temporary directory made for it
//! and removed with the sandbox; it gets only the forwarded variables and
//! `TMPDIR`. What Seatbelt cannot give compared with bubblewrap (owner
//! decision): no PID namespace, so the worker cannot fork, may execute only
//! its own file, and sees and signals only its own sandbox; no UTS namespace,
//! so the host name is unreadable; no capabilities to drop, so no Mach service
//! is reachable. IPC and the network are denied by the profile's default.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::launch::{SANDBOX_EXEC, probe};
use super::profile::{SeatbeltProfile, system_arg_max};
use crate::error::SandboxError;
use crate::exec::{CommandSpec, Sandbox, WrappedCommand};
use crate::ledger::SpawnLedger;

/// See the [module documentation](self).
#[derive(Debug, Clone)]
pub struct MinimalSandbox {
    executable: PathBuf,
    libraries: Vec<PathBuf>,
    env: Vec<(String, String)>,
    _temporary: Arc<tempfile::TempDir>,
    temporary_path: PathBuf,
    arg_max: usize,
}

impl MinimalSandbox {
    /// Prepares a sandbox for `executable`. `forward_env` names the only host
    /// variables the program receives.
    ///
    /// # Errors
    /// Seatbelt is unusable, or the executable's libraries cannot be read.
    /// There is no fallback to running without the sandbox.
    pub fn detect(executable: &Path, forward_env: &[&str]) -> Result<Self, SandboxError> {
        Self::detect_cancellable(executable, forward_env, &AtomicBool::new(false))
    }

    /// Like [`Self::detect`], but returns an error instead of a sandbox once `cancel` is set.
    ///
    /// # Errors
    /// As [`Self::detect`], or the preparation was cancelled.
    pub fn detect_cancellable(
        executable: &Path,
        forward_env: &[&str],
        cancel: &AtomicBool,
    ) -> Result<Self, SandboxError> {
        Self::detect_owned(executable, forward_env, cancel, None)
    }

    /// Like [`Self::detect_cancellable`], with the Seatbelt probe registered in
    /// `ledger`: once the ledger's spawn fence is closed the preparation fails.
    ///
    /// # Errors
    /// As [`Self::detect_cancellable`], or the fence is closed.
    pub fn detect_owned(
        executable: &Path,
        forward_env: &[&str],
        cancel: &AtomicBool,
        ledger: Option<&SpawnLedger>,
    ) -> Result<Self, SandboxError> {
        let unavailable = |detail: String| SandboxError::Unavailable { detail };
        let executable = executable
            .canonicalize()
            .map_err(|error| unavailable(format!("{}: {error}", executable.display())))?;
        let libraries = super::macho::linked_closure(&executable)
            .map_err(unavailable)?
            .into_iter()
            .collect();
        let cancelled = || unavailable("preparation was cancelled".to_owned());
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        probe(ledger)?;
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        let arg_max = system_arg_max().ok_or_else(|| {
            unavailable("the system argument limit (ARG_MAX) cannot be read".to_owned())
        })?;
        let temporary = tempfile::Builder::new()
            .prefix("evorch-run-js-")
            .tempdir()
            .map_err(|error| {
                unavailable(format!(
                    "the worker's temporary directory cannot be made: {error}"
                ))
            })?;
        // Profiles name real paths (`/var` is `/private/var`).
        let temporary_path = temporary
            .path()
            .canonicalize()
            .map_err(|error| unavailable(format!("the worker's temporary directory: {error}")))?;
        crate::owned::launcher::check_outside([temporary_path.as_path()])
            .map_err(|error| unavailable(error.to_string()))?;
        let env = forward_env
            .iter()
            .filter_map(|name| {
                std::env::var(name)
                    .ok()
                    .filter(|value| !value.is_empty())
                    .map(|value| ((*name).to_owned(), value))
            })
            .collect();
        Ok(Self {
            executable,
            libraries,
            env,
            _temporary: Arc::new(temporary),
            temporary_path,
            arg_max,
        })
    }

    /// The resolved path of the program: the only one the sandbox may execute.
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// The host paths the program may read besides the dyld shared cache and
    /// the devices: itself, its libraries and its temporary directory.
    pub fn mount_points(&self) -> Vec<PathBuf> {
        std::iter::once(self.executable.clone())
            .chain(self.libraries.iter().cloned())
            .chain(std::iter::once(self.temporary_path.clone()))
            .collect()
    }
}

impl Sandbox for MinimalSandbox {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        let profile = SeatbeltProfile::compile_minimal(
            &self.executable,
            &self.libraries,
            &self.temporary_path,
        )?;
        let temporary = self
            .temporary_path
            .to_str()
            .ok_or_else(|| SandboxError::InvalidSpec {
                detail: format!(
                    "the worker's temporary directory is not UTF-8: {}",
                    self.temporary_path.display()
                ),
            })?
            .to_owned();
        let env: Vec<(String, String)> = self
            .env
            .iter()
            .filter(|(name, _)| !spec.extra_env.iter().any(|(extra, _)| extra == name))
            .cloned()
            .chain(spec.extra_env.iter().cloned())
            .filter(|(name, _)| name != "TMPDIR")
            .chain(std::iter::once(("TMPDIR".to_owned(), temporary)))
            .collect();
        let mut args = Vec::new();
        for arg in profile.sandbox_exec_args() {
            args.push(arg.into_string().map_err(|arg| SandboxError::InvalidSpec {
                detail: format!("a sandbox path is not UTF-8: {}", arg.to_string_lossy()),
            })?);
        }
        let command: Vec<String> = ["--".to_owned(), spec.program]
            .into_iter()
            .chain(spec.args)
            .collect();
        let launcher =
            crate::owned::launcher::exec_prefix().map_err(|error| SandboxError::Unavailable {
                detail: error.to_string(),
            })?;
        profile.check_exec_size(
            &launcher,
            std::ffi::OsStr::new(SANDBOX_EXEC),
            &command
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>(),
            &env.iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect::<Vec<_>>(),
            self.arg_max,
        )?;
        args.extend(command);
        Ok(WrappedCommand {
            fds: Default::default(),
            program: SANDBOX_EXEC.to_owned(),
            args,
            cwd: Some(self.temporary_path.clone()),
            inherit_env: false,
            env,
        })
    }
}
