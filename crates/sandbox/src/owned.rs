//! Typed process ownership, including shell PTY (D-3a2 B3-05).
//! Linux uses an authenticated process guard, regardless of ledger presence.
//! Raw group ownership is private to the non-Linux backend; none of these
//! legacy capabilities can be imported by callers (including on Linux):
//!
//! ```compile_fail
//! use sandbox::process::ProcessGroup;
//! ```
//! ```compile_fail
//! use sandbox::process::ProcessGroupGuard;
//! ```
//! ```compile_fail
//! use sandbox::process::wait_for_exit;
//! ```
//! ```compile_fail
//! use sandbox::process::has_exited;
//! ```
//! ```compile_fail
//! use sandbox::process::close_inherited_fds_on_exec;
//! ```
//! ```compile_fail
//! let _ = sandbox::process::ProcessGroup::spawn_pty;
//! ```
//! ```compile_fail
//! let _ = sandbox::process::ProcessGroup::retired();
//! ```
//! ```compile_fail
//! let _ = sandbox::ledger::Admission::register_pty_group;
//! ```
mod command;
#[cfg(target_os = "macos")]
pub(crate) mod launcher;
mod pipe;
pub use pipe::PipeChild;
mod pty;
#[cfg(target_os = "linux")]
pub use linux::pty::{OwnedPtyChild, OwnedPtyMaster};
#[cfg(target_os = "linux")]
pub use process_guard::LaunchCleanupUnconfirmed;
pub use pty::OwnedPtyCommand;
#[cfg(not(target_os = "linux"))]
mod pty_unix;
use crate::{
    CommandSpec, Sandbox, SessionError,
    ledger::{Admission, ChildKind, SpawnLedger},
};
pub use command::OwnedCommand;
#[cfg(target_os = "linux")]
pub use process_guard::GuardRuntime;
#[cfg(not(target_os = "linux"))]
pub use pty_unix::{OwnedPtyChild, OwnedPtyMaster};
use std::{io, process::Stdio};
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{OwnedChild, OwnedGroup, OwnedSession};

#[cfg(not(target_os = "linux"))]
mod unix;
#[cfg(not(target_os = "linux"))]
pub use unix::{OwnedChild, OwnedGroup, OwnedSession};

impl OwnedSession {
    /// Starts the command the supplied sandbox's policy path produces, with all
    /// three standard streams piped, as a [`ChildKind::SandboxSession`] under the
    /// ledger's admission (when there is one). Wrapping never falls back to
    /// direct execution. Needs no Tokio runtime; call it from a blocking thread.
    ///
    /// # Errors
    /// The wrapping error, an I/O error when the ledger's spawn fence is closed
    /// (nothing started), or the launch error.
    pub fn spawn_sandboxed(
        ledger: Option<&SpawnLedger>,
        sandbox: &dyn Sandbox,
        spec: CommandSpec,
    ) -> Result<Self, SessionError> {
        let admission = SpawnLedger::admit_optional(ledger).map_err(io::Error::from)?;
        Self::spawn_sandboxed_in(&admission, sandbox, spec)
    }

    /// [`spawn_sandboxed`](Self::spawn_sandboxed) inside an existing admission.
    ///
    /// # Errors
    /// The wrapping error or the launch error.
    pub fn spawn_sandboxed_in(
        admission: &Admission<'_>,
        sandbox: &dyn Sandbox,
        spec: CommandSpec,
    ) -> Result<Self, SessionError> {
        let mut command = sandbox.wrap(spec)?.to_owned_command();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(Self::spawn_in(
            admission,
            ChildKind::SandboxSession,
            None,
            &mut command,
        )?)
    }

    /// [`spawn_in`](Self::spawn_in) for a site whose ledger is optional: admits
    /// the launch itself (a plain synchronous call). Without a ledger the child
    /// is still guard-owned, just unregistered.
    ///
    /// # Errors
    /// An I/O error when the ledger's spawn fence is closed (nothing started),
    /// otherwise the launch error.
    pub fn spawn_owned(
        ledger: Option<&SpawnLedger>,
        kind: ChildKind,
        label: Option<&str>,
        command: &mut OwnedCommand,
    ) -> io::Result<Self> {
        let admission = SpawnLedger::admit_optional(ledger).map_err(io::Error::from)?;
        Self::spawn_in(&admission, kind, label, command)
    }
}

impl OwnedChild {
    /// Admission, launch and ledger registration for a caller on an async task.
    ///
    /// The guard handshake is synchronous (the launch waits for the helper's
    /// authenticated `ExecOk`), so the whole of it, including the spawn fence's
    /// admission, runs on a Tokio blocking thread; no async worker is held.
    /// Ownership never leaves the guard: the child is created and registered on
    /// that thread and only then handed back. A caller that drops this future
    /// mid-launch does not cancel it; the launch finishes and its child is
    /// dropped, which kills and reaps its group (the ledger entry is confirmed
    /// by the reaper). No deadline is added or extended.
    ///
    /// Must run inside a Tokio runtime.
    ///
    /// # Errors
    /// An I/O error when the ledger's spawn fence is closed (nothing started)
    /// or the launch failed, or when the blocking launch itself panicked.
    pub async fn spawn_blocking(
        ledger: Option<SpawnLedger>,
        kind: ChildKind,
        label: Option<String>,
        command: OwnedCommand,
    ) -> io::Result<Self> {
        Self::spawn_blocking_with_cpu(ledger, kind, label, command, None).await
    }

    pub async fn spawn_blocking_with_cpu(
        ledger: Option<SpawnLedger>,
        kind: ChildKind,
        label: Option<String>,
        mut command: OwnedCommand,
        cpu: Option<crate::ShellCpuPlacement>,
    ) -> io::Result<Self> {
        offload(move || {
            command.prepare_shell_cpu(cpu)?;
            let admission =
                SpawnLedger::admit_optional(ledger.as_ref()).map_err(io::Error::from)?;
            Self::spawn_in(&admission, kind, label.as_deref(), &mut command)
        })
        .await
    }

    /// Unlike `spawn_blocking`, cancel/deadline can veto Commit and interrupt
    /// the wait for ExecOk. Await the result to keep ownership through reap.
    #[cfg(target_os = "linux")]
    pub async fn spawn_blocking_until(
        ledger: SpawnLedger,
        kind: ChildKind,
        command: OwnedCommand,
        cancel: tokio::sync::watch::Receiver<bool>,
        deadline: tokio::time::Instant,
    ) -> io::Result<Self> {
        Self::spawn_piped_until(Some(ledger), kind, None, command, cancel, deadline).await
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn spawn_piped_until(
        ledger: Option<SpawnLedger>,
        kind: ChildKind,
        label: Option<String>,
        mut command: OwnedCommand,
        mut cancel: tokio::sync::watch::Receiver<bool>,
        deadline: tokio::time::Instant,
    ) -> io::Result<Self> {
        use std::{
            net::Shutdown,
            os::unix::net::UnixStream,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
        };
        let (notify, abort) = UnixStream::pair()?;
        let check = cancel.clone();
        // Exactly one side claims the queued launch. If cancellation wins, a
        // blocking worker that is dequeued later may not obtain admission.
        let claimed = Arc::new(AtomicBool::new(false));
        let worker_claimed = Arc::clone(&claimed);
        let mut launch = tokio::task::spawn_blocking(move || {
            if worker_claimed.swap(true, Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let gate = |commit: &mut dyn FnMut() -> io::Result<()>| {
                // Use the same watch latch as Stop/SIGTERM, held only across
                // a nonblocking Commit write. Cancellation cannot precede it
                // after we sampled the latch but before we authorize the fork.
                let cancelled = check.borrow();
                if *cancelled || check.has_changed().is_err() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let result = commit();
                drop(cancelled);
                result
            };
            gate(&mut || Ok(()))?;
            let admit = SpawnLedger::admit_optional(ledger.as_ref()).map_err(io::Error::from)?;
            gate(&mut || Ok(()))?;
            Self::spawn_in_controlled(
                &admit,
                kind,
                label.as_deref(),
                &mut command,
                process_guard::LaunchControl {
                    abort: &abort,
                    commit: &gate,
                },
            )
        });
        let reason = tokio::select! {
            biased;
            _ = cancel.wait_for(|stop| *stop) => io::ErrorKind::Interrupted,
            _ = tokio::time::sleep_until(deadline) => io::ErrorKind::TimedOut,
            child = &mut launch => return launch_result(child),
        };
        if !claimed.swap(true, Ordering::Relaxed) {
            launch.abort();
            return Err(reason.into());
        }
        // The blocking worker may already own the guard. Interrupt its poll,
        // but do not drop its join handle or return before its cleanup receipt.
        let _ = notify.shutdown(Shutdown::Write);
        launch_result(launch.await)
    }
}

/// Runs `work` on a Tokio blocking thread (which carries the runtime context,
/// so async resources can be registered there) and awaits it.
async fn offload<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    launch_result(tokio::task::spawn_blocking(work).await)
}

fn launch_result<T>(result: Result<io::Result<T>, tokio::task::JoinError>) -> io::Result<T> {
    result.map_err(io::Error::other)?
}

/// A launch error is not always proof that nothing is left to reap.
pub fn launch_cleanup_unconfirmed(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|source| {
        source.is::<tokio::task::JoinError>() || {
            #[cfg(target_os = "linux")]
            {
                source.is::<process_guard::LaunchCleanupUnconfirmed>()
                    || source.is::<crate::cpu_budget::linux::ManagerCleanupUnconfirmed>()
            }
            #[cfg(windows)]
            {
                source.is::<crate::windows::Unconfirmed>()
            }
            #[cfg(not(any(target_os = "linux", windows)))]
            {
                false
            }
        }
    })
}

/// Bind the immutable bundle beside this running application. Call before
/// config, logging or async runtime creation; an inherited env cannot override it.
/// Returns the verified running caller digest on Linux.
pub fn bind_installed(role: &str) -> std::io::Result<Option<String>> {
    #[cfg(target_os = "linux")]
    {
        let runtime = process_guard::GuardRuntime::bind_installed(role)?;
        Ok(runtime.image().verified_caller_sha256().map(str::to_owned))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = role;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::offload;

    #[test]
    fn offloaded_work_runs_off_the_async_thread_with_runtime_context() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let caller = std::thread::current().id();
        let (thread, has_runtime) = runtime
            .block_on(offload(|| {
                Ok((
                    std::thread::current().id(),
                    tokio::runtime::Handle::try_current().is_ok(),
                ))
            }))
            .unwrap();
        assert_ne!(thread, caller);
        assert!(has_runtime);
    }
}
