//! Typed process ownership, including shell PTY (D-3a2 B3-05).
//! Linux uses an authenticated process guard, regardless of ledger presence.
//! Where there is no Unix launch (Windows) every start is refused, and there is no PTY.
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
#[cfg(unix)]
mod pty;
#[cfg(target_os = "linux")]
pub use linux::pty::{OwnedPtyChild, OwnedPtyMaster};
#[cfg(target_os = "linux")]
pub use process_guard::LaunchCleanupUnconfirmed;
#[cfg(unix)]
pub use pty::OwnedPtyCommand;
#[cfg(all(unix, not(target_os = "linux")))]
mod pty_unix;
use crate::{
    CommandSpec, Sandbox, SessionError,
    ledger::{Admission, ChildKind, SpawnLedger},
};
pub use command::OwnedCommand;
#[cfg(target_os = "linux")]
pub use process_guard::GuardRuntime;
#[cfg(all(unix, not(target_os = "linux")))]
pub use pty_unix::{OwnedPtyChild, OwnedPtyMaster};
use std::{io, process::Stdio};
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{OwnedChild, OwnedGroup, OwnedSession};

#[cfg(all(test, target_os = "macos"))]
mod retire_tests;
#[cfg(all(unix, not(target_os = "linux")))]
mod unix;
#[cfg(all(unix, not(target_os = "linux")))]
pub use unix::{OwnedChild, OwnedGroup, OwnedSession};
#[cfg(not(unix))]
mod refused;
#[cfg(not(unix))]
pub use refused::{OwnedChild, OwnedGroup, OwnedSession};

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
                if *cancelled {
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
            let admit = SpawnLedger::admit_optional(Some(&ledger)).map_err(io::Error::from)?;
            gate(&mut || Ok(()))?;
            Self::spawn_in_controlled(
                &admit,
                kind,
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

#[cfg(target_os = "macos")]
impl OwnedChild {
    /// The macOS form of the cancellable launch (ADR 0053, step 4). The launcher's
    /// acknowledgement is the commit: a cancel or the deadline seen before it leaves a launcher
    /// that executes nothing, and the latch is held across the acknowledgement, as on Linux.
    /// The execution report that follows comes within the launcher's `posix_spawnp`, so it is
    /// not interrupted; a cancel that arrives after the commit stops the started group and
    /// waits for its reap before the cancel is returned.
    ///
    /// # Errors
    /// `Interrupted` (cancelled) or `TimedOut` (the deadline), when nothing is left running;
    /// [`LaunchCleanupUnconfirmed`] when a group started after the commit could not be
    /// confirmed stopped; otherwise the launch error.
    pub async fn spawn_blocking_until(
        ledger: SpawnLedger,
        kind: ChildKind,
        command: OwnedCommand,
        cancel: tokio::sync::watch::Receiver<bool>,
        deadline: tokio::time::Instant,
    ) -> io::Result<Self> {
        Self::spawn_blocking_until_hooked(ledger, kind, command, cancel, deadline, || {}).await
    }

    /// [`spawn_blocking_until`](Self::spawn_blocking_until) that runs `after_commit` on the
    /// launch's worker once the commit succeeded and the cancel latch is released, before the
    /// launcher's exec report is read (a test places a cancel there).
    async fn spawn_blocking_until_hooked(
        ledger: SpawnLedger,
        kind: ChildKind,
        mut command: OwnedCommand,
        mut cancel: tokio::sync::watch::Receiver<bool>,
        deadline: tokio::time::Instant,
        after_commit: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let check = cancel.clone();
        // Exactly one side claims the queued launch, as on Linux.
        let claimed = Arc::new(AtomicBool::new(false));
        let worker_claimed = Arc::clone(&claimed);
        let mut launch = tokio::task::spawn_blocking(move || {
            if worker_claimed.swap(true, Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let gate = |commit: &mut dyn FnMut() -> io::Result<()>| {
                let cancelled = check.borrow();
                if *cancelled {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let result = commit();
                drop(cancelled);
                if result.is_ok() {
                    after_commit();
                }
                result
            };
            let refused = {
                let cancelled = check.borrow();
                if *cancelled {
                    Some(io::ErrorKind::Interrupted)
                } else if tokio::time::Instant::now() >= deadline {
                    Some(io::ErrorKind::TimedOut)
                } else {
                    None
                }
            };
            if let Some(reason) = refused {
                return Err(reason.into());
            }
            let admit = SpawnLedger::admit_optional(Some(&ledger)).map_err(io::Error::from)?;
            Self::spawn_in_gated(&admit, kind, &mut command, &gate)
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
        // The worker owns the launch: its result is awaited, never dropped. A target that was
        // committed before the cancel is stopped here, so a cancel leaves no child.
        let mut child = launch_result(launch.await)?;
        // The whole group, not only the target and the launcher: what the target started before
        // the cancel is confirmed gone too (ADR 0053 D4).
        match child.kill_and_confirm_group(CANCEL_CONFIRM).await {
            Ok(_) => Err(reason.into()),
            Err(error) => Err(io::Error::other(LaunchCleanupUnconfirmed(format!(
                "the launch was {} after its target started, and the stop is unconfirmed: {error}",
                if reason == io::ErrorKind::Interrupted {
                    "cancelled"
                } else {
                    "past its deadline"
                }
            )))),
        }
    }
}

/// How long a cancelled launch waits for its started group to be confirmed empty (macOS).
#[cfg(target_os = "macos")]
const CANCEL_CONFIRM: std::time::Duration = std::time::Duration::from_secs(10);

/// A launch error after which a started group could not be confirmed gone (macOS).
#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct LaunchCleanupUnconfirmed(pub(crate) String);

#[cfg(target_os = "macos")]
impl std::fmt::Display for LaunchCleanupUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(target_os = "macos")]
impl std::error::Error for LaunchCleanupUnconfirmed {}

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
            #[cfg(target_os = "macos")]
            {
                source.is::<LaunchCleanupUnconfirmed>()
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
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

    #[cfg(target_os = "macos")]
    mod until {
        use std::{io, path::Path, process::Stdio, time::Duration};

        use crate::{
            SpawnLedger,
            ledger::ChildKind,
            owned::{OwnedChild, OwnedCommand},
        };

        fn marking(marker: &Path) -> OwnedCommand {
            let mut command = OwnedCommand::new("/usr/bin/touch");
            command
                .arg(marker)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command
        }

        async fn launch(
            command: OwnedCommand,
            cancelled: bool,
            deadline: tokio::time::Instant,
        ) -> io::Result<OwnedChild> {
            let (_cancel, receiver) = tokio::sync::watch::channel(cancelled);
            OwnedChild::spawn_blocking_until(
                SpawnLedger::new(),
                ChildKind::Other,
                command,
                receiver,
                deadline,
            )
            .await
        }

        // Given: a cancelled request, and one past its deadline
        // When: each is launched through the launcher
        // Then: the launch is refused with the reason and the target never runs
        #[tokio::test(flavor = "multi_thread")]
        async fn a_cancel_or_a_deadline_before_the_commit_runs_nothing() {
            let temp = tempfile::tempdir().unwrap();
            let marker = temp.path().join("ran");
            let later = tokio::time::Instant::now() + Duration::from_secs(30);
            let error = launch(marking(&marker), true, later).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            let past = tokio::time::Instant::now();
            let error = launch(marking(&marker), false, past).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(!marker.exists());
        }

        // Given: a request that is neither cancelled nor late
        // When: it is launched
        // Then: the target runs through the launcher and its status is the child's
        #[tokio::test(flavor = "multi_thread")]
        async fn a_launch_within_its_deadline_runs_its_target() {
            let temp = tempfile::tempdir().unwrap();
            let marker = temp.path().join("ran");
            let later = tokio::time::Instant::now() + Duration::from_secs(30);
            let mut child = launch(marking(&marker), false, later).await.unwrap();
            assert!(child.wait().await.unwrap().success());
            assert!(marker.exists());
        }

        // Given: a running request
        // When: it is cancelled while the launch is still in progress or just done
        // Then: whatever was started is stopped, so a cancel that won leaves no running target
        #[tokio::test(flavor = "multi_thread")]
        async fn a_cancel_during_the_launch_leaves_no_running_target() {
            let temp = tempfile::tempdir().unwrap();
            for attempt in 0..20 {
                let (cancel, receiver) = tokio::sync::watch::channel(false);
                let pid_file = temp.path().join(attempt.to_string());
                let mut command = OwnedCommand::new("/bin/sh");
                command
                    .args(["-c", r#"echo $$ > "$1"; exec sleep 30"#, "sh"])
                    .arg(&pid_file)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let later = tokio::time::Instant::now() + Duration::from_secs(30);
                let launching = tokio::spawn(OwnedChild::spawn_blocking_until(
                    SpawnLedger::new(),
                    ChildKind::Other,
                    command,
                    receiver,
                    later,
                ));
                tokio::task::yield_now().await;
                cancel.send(true).unwrap();
                match launching.await.unwrap() {
                    Err(error) => {
                        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
                        // A target that started before the cancel was stopped and reaped.
                        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
                            let pid: i32 = pid.trim().parse().unwrap();
                            // SAFETY: a null signal only checks that the process exists.
                            assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "{pid} still runs");
                        }
                    }
                    // The launch finished before the cancel was seen: the caller owns it.
                    Ok(mut child) => {
                        child.kill_and_wait().await.unwrap();
                    }
                }
            }
        }

        // Given: a launched target that has started two children of its own in its group
        // When: the group is killed and confirmed empty before the launcher is reaped
        // Then: the call succeeds, no child is left running, and a second call returns the
        //       same end without signalling anything
        #[tokio::test(flavor = "multi_thread")]
        async fn a_killed_group_is_confirmed_empty_before_its_launcher_is_reaped() {
            let temp = tempfile::tempdir().unwrap();
            let pids = temp.path().join("pids");
            let mut command = OwnedCommand::new("/bin/sh");
            command
                .args([
                    "-c",
                    r#"sleep 30 & a=$!; sleep 30 & echo "$a $!" > "$1.tmp"; mv "$1.tmp" "$1"; wait"#,
                    "sh",
                ])
                .arg(&pids)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let later = tokio::time::Instant::now() + Duration::from_secs(30);
            let mut child = launch(command, false, later).await.unwrap();
            let begun = std::time::Instant::now();
            while !pids.exists() && begun.elapsed() < Duration::from_secs(10) {
                tokio::task::yield_now().await;
            }
            let children: Vec<i32> = std::fs::read_to_string(&pids)
                .unwrap()
                .split_whitespace()
                .map(|pid| pid.parse().unwrap())
                .collect();

            let status = child
                .kill_and_confirm_group(Duration::from_secs(10))
                .await
                .unwrap();

            for pid in children {
                // SAFETY: a null signal only checks that the process exists.
                assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "{pid} still runs");
            }
            let again = child
                .kill_and_confirm_group(Duration::from_secs(10))
                .await
                .unwrap();
            assert_eq!(again, status);
        }

        // Given: a launched target whose group was killed, and a group wait that fails once
        // When: the group confirmation fails, and is then made again with the real wait
        // Then: the failure leaves the launcher exited but unreaped (its group id reserved), and
        //       the retry confirms the group empty and reaps it
        #[tokio::test(flavor = "multi_thread")]
        async fn a_failed_group_confirmation_can_be_made_again() {
            let mut command = OwnedCommand::new("/bin/sh");
            command
                .args(["-c", "sleep 30 & wait"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let later = tokio::time::Instant::now() + Duration::from_secs(30);
            let mut child = launch(command, false, later).await.unwrap();
            let launcher = child.id().unwrap();
            let refuse: fn(u32, &[u32], std::time::Instant) -> Result<(), crate::group::WaitError> =
                |_, _, _| Err(crate::group::WaitError::StillRunning(1));

            let failed = child
                .kill_and_confirm_group_with(Duration::from_secs(10), refuse)
                .await;
            let held = crate::group::Source::process(&crate::group::Kernel, launcher).unwrap();
            let retried = child.kill_and_confirm_group(Duration::from_secs(10)).await;

            assert!(failed.is_err());
            assert!(held.is_some_and(|process| process.zombie), "{held:?}");
            assert!(retried.is_ok(), "{retried:?}");
            assert_eq!(
                crate::group::Source::process(&crate::group::Kernel, launcher)
                    .unwrap()
                    .filter(|process| process.zombie),
                None
            );
        }

        // Given: a commit gate that fails after it has acknowledged the launch
        // When: the launch returns
        // Then: its error says the cleanup is unconfirmed, never a launch that ran nothing
        #[tokio::test(flavor = "multi_thread")]
        async fn a_launch_that_fails_after_its_commit_is_unconfirmed() {
            let temp = tempfile::tempdir().unwrap();
            let ledger = SpawnLedger::new();
            let admit = SpawnLedger::admit_optional(Some(&ledger)).unwrap();
            let gate = |commit: &mut dyn FnMut() -> io::Result<()>| {
                commit()?;
                Err(io::Error::other("after the commit"))
            };

            let Err(error) = OwnedChild::spawn_in_gated(
                &admit,
                ChildKind::Other,
                &mut marking(&temp.path().join("ran")),
                &gate,
            ) else {
                panic!("the gate failed, yet the launch succeeded");
            };

            assert!(crate::owned::launch_cleanup_unconfirmed(&error), "{error}");
        }

        // Given: a launch whose target has started after the launcher's acknowledgement
        // When: the request is cancelled before the launch has returned
        // Then: the cancel is returned, and the started target is stopped and reaped first
        #[tokio::test(flavor = "multi_thread")]
        async fn a_cancel_after_the_commit_stops_and_reaps_the_started_target() {
            let temp = tempfile::tempdir().unwrap();
            let pid_file = temp.path().join("pid");
            let mut command = OwnedCommand::new("/bin/sh");
            command
                .args([
                    "-c",
                    r#"echo $$ > "$1.tmp"; mv "$1.tmp" "$1"; exec sleep 30"#,
                    "sh",
                ])
                .arg(&pid_file)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (cancel, receiver) = tokio::sync::watch::channel(false);
            let started = pid_file.clone();
            let after_commit = move || {
                let begun = std::time::Instant::now();
                while !started.exists() && begun.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                cancel.send(true).unwrap();
            };
            let later = tokio::time::Instant::now() + Duration::from_secs(30);

            let error = OwnedChild::spawn_blocking_until_hooked(
                SpawnLedger::new(),
                ChildKind::Other,
                command,
                receiver,
                later,
                after_commit,
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            let pid: i32 = std::fs::read_to_string(&pid_file)
                .expect("the target started after the commit")
                .trim()
                .parse()
                .unwrap();
            // SAFETY: a null signal only checks that the process exists.
            assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "{pid} still runs");
        }
    }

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
