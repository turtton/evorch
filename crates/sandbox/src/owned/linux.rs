use super::OwnedCommand;
#[path = "pty_linux.rs"]
pub(super) mod pty;
use crate::ledger::{Admission, ChildEntry, ChildKind};
use process_guard::GuardChild;
use std::{
    io,
    process::{ChildStderr, ChildStdin, ChildStdout, ExitStatus},
    sync::{Arc, Mutex, MutexGuard},
};

/// A cloneable control capability. Only the guard sends numeric group signals.
#[derive(Clone, Debug)]
pub struct OwnedGroup(Arc<Mutex<State>>);
#[derive(Debug)]
struct State {
    child: Option<GuardChild>,
    pid: Option<u32>,
    lost: Option<String>,
    /// KILL was requested: control is half-closed and the group is already being
    /// torn down, so a later TERM has nothing to do and must not read as a lost
    /// transport.
    killed: bool,
}
impl OwnedGroup {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn call<T>(&self, f: impl FnOnce(&mut GuardChild) -> io::Result<T>) -> io::Result<T> {
        self.call_flagged(|child, _| f(child))
    }
    /// `call` whose operation can also read and set the `killed` flag under
    /// the same lock, so a KILL and a later TERM cannot interleave.
    fn call_flagged<T>(
        &self,
        f: impl FnOnce(&mut GuardChild, &mut bool) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut state = self.lock();
        if let Some(error) = &state.lost {
            return Err(io::Error::other(error.clone()));
        }
        let State { child, killed, .. } = &mut *state;
        let child = child
            .as_mut()
            .ok_or_else(|| io::Error::other("owner retired"))?;
        match f(child, killed) {
            Ok(value) => {
                if state.child.as_ref().expect("checked child").is_reaped() {
                    state.pid = None;
                }
                Ok(value)
            }
            Err(error) => {
                // Invalid transport never leaves a live target behind a lost owner.
                let _ = state.child.as_mut().expect("checked child").force_kill();
                state.lost = Some(error.to_string());
                Err(error)
            }
        }
    }
    pub fn id(&self) -> Option<u32> {
        self.lock().pid
    }
    pub fn kill(&self) -> io::Result<()> {
        if self.id().is_none() {
            return Ok(());
        }
        self.call_flagged(|child, killed| {
            child.force_kill()?;
            *killed = true;
            Ok(())
        })
    }
    /// Normal Stop remains TERM. Core death/force/Drop use KILL.
    pub fn terminate(&self) -> io::Result<()> {
        if self.id().is_none() {
            return Ok(());
        }
        self.call_flagged(|child, killed| {
            if *killed || child.poll_status()?.is_some() {
                return Ok(());
            }
            child.request_signal(libc::SIGTERM)
        })
    }
    fn status(&self) -> io::Result<Option<ExitStatus>> {
        let status = self.call(GuardChild::poll_status)?;
        if status.is_some() {
            self.lock().pid = None;
        }
        Ok(status)
    }
}

#[derive(Debug)]
pub(super) struct Owner {
    group: OwnedGroup,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    entry: Option<ChildEntry>,
}
impl Owner {
    fn spawn(command: &mut OwnedCommand) -> io::Result<Self> {
        Ok(Self::from_guard(command.launch()?))
    }
    fn spawn_in(
        admission: &Admission<'_>,
        kind: ChildKind,
        label: Option<&str>,
        command: &mut OwnedCommand,
    ) -> io::Result<Self> {
        let mut owner = Self::spawn(command).inspect_err(|error| {
            record_unconfirmed_launch(admission, error);
        })?;
        owner.register(admission, kind, label);
        Ok(owner)
    }
    fn from_guard(mut child: GuardChild) -> Self {
        let pid = child.target_id();
        let stdin = child.take_stdin();
        let stdout = child.take_stdout();
        let stderr = child.take_stderr();
        Self {
            group: OwnedGroup(Arc::new(Mutex::new(State {
                child: Some(child),
                pid: Some(pid),
                lost: None,
                killed: false,
            }))),
            stdin,
            stdout,
            stderr,
            entry: None,
        }
    }
    fn reaped(&mut self) {
        if let Some(entry) = self.entry.take() {
            entry.reaped();
        }
    }
    fn wait(&mut self) -> io::Result<ExitStatus> {
        use std::os::fd::AsRawFd;
        self.group.call(GuardChild::request_wait)?;
        let (control, death) = self
            .group
            .call(|child| Ok((child.control().try_clone()?, child.monitor()?)))?;
        loop {
            if let Some(status) = self.group.status()? {
                self.reaped();
                return Ok(status);
            }
            // Never hold the decoder mutex while waiting: another thread may
            // need the control capability to stop this very target.
            process_guard::wire::poll(
                &mut [
                    process_guard::wire::fd(control.as_raw_fd(), libc::POLLIN),
                    process_guard::wire::fd(death.as_raw_fd(), libc::POLLIN),
                ],
                None,
            )?;
        }
    }
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.group.call(GuardChild::try_wait)?;
        if status.is_some() {
            self.group.lock().pid = None;
            self.reaped();
        }
        Ok(status)
    }
    fn register(&mut self, admission: &Admission<'_>, kind: ChildKind, label: Option<&str>) {
        self.entry = admission.register_owned(kind, label, &self.group);
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.group.kill();
        let (child, known_lost, finished) = {
            let mut state = self.group.lock();
            let finished = state.pid.is_none() && state.lost.is_none();
            state.pid = None;
            (state.child.take(), state.lost.is_some(), finished)
        };
        if finished {
            self.reaped();
            return;
        }
        let entry = self.entry.take();
        // Never block a Tokio worker. The retained guard owns the target and
        // retires its group before FinalStatus. GuardLost leaves the ledger unconfirmed.
        if let Some(mut child) = child {
            let _ = std::thread::Builder::new()
                .name("guard-reaper".into())
                .spawn(move || {
                    if child.wait().is_ok()
                        && !known_lost
                        && let Some(entry) = entry
                    {
                        entry.reaped();
                    }
                });
        }
    }
}

/// Synchronous stdio owner. Drop half-closes control and confirms cleanup by
/// FinalStatus, never by the helper's OS exit code.
#[derive(Debug)]
pub struct OwnedSession {
    owner: Owner,
}
impl OwnedSession {
    pub fn spawn(command: &mut OwnedCommand) -> io::Result<Self> {
        Ok(Self {
            owner: Owner::spawn(command)?,
        })
    }
    pub fn spawn_in(
        admission: &Admission<'_>,
        kind: ChildKind,
        label: Option<&str>,
        command: &mut OwnedCommand,
    ) -> io::Result<Self> {
        Ok(Self {
            owner: Owner::spawn_in(admission, kind, label, command)?,
        })
    }
    pub fn id(&self) -> Option<u32> {
        self.owner.group.id()
    }
    pub fn group(&self) -> &OwnedGroup {
        &self.owner.group
    }
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.owner.stdin.take()
    }
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.owner.stdout.take()
    }
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.owner.stderr.take()
    }
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.owner.try_wait()
    }
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.owner.stdin = None;
        self.owner.wait()
    }
    pub fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        self.owner.group.kill()?;
        self.wait()
    }
    pub fn output(mut self, input: Option<&[u8]>) -> io::Result<std::process::Output> {
        use std::io::{Read, Write};
        let stdin = self.take_stdin();
        let stdout = self.take_stdout();
        let stderr = self.take_stderr();
        fn collect(pipe: Option<impl Read>) -> io::Result<Vec<u8>> {
            let mut data = Vec::new();
            if let Some(mut pipe) = pipe {
                pipe.read_to_end(&mut data)?;
            }
            Ok(data)
        }
        std::thread::scope(|scope| {
            let out = scope.spawn(|| collect(stdout));
            let err = scope.spawn(|| collect(stderr));
            let written = match (stdin, input) {
                (Some(mut pipe), Some(input)) => pipe.write_all(input),
                _ => Ok(()),
            };
            let status = self.wait();
            let stdout = out
                .join()
                .map_err(|_| io::Error::other("stdout reader panicked"))??;
            let stderr = err
                .join()
                .map_err(|_| io::Error::other("stderr reader panicked"))??;
            if let Err(error) = written
                && error.kind() != io::ErrorKind::BrokenPipe
            {
                return Err(error);
            }
            Ok(std::process::Output {
                status: status?,
                stdout,
                stderr,
            })
        })
    }
}
impl Drop for OwnedSession {
    fn drop(&mut self) {
        let _ = self.owner.group.kill();
        let _ = self.owner.wait();
    }
}

/// Async owner with decoder/status kept in the owner, not in wait futures.
#[derive(Debug)]
pub struct OwnedChild {
    owner: Owner,
    control: tokio::io::unix::AsyncFd<std::os::unix::net::UnixStream>,
    death: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
}
impl OwnedChild {
    pub fn spawn(command: &mut OwnedCommand) -> io::Result<Self> {
        Self::from_owner(Owner::spawn(command)?)
    }
    fn from_owner(owner: Owner) -> io::Result<Self> {
        Self::from_owner_with(owner, |owner| {
            owner
                .group
                .call(|child| Ok((child.control().try_clone()?, child.monitor()?)))
        })
    }
    fn from_owner_with(
        mut owner: Owner,
        monitors: impl FnOnce(
            &Owner,
        )
            -> io::Result<(std::os::unix::net::UnixStream, std::os::fd::OwnedFd)>,
    ) -> io::Result<Self> {
        let initialize = || -> io::Result<Self> {
            let (control, death) = monitors(&owner)?;
            Ok(Self {
                control: tokio::io::unix::AsyncFd::new(control)?,
                death: tokio::io::unix::AsyncFd::new(death)?,
                stdin: owner
                    .stdin
                    .take()
                    .map(tokio::process::ChildStdin::from_std)
                    .transpose()?,
                stdout: owner
                    .stdout
                    .take()
                    .map(tokio::process::ChildStdout::from_std)
                    .transpose()?,
                stderr: owner
                    .stderr
                    .take()
                    .map(tokio::process::ChildStderr::from_std)
                    .transpose()?,
                owner,
            })
        };
        initialize().map_err(|error| {
            // Exec was confirmed. Owner::drop arranges cleanup but cannot certify it here.
            tracing::debug!(%error, "cannot initialize async process owner after exec");
            io::Error::other(process_guard::LaunchCleanupUnconfirmed)
        })
    }
    pub fn spawn_in(
        admission: &Admission<'_>,
        kind: ChildKind,
        label: Option<&str>,
        command: &mut OwnedCommand,
    ) -> io::Result<Self> {
        Self::from_owner(Owner::spawn_in(admission, kind, label, command)?)
    }
    pub(super) fn spawn_in_controlled(
        admission: &Admission<'_>,
        kind: ChildKind,
        label: Option<&str>,
        command: &mut OwnedCommand,
        control: process_guard::LaunchControl<'_>,
    ) -> io::Result<Self> {
        let child = command.launch_with(Some(control)).inspect_err(|error| {
            record_unconfirmed_launch(admission, error);
        })?;
        let mut owner = Owner::from_guard(child);
        owner.register(admission, kind, label);
        Self::from_owner(owner)
    }
    pub fn id(&self) -> Option<u32> {
        self.owner.group.id()
    }
    pub fn group(&self) -> &OwnedGroup {
        &self.owner.group
    }
    pub fn kill(&self) -> io::Result<()> {
        self.group().kill()
    }
    pub fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.stdin.take()
    }
    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.stdout.take()
    }
    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.stderr.take()
    }
    async fn ready(&self) -> io::Result<()> {
        tokio::select! {
            event=self.control.readable()=>{event?.clear_ready();},
            event=self.death.readable()=>{event?.clear_ready();},
        }
        Ok(())
    }
    /// Observe root exit without asking for group cleanup or reaping it.
    pub async fn exited(&self) -> io::Result<()> {
        loop {
            if self.group().call(GuardChild::poll_exit)?.is_some() {
                return Ok(());
            }
            self.ready().await?;
        }
    }
    /// Sticky: once polled, cancelling this wait does not cancel the guard's
    /// reservation to kill the group on root exit. Subsequent waits reuse it.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.group().call(GuardChild::request_wait)?;
        loop {
            if let Some(status) = self.group().status()? {
                self.owner.reaped();
                return Ok(status);
            }
            self.ready().await?;
        }
    }
    pub async fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        self.kill()?;
        self.wait().await
    }
    pub fn kill_and_reap_blocking(&mut self) -> io::Result<()> {
        self.kill()?;
        self.owner.wait().map(drop)
    }
}

pub(super) fn record_unconfirmed_launch(admission: &Admission<'_>, error: &io::Error) {
    if error
        .get_ref()
        .is_some_and(|source| source.is::<process_guard::LaunchCleanupUnconfirmed>())
    {
        admission.record_unconfirmed_owned_launch();
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;
    use crate::ledger::{ChildStats, SpawnLedger};
    use process_guard::{LaunchCleanupUnconfirmed, LaunchControl};
    use std::{os::unix::net::UnixStream, process::Stdio};

    #[tokio::test]
    async fn monitor_setup_failure_after_exec_is_not_a_no_process_error() {
        let ledger = SpawnLedger::new();
        let shell = std::env::var_os("EVORCH_TEST_SHELL").unwrap_or_else(|| "/bin/sh".into());
        let mut command = OwnedCommand::new(shell);
        command
            .args(["-c", "read -r line || :"])
            .stdin(Stdio::piped());
        let mut owner = Owner::spawn(&mut command).unwrap();
        assert!(owner.group.id().is_some());
        owner.register(&ledger.admit().unwrap(), ChildKind::ShellJob, None);
        let error =
            OwnedChild::from_owner_with(owner, |_| Err(io::Error::from_raw_os_error(libc::EMFILE)))
                .unwrap_err();
        assert!(crate::owned::launch_cleanup_unconfirmed(&error));
        assert_eq!(ledger.child_stats().registered, 1);
        ledger.close_fence();
        ledger.reap_all_children().await.unwrap();
        assert_eq!(ledger.child_stats().reaped, 1);
    }

    #[tokio::test]
    async fn a_controlled_launch_without_a_cleanup_receipt_blocks_children_reaped() {
        let ledger = SpawnLedger::new();
        let (_notify, abort) = UnixStream::pair().unwrap();
        let mut command = OwnedCommand::new("/bin/sh");
        command
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let error = OwnedChild::spawn_in_controlled(
            &ledger.admit().unwrap(),
            ChildKind::RestartResolver,
            None,
            &mut command,
            LaunchControl {
                abort: &abort,
                commit: &|commit| {
                    commit()?;
                    // Lose the normal startup path after sending Commit. The
                    // caller has neither ExecOk nor a reap receipt.
                    Err(io::ErrorKind::ConnectionAborted.into())
                },
            },
        )
        .unwrap_err();
        assert!(
            error
                .get_ref()
                .is_some_and(|source| source.is::<LaunchCleanupUnconfirmed>())
        );
        ledger.close_fence();
        assert!(ledger.children().is_empty());
        assert_eq!(
            ledger.child_stats(),
            ChildStats {
                registered: 1,
                reaped: 0,
                unconfirmed: 1,
            }
        );
        ledger.stop_all_children();
        let uncertain = ledger.reap_all_children().await.unwrap_err();
        assert_eq!(uncertain.0.len(), 1);
        assert_eq!(
            ledger.reap_child(uncertain.0[0]).await.unwrap_err(),
            uncertain,
        );
    }

    #[tokio::test]
    async fn a_controlled_launch_with_clean_exec_failure_leaves_the_ledger_reapable() {
        let ledger = SpawnLedger::new();
        let (_notify, abort) = UnixStream::pair().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut command = OwnedCommand::new(dir.path().join("not-installed"));
        let error = OwnedChild::spawn_in_controlled(
            &ledger.admit().unwrap(),
            ChildKind::RestartResolver,
            None,
            &mut command,
            LaunchControl {
                abort: &abort,
                commit: &|commit| commit(),
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(ledger.child_stats(), ChildStats::default());
        ledger.close_fence();
        ledger.reap_all_children().await.unwrap();
    }
}
