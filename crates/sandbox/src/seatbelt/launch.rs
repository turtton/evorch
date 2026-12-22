//! Detection and the non-PTY launch through `/usr/bin/sandbox-exec` (ADR 0052, step 4).
//!
//! Detection runs a probe through the typed owners: the launch profile of the
//! system regions alone, running `/usr/bin/true`. A profile that does not
//! compile, a profile that cannot be applied and a probe target that fails are
//! reported apart, and each leaves tools disabled. Each wrap compiles the
//! profile from a fresh boundary snapshot and refuses a launch that `execve`
//! would reject for its size.

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Arc,
};

use super::{SeatbeltProfile, system_arg_max};
use crate::{
    boundary::{BoundarySnapshot, PathAccess, SnapshotRegion, platform_system_regions},
    config::SandboxConfig,
    error::SandboxError,
    exec::{CommandSpec, Sandbox, WrappedCommand, merge_environment},
};

/// The only `sandbox-exec` this backend runs; it is never looked up on `PATH`.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

const PROBE_TARGET: &str = "/usr/bin/true";

const OUTPUT_DIR_ENV: &str = "EVORCH_OUTPUT_DIR";

const XCRUN_CACHE_ENV: &str = "xcrun_db";

/// A probed Seatbelt sandbox for pipe (non-PTY) launches.
#[derive(Debug, Clone)]
pub struct SeatbeltSandbox {
    config: SandboxConfig,
    scratch: PathBuf,
    arg_max: usize,
    _owned_scratch: Option<Arc<crate::scratch::Scratch>>,
}

impl SeatbeltSandbox {
    /// Probes `sandbox-exec` without a spawn ledger.
    pub fn detect(config: SandboxConfig) -> Result<Self, SandboxError> {
        Self::check_config(&config)?;
        probe(None)?;
        Self::probed(config)
    }

    /// Probes `sandbox-exec` with the probe owned by `ledger`: a closed fence starts nothing.
    pub fn detect_owned(
        config: SandboxConfig,
        ledger: &crate::SpawnLedger,
    ) -> Result<Self, SandboxError> {
        Self::check_config(&config)?;
        probe(Some(ledger))?;
        Self::probed(config)
    }

    /// Seatbelt has no PID namespace.
    fn check_config(config: &SandboxConfig) -> Result<(), SandboxError> {
        if !config.isolate_processes {
            return Ok(());
        }
        Err(SandboxError::Unavailable {
            detail: "process isolation (a PID namespace) does not exist with Seatbelt; tools stay disabled"
                .to_owned(),
        })
    }

    fn probed(config: SandboxConfig) -> Result<Self, SandboxError> {
        let arg_max = system_arg_max().ok_or_else(|| SandboxError::Unavailable {
            detail: "the system argument limit (ARG_MAX) cannot be read; tools stay disabled"
                .to_owned(),
        })?;
        let unavailable = |error: std::io::Error| SandboxError::Unavailable {
            detail: format!("the sandbox scratch directory cannot be created: {error}"),
        };
        let (scratch, owned) = match &config.boundary.scratch {
            Some(path) => {
                crate::scratch::ensure_layout(path).map_err(unavailable)?;
                (path.clone(), None)
            }
            None => {
                let owned = crate::scratch::Scratch::new().map_err(unavailable)?;
                (owned.path().to_path_buf(), Some(Arc::new(owned)))
            }
        };
        Ok(Self {
            config,
            scratch,
            arg_max,
            _owned_scratch: owned,
        })
    }

    /// The private HOME: `HOME` of every command, below the scratch.
    fn home(&self) -> PathBuf {
        self.scratch.join("home")
    }

    /// Prepares the scratch and the links of the private HOME for one wrap, and
    /// returns the snapshot of the boundary with the paths its profile protects.
    /// Links are put in place at every wrap, also while earlier commands of
    /// the scratch run: the host never follows a link on the way, and a link
    /// grants nothing, so a running command can at most make the wrap fail.
    pub(super) fn prepare_wrap(
        &self,
        opened: &mut dyn FnMut(&Path),
    ) -> Result<(BoundarySnapshot, Vec<PathBuf>), SandboxError> {
        let unavailable = |error: std::io::Error| SandboxError::Unavailable {
            detail: format!("the sandbox scratch directory cannot be created: {error}"),
        };
        crate::scratch::ensure_layout(&self.scratch).map_err(unavailable)?;
        let plan = self.config.boundary.mount_plan(Some(&self.scratch), false);
        let links = super::home::plan_links(&plan.mounts, Path::exists)?;
        // Profiles name canonical paths (`/var` is `/private/var`).
        let home = self
            .scratch
            .canonicalize()
            .map_err(unavailable)?
            .join("home");
        super::home::apply_links(&home, &links, opened)?;
        let protected = super::home::protected_paths(&home, &links);
        Ok((BoundarySnapshot::from_plan(plan), protected))
    }
}

impl Sandbox for SeatbeltSandbox {
    fn wrap(&self, spec: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        let (snapshot, protected) = self.prepare_wrap(&mut |_| {})?;
        self.wrap_snapshot(&snapshot, &protected, spec)
    }

    /// The same boundary and scratch with the network variant's rules.
    fn with_network_access(&self) -> Result<Arc<dyn Sandbox>, SandboxError> {
        let mut networked = self.clone();
        networked.config.allow_network = true;
        Ok(Arc::new(networked))
    }
}

impl SeatbeltSandbox {
    fn wrap_snapshot(
        &self,
        snapshot: &BoundarySnapshot,
        protected: &[PathBuf],
        spec: CommandSpec,
    ) -> Result<WrappedCommand, SandboxError> {
        let profile = SeatbeltProfile::compile_launch_protecting(
            snapshot,
            protected,
            self.config.allow_network,
        )?;
        crate::owned::launcher::check_outside(
            snapshot
                .regions()
                .iter()
                .filter(|region| region.access == Some(PathAccess::ReadWrite))
                .map(|region| region.root.as_path()),
        )
        .map_err(|error| SandboxError::Unavailable {
            detail: error.to_string(),
        })?;
        let boundary = &self.config.boundary;
        let cwd = match spec.cwd {
            Some(path) if path.is_absolute() => path,
            Some(path) => boundary.workspace_root.join(path),
            None => boundary.workspace_root.clone(),
        };
        let mut env = merge_environment(spec.extra_env);
        env.retain(|(key, _)| {
            !matches!(
                key.as_str(),
                "HOME" | "TMPDIR" | "CARGO_HOME" | "RUSTUP_HOME"
            )
        });
        let scratch = utf8(self.scratch.as_os_str())?;
        let home = utf8(self.home().as_os_str())?;
        env.extend([
            ("HOME".to_owned(), home.clone()),
            ("TMPDIR".to_owned(), scratch.clone()),
            ("CARGO_HOME".to_owned(), format!("{home}/.cargo")),
            ("RUSTUP_HOME".to_owned(), format!("{home}/.rustup")),
        ]);
        // The host's tool output root is not writable, so an evorch started
        // inside the sandbox stores its outputs in the scratch, as with bwrap.
        // The `xcrun` shims (`make`, `python3`, `cc`) otherwise cache into the
        // host's per-user temporary directory, which is not writable, and
        // print an error on every run.
        if !env.iter().any(|(key, _)| key == XCRUN_CACHE_ENV) {
            env.push((XCRUN_CACHE_ENV.to_owned(), format!("{scratch}/xcrun_db")));
        }
        if !env.iter().any(|(key, _)| key == OUTPUT_DIR_ENV) {
            env.push((OUTPUT_DIR_ENV.to_owned(), scratch));
        }
        // The forwarded PATH keeps its order (Nix wrappers first); the private
        // Cargo home's binaries come last, as with bwrap.
        if let Some((_, path)) = env.iter_mut().find(|(key, _)| key == "PATH") {
            path.push_str(&format!(":{home}/.cargo/bin"));
        }
        let mut args = profile
            .sandbox_exec_args()
            .iter()
            .map(|arg| utf8(arg))
            .collect::<Result<Vec<_>, _>>()?;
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
            OsStr::new(SANDBOX_EXEC),
            &command.iter().map(OsString::from).collect::<Vec<_>>(),
            &env.iter()
                .map(|(key, value)| (OsString::from(key), OsString::from(value)))
                .collect::<Vec<_>>(),
            self.arg_max,
        )?;
        args.extend(command);
        Ok(WrappedCommand {
            fds: Default::default(),
            program: SANDBOX_EXEC.to_owned(),
            args,
            cwd: Some(cwd),
            inherit_env: false,
            env,
        })
    }
}

/// A launch argument as text. A path that is not UTF-8 is refused rather
/// than passed lossily, which would grant a different path than the one meant.
fn utf8(value: &OsStr) -> Result<String, SandboxError> {
    value
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| SandboxError::InvalidSpec {
            detail: format!(
                "a sandbox path is not valid UTF-8 and cannot be passed to sandbox-exec: {}; \
                 rename it or leave it out of the boundary",
                value.to_string_lossy()
            ),
        })
}

/// The fixed minimal boundary of the probe: the system regions, read-only.
fn probe_snapshot() -> BoundarySnapshot {
    BoundarySnapshot::from_regions(
        platform_system_regions()
            .into_iter()
            .map(|root| SnapshotRegion {
                root,
                access: Some(PathAccess::ReadOnly),
                identity: None,
            })
            .collect(),
    )
}

pub(super) fn probe(ledger: Option<&crate::SpawnLedger>) -> Result<(), SandboxError> {
    let unavailable = |detail: String| SandboxError::Unavailable {
        detail: format!("{detail}; tools stay disabled"),
    };
    let profile = SeatbeltProfile::compile_launch(&probe_snapshot())
        .map_err(|error| unavailable(format!("the probe profile does not compile: {error}")))?;
    let mut command = crate::owned::OwnedCommand::new(SANDBOX_EXEC);
    command
        .args(profile.sandbox_exec_args())
        .args(["--", PROBE_TARGET])
        .env_clear()
        .current_dir(Path::new("/"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let output = crate::owned::OwnedSession::spawn_owned(
        ledger,
        crate::ChildKind::Other,
        Some("seatbelt-probe"),
        &mut command,
    )
    .and_then(|session| session.output(None))
    .map_err(|error| unavailable(format!("{SANDBOX_EXEC} could not be started: {error}")))?;
    classify_probe(output.status, &output.stderr)
}

/// Sorts a failed probe into a rejected profile, a profile that could not be
/// applied, and a failing target. `sandbox-exec` exits 65 when the profile does
/// not compile and 71 when applying it or executing the target fails.
pub(super) fn classify_probe(status: ExitStatus, stderr: &[u8]) -> Result<(), SandboxError> {
    if status.success() {
        return Ok(());
    }
    let error = String::from_utf8_lossy(stderr);
    let error = error.trim();
    let from_sandbox_exec = |code: i32, prefix: &str| {
        status.code() == Some(code) && error.starts_with(&format!("sandbox-exec: {prefix}"))
    };
    let detail = if from_sandbox_exec(71, "sandbox_apply: Operation not permitted") {
        format!(
            "sandbox-exec could not apply the profile ({error}); this process probably \
             runs inside another sandbox (Claude Code, Codex, a Nix Darwin build), \
             which cannot be nested"
        )
    } else if from_sandbox_exec(71, "sandbox_apply:") {
        format!("sandbox-exec could not apply the profile: {error}")
    } else if from_sandbox_exec(65, "") {
        format!("sandbox-exec rejected the probe profile: {error}")
    } else {
        format!("the probe target {PROBE_TARGET} failed under the profile ({status}): {error}")
    };
    Err(SandboxError::Unavailable {
        detail: format!("{detail}; tools stay disabled"),
    })
}

#[cfg(test)]
mod tests;
